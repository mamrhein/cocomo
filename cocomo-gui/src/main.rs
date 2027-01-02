// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! cocomo_gui — Desktop GUI for directory comparison.
//!
//! Provides a folder comparison view with navigation, status
//! indicators, and directory tree browsing. Built on gpui for GPU-accelerated
//! rendering.

#![forbid(unsafe_code)]

mod assets;
mod chrome;
mod cli;
mod color;
mod commands;
mod credentials;
mod file_formats;
mod folder_report;
mod folder_table;
mod fsops;
mod hex_diff;
mod home;
mod log;
mod menus;
mod options;
mod paths;
mod picture_diff;
mod profiles;
mod runtime;
mod session_manager;
mod state;
mod sync_presets;
mod table_diff;
mod tabview;
#[cfg(test)]
mod test_support;
mod text_diff;
mod text_merge;
mod text_report;
mod theme;
mod ui;
mod windows;
mod workspace;

use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use cocomo_lib::{ConfigPaths, LocalEndpoints};
use gpui::{
    App, AppContext as _, AsyncApp, Bounds, Entity, QuitMode, TaskExt as _,
    WeakEntity, WindowBounds, WindowId, WindowOptions,
    application as create_application, component::WindowExt as _, px, size,
};

use crate::{
    cli::{Cli, PendingStartup, PendingStartupSession, StartupSession},
    file_formats::FileFormatRegistry,
    log::LogLevel,
    menus::{register_menu_handlers, set_app_menus},
    options::AppOptions,
    session_manager::{GuiSessionManager, create_window_manager},
    tabview::WindowRoot,
};

/// How often the auto-save timer checks for work while the app is running.
const AUTO_SAVE_INTERVAL: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

fn main() -> Result<()> {
    // Start a tokio multi-thread runtime so that tokio::fs operations work.
    // gpui uses its own executor, but cocomo-lib's async fs operations rely
    // on tokio's reactor for non-blocking IO.
    //
    // We call `enter()` to install the runtime handle in thread-local
    // storage, and `set_handle()` to store it globally so background tasks
    // can use `Handle::block_on`. The runtime guard is kept alive for the
    // entire duration of the gpui event loop.
    //
    // The runtime must exist before the first window opens: the startup
    // endpoints resolve inside that window, and remote endpoint arguments
    // connect through tokio-based providers and validate via async
    // metadata.
    let rt = tokio::runtime::Runtime::new()
        .expect("failed to create tokio runtime");
    let _rt_guard = rt.enter();
    runtime::set_handle();

    // Parse the CLI arguments into the pending startup decision. The
    // endpoints resolve inside the first window, so argument-level
    // problems (unresolvable endpoints, wrong types) are reported there
    // instead of ending the run before any window is opened.
    let pending = Cli::parse().pending_startup();

    // Resolve and validate the configuration directory before gpui setup
    // or any state writes: an unresolvable or unsafe config directory must
    // end the process instead of letting secrets land in the working
    // directory.
    let paths = paths::AppPaths::platform_default()?;

    // Record that a run is live and learn whether the last one ended
    // cleanly. The check happens inside `mark_running`, before the marker
    // is written, so a fresh launch never mistakes its own marker for a
    // crash.
    let crashed = workspace::mark_running(&paths);

    create_application().with_assets(assets::AppAssets).run(
        move |cx: &mut App| {
            gpui::init(cx);
            paths::AppPaths::init_global(cx, paths);

            // Snapshot the component layer's bindings before this application
            // adds any, so a keymap rebuild can restore them.
            commands::capture_framework_bindings(cx);

            // Quit the application when the last window is closed. Without
            // this, the default quit mode on macOS is `Explicit`, keeping the
            // process alive (with no window) after the user closes the window.
            cx.set_quit_mode(QuitMode::LastWindowClosed);

            // The log pane starts open; the menu bar reads both globals, so
            // they must exist before `set_app_menus`.
            cx.set_global(log::LogBuffer::default());
            cx.set_global(log::LogPaneOpen(true));
            file_formats::FileFormatRegistry::init_global(cx);
            options::init_global(cx);
            // Apply the persisted light/dark choice over the framework's
            // light default. OS switches are tracked per window by the
            // appearance observer in `WindowRoot`; see `theme`.
            theme::apply(cx);
            windows::WindowRegistry::init_global(cx);
            // Tracks whether a background auto-save pass is in flight.
            windows::AutoSaveBusy::init_global(cx);

            // Register global menu action handlers, then build the keymap from
            // the registry so the user's binding overrides apply from the
            // first frame.
            register_menu_handlers(cx);
            commands::rebuild_keymap(cx);

            // Set up the application menu bar.
            set_app_menus(cx);

            // Track window lifetimes: a closed window leaves the registry,
            // triggers an auto-save, and ends the run's marker when it was the
            // last window.
            cx.on_window_closed(|cx, id| on_window_closed(id, cx))
                .detach();

            // Periodic auto-save of the workspace and of dirty sessions.
            cx.spawn(|cx: &mut AsyncApp| {
                // Clone before the async block: an `async move` over the
                // borrowed `&mut AsyncApp` would capture its lifetime.
                let cx = cx.clone();
                async move {
                    let executor = cx.background_executor().clone();
                    loop {
                        executor.timer(AUTO_SAVE_INTERVAL).await;
                        cx.update(windows::auto_save);
                    }
                }
            })
            .detach();

            open_initial_windows(pending, crashed, cx);
            cx.activate(true);
        },
    );

    Ok(())
}

/// Bookkeeping for a closed window.
fn on_window_closed(id: WindowId, cx: &mut App) {
    windows::handle_window_closed(id, cx);
}

/// Open the windows this run starts with.
///
/// `crashed` reports whether the previous run left its running marker
/// behind. Explicit CLI paths always win. Otherwise the saved workspace is
/// restored when the user asked for it, and a run that did not quit
/// cleanly is offered back the sessions it had open when it died.
fn open_initial_windows(pending: PendingStartup, crashed: bool, cx: &mut App) {
    match pending {
        PendingStartup::Session(session) => {
            // The window opens on the Home tab right away: resolving a
            // remote endpoint can take arbitrarily long, and the launch
            // must not hang before it shows anything.
            let Some(manager) = create_window_manager_or_report(cx) else {
                return;
            };
            manager.update(cx, |m, cx| m.open_home(cx));
            open_window(manager.clone(), cx, false);
            log::push(LogLevel::Info, "Resolving the startup endpoints…", cx);
            resolve_startup_in_window(
                *session,
                cli::DEFAULT_STARTUP_TIMEOUT,
                manager,
                cx,
            );
        }
        PendingStartup::Welcome => {
            let restore =
                cx.global::<AppOptions>().restore_workspace_on_launch;
            let mut restored = 0;
            if !crashed && restore {
                restored = windows::restore_saved_workspace(cx);
            }
            if restored == 0 {
                let Some(manager) = create_window_manager_or_report(cx) else {
                    return;
                };
                manager.update(cx, |m, cx| m.open_home(cx));
                open_window(manager, cx, crashed);
            }
        }
    }
}

/// Create a window manager, logging the error when the session directory
/// cannot be resolved.
fn create_window_manager_or_report(
    cx: &mut App,
) -> Option<Entity<GuiSessionManager>> {
    match create_window_manager(cx) {
        Ok(manager) => Some(manager),
        Err(err) => {
            log::push(
                LogLevel::Error,
                format!("Couldn't determine the session directory. {err}"),
                cx,
            );
            None
        }
    }
}

/// Open a cocomo window rooted at `manager` and register it.
fn open_window(
    manager: Entity<GuiSessionManager>,
    cx: &mut App,
    show_crash_recovery: bool,
) {
    // Center the window on screen. The initial window size is a physical
    // platform default (not layout geometry), so it is a deliberate `px`
    // exception; all in-window layout uses rem helpers.
    let bounds = Bounds::centered(None, size(px(1200.), px(800.)), cx);
    let manager_for_build = manager.clone();
    gpui::open_window(
        WindowOptions {
            focus: true,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            // Honored on X11 only; macOS and Windows take the icon from
            // the bundle respectively the exe resource (see `build.rs`).
            icon: crate::assets::app_icon(),
            ..Default::default()
        },
        cx,
        move |window, cx| {
            // On Linux the portal's first appearance reply can still be
            // in flight at startup, so each window re-syncs the theme
            // from its own view of the OS on creation (a no-op while a
            // manual theme is set; see `theme::sync_if_system`).
            theme::sync_if_system(window, cx);
            windows::register_window(
                window.window_handle(),
                manager_for_build.clone(),
                cx,
            );
            if show_crash_recovery {
                cx.defer(offer_crash_recovery);
            }
            cx.new(|cx| WindowRoot::new(manager_for_build, window, cx))
        },
    )
    .detach_and_log_err(cx);
}

/// Resolve the startup endpoints inside the already-open window.
///
/// The window shows its Home tab while the resolution runs on the tokio
/// runtime; the gpui task only waits for the join handle. On success the
/// session's tab is added to the window, on failure the problem is
/// reported inside it (see [`report_startup_failure`]). A window closed
/// mid-resolution leaves the registry, so its manager is no longer
/// written to.
fn resolve_startup_in_window(
    session: PendingStartupSession,
    timeout: Duration,
    manager: Entity<GuiSessionManager>,
    cx: &mut App,
) {
    let weak = manager.downgrade();
    // Clone the configured paths out of the app context before spawning:
    // the background task cannot borrow `cx`.
    let config_paths = match paths::AppPaths::try_get(cx) {
        Ok(paths) => ConfigPaths::from_dir(paths.config_dir().to_path_buf()),
        Err(err) => {
            report_startup_failure(
                format!("Couldn't determine the configuration paths. {err}"),
                weak,
                cx,
            );
            return;
        }
    };
    let resolution = crate::runtime::spawn_on_tokio(async move {
        cli::resolve_startup(session, timeout, config_paths).await
    });
    cx.spawn(|cx: &mut AsyncApp| {
        let async_app = cx.clone();
        async move {
            let result = match resolution.await {
                Ok(result) => result,
                Err(err) => Err(anyhow::anyhow!(
                    "the startup endpoint resolution failed: {err}"
                )),
            };
            async_app.update(|cx| match result {
                Ok(session) => add_startup_session(session, weak, cx),
                Err(err) => report_startup_failure(err.to_string(), weak, cx),
            });
        }
    })
    .detach();
}

/// Add the resolved session's tab to the window it was launched for.
///
/// The result is dropped when the window closed while the endpoints
/// resolved: the weak upgrade then fails, and the registry check confirms
/// the window is gone before anything is written to it.
fn add_startup_session(
    session: StartupSession,
    manager: WeakEntity<GuiSessionManager>,
    cx: &mut App,
) {
    let StartupSession {
        left,
        right,
        is_dir,
        content,
    } = session;
    let Some(manager) = manager.upgrade() else {
        return;
    };
    if windows::WindowRegistry::window_for(&manager, cx).is_none() {
        return;
    }
    // An unset right side opens on an empty path: the view's path bar
    // shows its placeholder and the user fills the side in. The empty
    // side joins the left side's local scope when the left side is
    // local, so both sides share one cache; a remote left side opens on
    // a fresh local scope.
    let right = right.unwrap_or_else(|| {
        if left.is_local() {
            left.with_path("")
        } else {
            LocalEndpoints::new().endpoint("")
        }
    });
    manager.update(cx, |m, cx| {
        if is_dir {
            m.add_folder_tab(left, right, content, cx);
        } else {
            let kind = FileFormatRegistry::view_kind(left.path(), cx);
            m.add_file_pair_tab(kind, left, right, None, cx);
        }
    });
}

/// Report a failed startup resolution inside the window: a log entry
/// plus an alert dialog naming the problem. The window stays on its Home
/// tab, so the user can pick a session from it instead of losing the run.
fn report_startup_failure(
    message: String,
    manager: WeakEntity<GuiSessionManager>,
    cx: &mut App,
) {
    log::push(LogLevel::Error, message.clone(), cx);
    let Some(handle) = manager
        .upgrade()
        .and_then(|manager| windows::WindowRegistry::window_for(&manager, cx))
    else {
        // The window is gone: there is no surface left to report to.
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        let message = message.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            // Clone per builder call: the builder is an `Fn` closure
            // that may run on every layer rebuild.
            alert
                .title("Could not open the startup session")
                .description(message.clone())
        });
    });
}

/// Ask whether to bring back the sessions snapshotted during the run that
/// did not quit cleanly.
///
/// An alert dialog because the alternative — silently reopening or silently
/// dropping the user's open tabs — both guess at intent.
fn offer_crash_recovery(cx: &mut App) {
    let Some(window) = cx.active_window() else {
        return;
    };
    let _ = window.update(cx, |_, window, cx| {
        window.open_alert_dialog(cx, |alert, _, _| {
            alert
                .confirm()
                .title("Recover the last session?")
                .description(
                    "cocomo did not quit cleanly. The sessions that were \
                     open can be reopened now.",
                )
                .ok_text("Reopen them")
                .on_ok(|_, _, cx| {
                    windows::restore_crash_snapshot(cx);
                    true
                })
        });
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use cocomo_lib::{Profile, ProfileStore, ProviderType, SessionType};
    use gpui::{Context, IntoElement, Render, TestAppContext, Window, div};

    use super::*;
    use crate::session_manager::SavedSessionStore;

    /// Minimal root so a headless window can stand in for the startup
    /// window without the full window chrome.
    struct EmptyRoot;

    impl Render for EmptyRoot {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) -> impl IntoElement {
            div()
        }
    }

    /// Open a headless window on a fresh manager's Home tab and register
    /// it: the state a startup session begins from.
    fn open_home_test_window(
        cx: &mut TestAppContext,
    ) -> Entity<GuiSessionManager> {
        let store = cx.new(|_| {
            SavedSessionStore::new(PathBuf::from("/tmp/cocomo-startup-tests"))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let handle = crate::test_support::open_window(
            cx,
            gpui::WindowOptions::default(),
            |_, cx| cx.new(|_| EmptyRoot),
        )
        .0;
        cx.update(|cx| {
            windows::register_window(handle, manager.clone(), cx);
            manager.update(cx, |m, cx| m.open_home(cx));
        });
        manager
    }

    /// Install a tokio runtime handle so the startup resolution can run;
    /// the returned runtime must outlive the test.
    fn init_tokio_handle() -> tokio::runtime::Runtime {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        crate::runtime::set_handle();
        rt
    }

    /// Seed a temporary profile store and config with an FTP profile named
    /// `stalled`, so startup resolution draws its credentials from the
    /// profile instead of the environment.
    fn seed_stalled_profile(dir: &std::path::Path) {
        let paths = ConfigPaths::from_dir(dir);
        fs_err::write(
            paths.config_path(),
            format!("master_key = \"{}\"", "aa".repeat(32)),
        )
        .expect("seed the master key config");
        let key = zeroize::Zeroizing::new(vec![0xaau8; 32]);
        let store = ProfileStore::new(paths.store_path(), key)
            .expect("valid master key");
        let mut profile = Profile::new("stalled", ProviderType::Ftp);
        profile.set_setting("host".into(), "127.0.0.1".into());
        profile.set_setting("username".into(), "tester".into());
        profile.secrets.set("password".into(), "secret".into());
        store.add(profile).expect("seed the profile store");
    }

    /// Initialize the globals the startup path reads or writes, with `dir`
    /// as the temporary application state directory.
    fn init_startup_globals(cx: &mut TestAppContext, dir: &std::path::Path) {
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(log::LogBuffer::default());
            cx.set_global(log::LogPaneOpen(false));
            cx.set_global(AppOptions::default());
            windows::WindowRegistry::init_global(cx);
            paths::AppPaths::init_temp(cx, dir);
        });
    }

    /// The session type of the first registered window's active tab.
    fn active_session_type(cx: &mut App) -> SessionType {
        let manager = windows::WindowRegistry::active_manager(cx)
            .expect("the startup window is registered");
        manager
            .read(cx)
            .active_config()
            .expect("the window shows a session")
            .session_type
    }

    /// The startup window is live on its Home tab while the endpoints
    /// resolve, and the resolved session's tab takes over once they
    /// answer.
    #[gpui::test]
    fn session_startup_resolves_inside_the_open_window(
        cx: &mut TestAppContext,
    ) {
        let _rt = init_tokio_handle();
        let dir = tempfile::tempdir().unwrap();
        init_startup_globals(cx, dir.path());
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();

        cx.update(|cx| {
            open_initial_windows(
                PendingStartup::Session(Box::new(PendingStartupSession {
                    left: left.path().to_str().unwrap().to_owned(),
                    right: Some(right.path().to_str().unwrap().to_owned()),
                    profile: None,
                    content: false,
                })),
                false,
                cx,
            )
        });

        // Opening the window is queued on the foreground executor. Run just
        // that task so the window is live and shows Home before the
        // resolution's wake can run: however fast the local endpoints
        // answer, the completion task has not updated the manager yet.
        while !cx.read(|cx| {
            cx.global::<windows::WindowRegistry>().window_count() > 0
        }) {
            assert!(cx.executor().tick(), "the window open task must run");
        }
        cx.update(|cx| {
            assert_eq!(
                cx.global::<windows::WindowRegistry>().window_count(),
                1
            );
            assert_eq!(active_session_type(cx), SessionType::Home);
        });

        // Let the tokio resolution finish and its cross-thread wake land,
        // as the scan tests in `state` do.
        std::thread::sleep(Duration::from_millis(50));
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(
                active_session_type(cx),
                SessionType::DirCompare,
                "the resolved session must take over the window"
            );
        });
    }

    /// An endpoint that never answers is reported inside the window — a
    /// log entry naming the timeout — instead of hanging the launch; the
    /// window stays on its Home tab.
    #[gpui::test]
    fn stalled_startup_endpoint_is_reported_in_the_window(
        cx: &mut TestAppContext,
    ) {
        let _rt = init_tokio_handle();
        let dir = tempfile::tempdir().unwrap();
        seed_stalled_profile(dir.path());
        init_startup_globals(cx, dir.path());

        // A listener that never accepts: the kernel completes the TCP
        // handshake from the backlog, but the server never sends its
        // greeting, so the metadata await stalls.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let manager = open_home_test_window(cx);
        cx.update(|cx| {
            resolve_startup_in_window(
                PendingStartupSession {
                    left: format!("ftps://127.0.0.1:{port}/pub"),
                    right: None,
                    profile: Some("stalled".to_owned()),
                    content: false,
                },
                // The budget is the one the launch would pass, made small
                // so the test does not wait it out.
                Duration::from_millis(200),
                manager,
                cx,
            )
        });

        // The window shows Home while the resolution stalls.
        cx.update(|cx| {
            assert_eq!(active_session_type(cx), SessionType::Home);
        });

        // The timeout error must arrive well before this point.
        std::thread::sleep(Duration::from_millis(500));
        cx.run_until_parked();

        cx.update(|cx| {
            assert_eq!(
                active_session_type(cx),
                SessionType::Home,
                "a failed startup must leave the window on Home"
            );
            let errors: Vec<String> = cx
                .global::<log::LogBuffer>()
                .entries()
                .filter(|entry| entry.level == log::LogLevel::Error)
                .map(|entry| entry.message.to_string())
                .collect();
            assert!(
                errors.iter().any(|message| {
                    message.contains("timed out")
                        && message.contains(&format!("127.0.0.1:{port}"))
                }),
                "the timeout must be logged: {errors:?}"
            );
        });
    }
}
