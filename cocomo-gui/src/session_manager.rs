// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! GUI session management.
//!
//! Two collaborating entities:
//!
//! - [`SavedSessionStore`] owns everything that outlives a window: the session
//!   directory, the saved-session list, the auto-saved history, and the
//!   default-session marker. There is exactly one per application run,
//!   reachable through [`shared_store`], because every window reads and writes
//!   the same files.
//! - [`GuiSessionManager`] owns one window's open tabs. Each window has its
//!   own manager, which is what makes moving a tab to another window a matter
//!   of handing an [`OpenSession`] from one manager to the next.
//!
//! Tab ids come from a process-wide counter so they stay unique across
//! windows; two managers must never hand out the same id.

use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use cocomo_lib::{
    ConfigDirResult, Endpoint, LocalEndpoints, ProviderRef, Session,
    SessionConfig, SessionSettings, SessionType, Url, default_session_dir,
    sanitize_session_file_name,
};
use gpui::{
    App, AppContext as _, Context, Entity, Global, SharedString, Task,
    component::{WindowExt as _, button::ButtonVariant},
};

use crate::{
    credentials::{DialogPrompter, RemoteOpen, resolve_remote},
    file_formats::FileViewKind,
    log::{self, LogLevel},
    options::{AppOptions, LastTabAction},
    tabview::TabEntity,
    workspace::WindowWorkspace,
};

/// Type-erased node filesystem, matching what [`Session`] accepts.
#[allow(dead_code)]
type AnyNodeFs = dyn cocomo_lib::fs::NodeFileSystem<Nid = u64, FsId = u64>;

/// A single open tab in the GUI.
///
/// Stores the serializable config plus a type-erased [`TabEntity`] so
/// the tab can be rendered and closed independently.
pub struct OpenSession {
    /// Unique index for this tab (stable across saves).
    pub tab_id: usize,
    /// Session configuration (serializable form).
    pub config: SessionConfig,
    /// Whether the session has unsaved changes.
    pub dirty: bool,
    /// The rendered content for this tab.
    pub tab_entity: TabEntity,
}

/// How many auto-saved history entries are kept on disk.
const HISTORY_LIMIT: usize = 10;

/// Name of the marker file in the session directory that records which
/// saved session the user marked as the default.
const DEFAULT_MARKER_FILE: &str = "default";

/// Extension of the user-saved session files. Shared with the TUI, so a
/// session saved by either frontend opens under the same file name.
const SESSION_FILE_EXT: &str = "toml";

/// Extension of the internal auto-saved history snapshots.
const HISTORY_FILE_EXT: &str = "bcs";

/// Process-wide tab-id source, so ids never collide between windows.
static NEXT_TAB_ID: AtomicUsize = AtomicUsize::new(1);

/// The next unique tab id.
fn next_tab_id() -> usize {
    NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed)
}

/// A saved session config and the `.toml` file it was loaded from.
///
/// The path is part of the identity: two files may hold configs with the
/// same name, and rename/delete operations act on the file.
#[derive(Clone)]
pub struct SavedSession {
    config: SessionConfig,
    path: PathBuf,
}

impl SavedSession {
    /// The saved session configuration.
    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    /// The `.toml` file this session was loaded from.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

// ---------------------------------------------------------------------------
// Shared persistence
// ---------------------------------------------------------------------------

/// The window-independent session persistence, shared by every window's
/// [`GuiSessionManager`].
///
/// Saved sessions, the auto-saved history, and the default marker live on
/// disk once per application; keeping them in one entity means two windows
/// cannot disagree about what is saved.
pub struct SavedSessionStore {
    /// Directory where `.toml` session files are stored.
    session_dir: PathBuf,
    /// Directory where auto-saved history snapshots are stored.
    history_dir: PathBuf,
    /// Cached saved session configs loaded from disk, sorted by name.
    recent_sessions: Vec<SavedSession>,
    /// Auto-saved history of recently opened sessions, newest first.
    history: Vec<SavedSession>,
    /// File name of the saved session marked as default, if any.
    default_name: Option<String>,
    /// Error from the most recent failed saved-session load, if any.
    sessions_load_error: Option<SharedString>,
    /// Error from the most recent failed history load, if any.
    history_load_error: Option<SharedString>,
}

// `build_session` and `session_dir` are the store's API for later phases;
// nothing calls them yet.
#[allow(dead_code)]
impl SavedSessionStore {
    /// Create a store that persists sessions in the given directory.
    pub fn new(session_dir: PathBuf) -> Self {
        // History lives next to the saved sessions, in its own directory,
        // so pruning snapshots never touches user-saved files.
        let history_dir = session_dir
            .parent()
            .map(|parent| parent.join("history"))
            .unwrap_or_else(|| session_dir.join("history"));
        Self {
            session_dir,
            history_dir,
            recent_sessions: Vec::new(),
            history: Vec::new(),
            default_name: None,
            sessions_load_error: None,
            history_load_error: None,
        }
    }

    /// Return the session directory.
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// Return the saved sessions loaded from disk, sorted by name.
    pub fn recent_sessions(&self) -> &[SavedSession] {
        &self.recent_sessions
    }

    /// Return the auto-saved history of recently opened sessions, newest
    /// first.
    pub fn history(&self) -> &[SavedSession] {
        &self.history
    }

    /// Return the file name of the saved session marked as default.
    pub fn default_session_name(&self) -> Option<&str> {
        self.default_name.as_deref()
    }

    /// Return the error from the most recent failed saved-session load,
    /// if any.
    pub fn sessions_load_error(&self) -> Option<&SharedString> {
        self.sessions_load_error.as_ref()
    }

    /// Return the error from the most recent failed history load, if any.
    pub fn history_load_error(&self) -> Option<&SharedString> {
        self.history_load_error.as_ref()
    }

    /// Persist `config` to its file, derived from its name.
    pub fn save_config(
        &self,
        config: &SessionConfig,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let config = config.clone();
        let session_dir = self.session_dir.clone();
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let file_name = format!(
                "{}.{}",
                sanitize_session_file_name(&config.name),
                SESSION_FILE_EXT
            );
            let path = session_dir.join(&file_name);

            tokio::fs::create_dir_all(&session_dir).await.with_context(
                || {
                    format!(
                        "failed to create session directory: {:?}",
                        session_dir
                    )
                },
            )?;

            config.save_to_file(&path).await.with_context(|| {
                format!("failed to save session to {:?}", path)
            })?;
            Ok(())
        });

        let _ = cx;
        cx.background_spawn(async move {
            join_handle
                .await
                .map_err(|e| anyhow::anyhow!("task panicked: {e}"))?
        })
    }

    /// Load a session from a `.toml` file path.
    pub fn load_session_file(
        &self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<SessionConfig>> {
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            SessionConfig::load_from_file(&path)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))
        });

        let _ = cx;
        cx.background_spawn(async move {
            join_handle
                .await
                .map_err(|e| anyhow::anyhow!("task panicked: {e}"))?
        })
    }

    /// Load saved sessions from disk, together with the default marker.
    ///
    /// The session directory is created on demand, off the UI thread, so a
    /// first run starts with an empty store instead of a blocking startup
    /// I/O.
    pub fn load_recent_sessions(&self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let session_dir = self.session_dir.clone();

        // Spawn the filesystem I/O on the tokio runtime.
        let load_task = crate::runtime::spawn_on_tokio(async move {
            fs_err::tokio::create_dir_all(&session_dir)
                .await
                .with_context(|| {
                    format!(
                        "failed to create session directory: {:?}",
                        session_dir
                    )
                })?;
            reload_saved(&session_dir).await
        });

        // Observe the I/O task and update the GUI when complete.
        cx.spawn(|_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = load_task
                    .await
                    .map_err(|e| anyhow::anyhow!("task panicked: {e}"))
                    .and_then(|r| r);
                async_app.update(|cx| {
                    if let Some(store) = weak.upgrade() {
                        store.update(cx, |s, cx| {
                            s.note_reload_result(result, cx)
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// Load the auto-saved history of recently opened sessions, newest
    /// first.
    pub fn load_history(&self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let history_dir = self.history_dir.clone();

        let load_task = crate::runtime::spawn_on_tokio(async move {
            let (mut entries, unreadable) =
                read_session_files(&history_dir, HISTORY_FILE_EXT).await?;
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
            Ok::<_, anyhow::Error>((
                entries
                    .into_iter()
                    .take(HISTORY_LIMIT)
                    .map(|(_, saved)| saved)
                    .collect::<Vec<_>>(),
                unreadable,
            ))
        });

        cx.spawn(|_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = load_task
                    .await
                    .map_err(|e| anyhow::anyhow!("task panicked: {e}"))
                    .and_then(|r| r);
                async_app.update(|cx| {
                    if let Some(store) = weak.upgrade() {
                        store.update(cx, |s, cx| {
                            s.note_history_result(result, cx)
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// Apply the result of a saved-session reload: on success replace the
    /// cached list and warn about unreadable files, on failure keep the
    /// stale list, record the error for the UI, and log it.
    fn note_reload_result(
        &mut self,
        result: Result<(Vec<SavedSession>, Option<String>, usize)>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok((sessions, default_name, unreadable)) => {
                self.recent_sessions = sessions;
                self.default_name = default_name;
                self.sessions_load_error = None;
                if unreadable > 0 {
                    log::push(
                        LogLevel::Warning,
                        format!(
                            "Skipped {unreadable} unreadable session file(s) \
                             in {:?}.",
                            self.session_dir
                        ),
                        cx,
                    );
                }
            }
            Err(e) => {
                let message = format!("Couldn't load saved sessions: {e}.");
                self.sessions_load_error = Some(message.clone().into());
                log::push(LogLevel::Error, message, cx);
            }
        }
        cx.notify();
    }

    /// Apply the result of a history reload: on success replace the cached
    /// history and warn about unreadable files, on failure keep the stale
    /// history, record the error for the UI, and log it.
    fn note_history_result(
        &mut self,
        result: Result<(Vec<SavedSession>, usize)>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok((history, unreadable)) => {
                self.history = history;
                self.history_load_error = None;
                if unreadable > 0 {
                    log::push(
                        LogLevel::Warning,
                        format!(
                            "Skipped {unreadable} unreadable history file(s) \
                             in {:?}.",
                            self.history_dir
                        ),
                        cx,
                    );
                }
            }
            Err(e) => {
                let message =
                    format!("Couldn't load the session history: {e}.");
                self.history_load_error = Some(message.clone().into());
                log::push(LogLevel::Error, message, cx);
            }
        }
        cx.notify();
    }

    /// Persist a snapshot of an opened session into the history directory,
    /// keeping only the newest [`HISTORY_LIMIT`] entries.
    ///
    /// Placeholder sessions (Home, untitled) are not worth reopening, so
    /// they are never recorded.
    pub fn record_history(
        &mut self,
        config: SessionConfig,
        cx: &mut Context<Self>,
    ) {
        if config.session_type == SessionType::Home
            || config.name == "untitled"
            || config.name.is_empty()
        {
            return;
        }
        let history_dir = self.history_dir.clone();
        let path = history_dir.join(format!(
            "{}-{}.{}",
            sanitize_session_file_name(&config.name),
            unix_now_secs(),
            HISTORY_FILE_EXT
        ));
        let task_config = config.clone();
        let saved = SavedSession {
            config,
            path: path.clone(),
        };

        let join_handle = crate::runtime::spawn_on_tokio(async move {
            fs_err::tokio::create_dir_all(&history_dir)
                .await
                .with_context(|| {
                    format!(
                        "failed to create history directory: {:?}",
                        history_dir
                    )
                })?;
            task_config.save_to_file(&path).await.with_context(|| {
                format!("failed to save history snapshot to {:?}", path)
            })?;
            prune_history(&history_dir).await
        });

        // Reflect the snapshot immediately; a failed write is corrected by
        // reloading from disk when the task reports the error.
        self.history.insert(0, saved);
        self.history.truncate(HISTORY_LIMIT);
        cx.notify();

        let weak = cx.entity().downgrade();
        cx.spawn(|_, cx: &mut gpui::AsyncApp| {
            let cx = cx.clone();
            async move {
                let result = join_handle
                    .await
                    .map_err(|e| anyhow::anyhow!("task panicked: {e}"))
                    .and_then(|r| r);
                if let Err(e) = result {
                    cx.update(|cx| {
                        log::push(
                            LogLevel::Error,
                            format!("Failed to record session history: {e}"),
                            cx,
                        );
                        if let Some(store) = weak.upgrade() {
                            store.update(cx, |s, cx| s.load_history(cx));
                        }
                    });
                }
            }
        })
        .detach();
    }

    /// Delete a saved session file and refresh the saved list.
    pub fn delete_saved_session(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .recent_sessions
            .iter()
            .find(|s| s.path == path)
            .map(|s| s.config.name.clone())
            .unwrap_or_else(|| path.display().to_string());

        let join_handle = crate::runtime::spawn_on_tokio(async move {
            fs_err::tokio::remove_file(&path).await.with_context(|| {
                format!("failed to delete session file: {:?}", path)
            })?;
            Ok::<_, anyhow::Error>(())
        });

        let weak = cx.entity().downgrade();
        cx.spawn(|_, cx: &mut gpui::AsyncApp| {
            let cx = cx.clone();
            async move {
                let result = join_handle
                    .await
                    .map_err(|e| anyhow::anyhow!("task panicked: {e}"))
                    .and_then(|r| r);
                match result {
                    Ok(()) => {
                        cx.update(|cx| {
                            log::push(
                                LogLevel::Info,
                                format!("Deleted session: {name}"),
                                cx,
                            );
                            // The list refresh goes through the tracked
                            // load, so a failing read is reported like any
                            // other load failure.
                            if let Some(store) = weak.upgrade() {
                                store.update(cx, |s, cx| {
                                    s.load_recent_sessions(cx)
                                });
                            }
                        });
                    }
                    Err(e) => {
                        let message =
                            format!("Couldn't delete the session. {e}");
                        cx.update(|cx| {
                            log::push(LogLevel::Error, message.clone(), cx);
                            crate::menus::notify_error(message, cx);
                        });
                    }
                }
            }
        })
        .detach();
    }

    /// Rename a saved session: rewrite the config under a sanitized file
    /// name, remove the old file, and refresh the saved list.
    pub fn rename_saved_session(
        &mut self,
        old_path: PathBuf,
        new_name: String,
        cx: &mut Context<Self>,
    ) {
        let session_dir = self.session_dir.clone();
        let task_name = new_name.clone();

        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let mut config = SessionConfig::load_from_file(&old_path)
                .await
                .with_context(|| {
                    format!("failed to load session file: {:?}", old_path)
                })?;
            config.name = task_name.clone();
            let new_path = session_dir.join(format!(
                "{}.{}",
                sanitize_session_file_name(&task_name),
                SESSION_FILE_EXT
            ));
            config.save_to_file(&new_path).await.with_context(|| {
                format!("failed to save renamed session to {:?}", new_path)
            })?;
            if new_path != old_path {
                let _ = fs_err::tokio::remove_file(&old_path).await;
                // Keep the default marker pointing at the renamed file.
                let old_file = old_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if read_default_marker(&session_dir).await == Some(old_file) {
                    let new_file = new_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let _ = fs_err::tokio::write(
                        session_dir.join(DEFAULT_MARKER_FILE),
                        new_file,
                    )
                    .await;
                }
            }
            Ok::<_, anyhow::Error>(())
        });

        let weak = cx.entity().downgrade();
        cx.spawn(|_, cx: &mut gpui::AsyncApp| {
            let cx = cx.clone();
            async move {
                match join_handle
                    .await
                    .map_err(|e| anyhow::anyhow!("task panicked: {e}"))
                    .and_then(|r| r)
                {
                    Ok(()) => {
                        cx.update(|cx| {
                            log::push(
                                LogLevel::Info,
                                format!("Renamed session to: {new_name}"),
                                cx,
                            );
                            // The list refresh goes through the tracked
                            // load, so a failing read is reported like any
                            // other load failure.
                            if let Some(store) = weak.upgrade() {
                                store.update(cx, |s, cx| {
                                    s.load_recent_sessions(cx)
                                });
                            }
                        });
                    }
                    Err(e) => {
                        let message =
                            format!("Couldn't rename the session. {e}");
                        cx.update(|cx| {
                            log::push(LogLevel::Error, message.clone(), cx);
                            crate::menus::notify_error(message, cx);
                        });
                    }
                }
            }
        })
        .detach();
    }

    /// Mark a saved session as the default, clearing the mark when it is
    /// already the default one.
    pub fn set_default_session(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(file_name) =
            path.file_name().map(|n| n.to_string_lossy().into_owned())
        else {
            return;
        };
        let is_current = self.default_name.as_deref() == Some(&file_name[..]);
        let new_default = (!is_current).then(|| file_name.clone());
        let marker_path = self.session_dir.join(DEFAULT_MARKER_FILE);
        let write_value = new_default.clone();

        let join_handle = crate::runtime::spawn_on_tokio(async move {
            match write_value {
                Some(name) => {
                    fs_err::tokio::write(&marker_path, name)
                        .await
                        .with_context(|| {
                            format!(
                                "failed to write default marker: {:?}",
                                marker_path
                            )
                        })?;
                }
                None => {
                    let _ = fs_err::tokio::remove_file(&marker_path).await;
                }
            }
            Ok::<_, anyhow::Error>(())
        });

        // Reflect the change immediately; a failed write is corrected by
        // reloading the marker from disk when the task reports the error.
        self.default_name = new_default;
        cx.notify();

        let weak = cx.entity().downgrade();
        cx.spawn(|_, cx: &mut gpui::AsyncApp| {
            let cx = cx.clone();
            async move {
                let result = join_handle
                    .await
                    .map_err(|e| anyhow::anyhow!("task panicked: {e}"))
                    .and_then(|r| r);
                if let Err(e) = result {
                    cx.update(|cx| {
                        log::push(
                            LogLevel::Error,
                            format!("Failed to set the default session: {e}"),
                            cx,
                        );
                        if let Some(store) = weak.upgrade() {
                            store.update(cx, |s, cx| {
                                s.load_recent_sessions(cx)
                            });
                        }
                    });
                }
            }
        })
        .detach();
    }

    /// Build a runtime [`Session`] from a config, rebuilding the providers
    /// from the refs recorded in it.
    ///
    /// Remote refs resolve through the credential cache; a ref that needs
    /// fresh credentials fails (this entry point has no window to attach
    /// a dialog to), so credentials should come from a profile, the
    /// environment, or the keychain.
    pub async fn build_session(
        &self,
        config: &SessionConfig,
    ) -> Result<Session> {
        let prompter = DialogPrompter;
        let local = LocalEndpoints::new();
        let left = local
            .from_ref(
                &config.left.provider,
                config.left.profile.as_deref(),
                config.left.path.clone(),
                &prompter,
            )
            .await?;
        let right = local
            .from_ref(
                &config.right.provider,
                config.right.profile.as_deref(),
                config.right.path.clone(),
                &prompter,
            )
            .await?;

        let left_fs: Arc<AnyNodeFs> = left.fs_arc();
        let right_fs: Arc<AnyNodeFs> = right.fs_arc();
        let center_fs: Option<Arc<AnyNodeFs>> = match &config.center {
            Some(center) => Some(
                local
                    .from_ref(
                        &center.provider,
                        center.profile.as_deref(),
                        center.path.clone(),
                        &prompter,
                    )
                    .await?
                    .fs_arc(),
            ),
            None => None,
        };

        Session::from_config_and_providers(
            config, left_fs, right_fs, center_fs,
        )
        .await
        .with_context(|| format!("failed to build session: {}", config.name))
    }
}

/// Handle wrapper that keeps the single shared store reachable globally.
struct SharedStoreGlobal(Entity<SavedSessionStore>);

impl Global for SharedStoreGlobal {}

/// Return the application's shared session store, creating it on first use.
///
/// # Errors
///
/// Returns an error when the configuration directory cannot be resolved to
/// a safe path, which is required to derive the session directory.
pub fn shared_store(
    cx: &mut App,
) -> ConfigDirResult<Entity<SavedSessionStore>> {
    if let Some(global) = cx.try_global::<SharedStoreGlobal>() {
        return Ok(global.0.clone());
    }
    let session_dir = default_session_dir()?;
    let store = cx.new(|_| SavedSessionStore::new(session_dir));
    store.update(cx, |s, cx| {
        s.load_recent_sessions(cx);
        s.load_history(cx);
    });
    cx.set_global(SharedStoreGlobal(store.clone()));
    Ok(store)
}

// ---------------------------------------------------------------------------
// Per-window tab manager
// ---------------------------------------------------------------------------

/// Manages one window's open tabs.
///
/// This is a gpui [`Entity`] that can be observed by the UI. It holds the
/// list of open sessions (tabs), tracks the active tab, and delegates
/// everything persistent to the shared [`SavedSessionStore`].
pub struct GuiSessionManager {
    /// The application-wide saved-session store.
    store: Entity<SavedSessionStore>,
    /// Currently open sessions.
    open_sessions: Vec<OpenSession>,
    /// Index of the active session in [`Self::open_sessions`].
    active_index: usize,
}

/// The manager's full tab API. A few accessors exist for the views and
/// for commands that arrive in later phases, so the whole block stays
/// allow-listed rather than trimmed to today's call sites.
#[allow(dead_code)]
impl GuiSessionManager {
    /// Create a manager for one window, backed by the shared store.
    pub fn new(store: Entity<SavedSessionStore>) -> Self {
        Self {
            store,
            open_sessions: Vec::new(),
            active_index: 0,
        }
    }

    // -----------------------------------------------------------------------
    // Accessors
    // -----------------------------------------------------------------------

    /// Return the open sessions' tab ids, names, and dirty flags.
    pub fn open_tab_ids(&self) -> Vec<(usize, String, bool)> {
        self.open_sessions
            .iter()
            .map(|s| (s.tab_id, s.config.name.clone(), s.dirty))
            .collect()
    }

    /// Return the active session's config, if any.
    pub fn active_config(&self) -> Option<&SessionConfig> {
        self.open_sessions.get(self.active_index).map(|s| &s.config)
    }

    /// Return the active session, if any.
    pub fn active_session(&self) -> Option<&OpenSession> {
        self.open_sessions.get(self.active_index)
    }

    /// Return the active session index.
    pub fn active_index(&self) -> usize {
        self.active_index
    }

    /// Return the stable id of the active tab, or `None` when no tab is open.
    ///
    /// The window root diffs this against its previous render, so replacing
    /// the active tab re-syncs the content even when the index stays the
    /// same — which is exactly what closing the last tab does.
    pub fn active_tab_id(&self) -> Option<usize> {
        self.open_sessions.get(self.active_index).map(|s| s.tab_id)
    }

    /// Return the number of open sessions.
    pub fn len(&self) -> usize {
        self.open_sessions.len()
    }

    /// Whether there are no open sessions.
    pub fn is_empty(&self) -> bool {
        self.open_sessions.is_empty()
    }

    /// Whether any open session has unsaved changes.
    pub fn has_dirty(&self) -> bool {
        self.open_sessions.iter().any(|s| s.dirty)
    }

    /// The configs of the sessions with unsaved changes.
    pub fn dirty_configs(&self) -> Vec<SessionConfig> {
        self.open_sessions
            .iter()
            .filter(|s| s.dirty)
            .map(|s| s.config.clone())
            .collect()
    }

    /// Handle to the shared saved-session store.
    #[allow(dead_code)]
    pub fn store(&self) -> &Entity<SavedSessionStore> {
        &self.store
    }

    /// Return the saved sessions loaded from disk, sorted by name.
    pub fn recent_sessions(&self, cx: &App) -> Vec<SavedSession> {
        self.store.read(cx).recent_sessions().to_vec()
    }

    /// Return the auto-saved history of recently opened sessions, newest
    /// first.
    pub fn history(&self, cx: &App) -> Vec<SavedSession> {
        self.store.read(cx).history().to_vec()
    }

    /// Return the error from the most recent failed saved-session load,
    /// if any.
    pub fn sessions_load_error(&self, cx: &App) -> Option<SharedString> {
        self.store.read(cx).sessions_load_error().cloned()
    }

    /// Return the error from the most recent failed history load, if any.
    pub fn history_load_error(&self, cx: &App) -> Option<SharedString> {
        self.store.read(cx).history_load_error().cloned()
    }

    /// Return the file name of the saved session marked as default.
    pub fn default_session_name(&self, cx: &App) -> Option<String> {
        self.store
            .read(cx)
            .default_session_name()
            .map(str::to_owned)
    }

    // -----------------------------------------------------------------------
    // Session operations
    // -----------------------------------------------------------------------

    /// Open the Home tab, activating the existing one when present.
    ///
    /// The Home tab is a launcher, not a comparison: its config is a
    /// placeholder that is never saved, so it never becomes dirty and its
    /// save commands stay disabled in the menu bar.
    pub fn open_home(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self
            .open_sessions
            .iter()
            .position(|s| s.tab_entity.is_home())
        {
            self.activate_session(index, cx);
            return;
        }
        let manager = cx.entity().clone();
        let view = cx.new(|cx| crate::home::HomeView::new(manager, cx));
        let local = LocalEndpoints::new();
        let left = local.endpoint("/");
        let right = local.endpoint("/");
        let config = SessionConfig {
            name: "Home".to_string(),
            session_type: SessionType::Home,
            left: left.to_provider_ref(),
            right: right.to_provider_ref(),
            center: None,
            settings: SessionSettings::default(),
        };
        let session = OpenSession {
            tab_id: next_tab_id(),
            config,
            dirty: false,
            tab_entity: TabEntity::from_home(view),
        };
        self.open_sessions.push(session);
        self.active_index = self.open_sessions.len() - 1;
        cx.notify();
    }

    /// Add a new empty dir-compare tab and make it active.
    pub fn add_new_folder_tab(&mut self, cx: &mut Context<Self>) {
        let local = LocalEndpoints::new();
        let left = local.endpoint("/");
        let right = local.endpoint("/");
        let config = SessionConfig {
            name: "untitled".to_string(),
            session_type: SessionType::DirCompare,
            left: left.to_provider_ref(),
            right: right.to_provider_ref(),
            center: None,
            settings: SessionSettings::default(),
        };
        self.open_folder_tab(config, left, right, cx);
    }

    /// Open a folder-compare tab from a session config and its rebuilt
    /// endpoints, and make it active.
    fn open_folder_tab(
        &mut self,
        config: SessionConfig,
        left: Endpoint,
        right: Endpoint,
        cx: &mut Context<Self>,
    ) {
        // The tab title is the session name; the window title is composed
        // by `WindowRoot` from the compared folder names, so the product
        // name is not baked into the state.
        let title = gpui::SharedString::from(config.name.clone());

        // A merge session carries an ancestor endpoint; resolve it with
        // the same credential rule as the two main sides (the cache is
        // already warm when the sides came through the dialog).
        let center = config.center.as_ref().and_then(|center| {
            if center.provider == Url::LOCAL_SCHEME
                || center.provider == "local"
            {
                return Some(if left.is_local() {
                    left.with_path(center.path.clone())
                } else {
                    LocalEndpoints::new().endpoint(center.path.clone())
                });
            }
            let local = LocalEndpoints::new();
            crate::runtime::handle()
                .block_on(local.from_ref(
                    &center.provider,
                    center.profile.as_deref(),
                    center.path.clone(),
                    &DialogPrompter,
                ))
                .ok()
        });

        let state = cx.new(|cx| {
            crate::state::AppState::from_config(
                &config, left, right, center, title, cx,
            )
        });

        let mgr = cx.entity().clone();
        let view =
            cx.new(|cx| crate::ui::FolderCompareView::new(state, mgr, cx));

        let tab_entity = TabEntity::from_folder(view);

        self.record_history(config.clone(), cx);
        let session = OpenSession {
            tab_id: next_tab_id(),
            config,
            dirty: false,
            tab_entity,
        };
        log::push(
            LogLevel::Info,
            format!("Opened session: {}", session.config.name),
            cx,
        );
        self.open_sessions.push(session);
        self.active_index = self.open_sessions.len() - 1;
        cx.notify();
    }

    /// Add a text diff tab for the given file endpoints and make it
    /// active. `parent` is the folder session the pair was selected in,
    /// enabling "copy file and open next difference" from the diff tab.
    pub fn add_text_diff_tab(
        &mut self,
        left: Endpoint,
        right: Endpoint,
        parent: Option<gpui::WeakEntity<crate::state::AppState>>,
        cx: &mut Context<Self>,
    ) {
        let mgr = cx.entity().clone();
        let view = crate::text_diff::new_text_diff_view(
            left.clone(),
            right.clone(),
            None,
            parent,
            Some(mgr),
            cx,
        );

        let config = SessionConfig {
            name: left.pair_title(&right),
            session_type: SessionType::TextCompare,
            left: left.to_provider_ref(),
            right: right.to_provider_ref(),
            center: None,
            settings: SessionSettings::default(),
        };

        let tab_entity = TabEntity::from_text_diff(view);

        self.record_history(config.clone(), cx);
        let session = OpenSession {
            tab_id: next_tab_id(),
            config,
            dirty: false,
            tab_entity,
        };
        self.open_sessions.push(session);
        self.active_index = self.open_sessions.len() - 1;
        cx.notify();
    }

    /// Add a text merge tab for the given file endpoints and make it
    /// active. `ancestor` is the common base for a three-way merge; `None`
    /// runs a two-way merge where any difference is a conflict.
    pub fn add_text_merge_tab(
        &mut self,
        left: Endpoint,
        right: Endpoint,
        ancestor: Option<Endpoint>,
        cx: &mut Context<Self>,
    ) {
        let mgr = cx.entity().clone();
        let view = crate::text_merge::new_text_merge_view(
            left.clone(),
            right.clone(),
            ancestor.clone(),
            Some(mgr),
            cx,
        );

        let config = SessionConfig {
            name: left.pair_title(&right),
            session_type: SessionType::TextMerge,
            left: left.to_provider_ref(),
            right: right.to_provider_ref(),
            center: ancestor.map(|a| a.to_provider_ref()),
            settings: SessionSettings::default(),
        };

        let tab_entity = TabEntity::from_text_merge(view);

        self.record_history(config.clone(), cx);
        let session = OpenSession {
            tab_id: next_tab_id(),
            config,
            dirty: false,
            tab_entity,
        };
        self.open_sessions.push(session);
        self.active_index = self.open_sessions.len() - 1;
        cx.notify();
    }

    /// Open a file-pair tab of the given view kind and make it active.
    ///
    /// This is the routing point of "View as ▸" and of the
    /// file-format registry mapping: the same pair re-opens in the text,
    /// table, hex, or picture view.
    pub fn add_file_pair_tab(
        &mut self,
        kind: FileViewKind,
        left: Endpoint,
        right: Endpoint,
        parent: Option<gpui::WeakEntity<crate::state::AppState>>,
        cx: &mut Context<Self>,
    ) {
        match kind {
            FileViewKind::Text => {
                self.add_text_diff_tab(left, right, parent, cx);
            }
            FileViewKind::Table => {
                let mgr = cx.entity().clone();
                let view = crate::table_diff::new_table_diff_view(
                    left.clone(),
                    right.clone(),
                    Some(mgr),
                    cx,
                );
                self.push_pair_tab(
                    SessionType::TableCompare,
                    TabEntity::from_table_diff(view),
                    left,
                    right,
                    cx,
                );
            }
            FileViewKind::Hex => {
                let mgr = cx.entity().clone();
                let view = crate::hex_diff::new_hex_diff_view(
                    left.clone(),
                    right.clone(),
                    Some(mgr),
                    cx,
                );
                self.push_pair_tab(
                    SessionType::HexCompare,
                    TabEntity::from_hex_diff(view),
                    left,
                    right,
                    cx,
                );
            }
            FileViewKind::Picture => {
                let mgr = cx.entity().clone();
                let view = crate::picture_diff::new_picture_diff_view(
                    left.clone(),
                    right.clone(),
                    Some(mgr),
                    cx,
                );
                self.push_pair_tab(
                    SessionType::PixCompare,
                    TabEntity::from_picture_diff(view),
                    left,
                    right,
                    cx,
                );
            }
        }
    }

    /// Record a file-pair tab (config + view) in history and activate it.
    fn push_pair_tab(
        &mut self,
        session_type: SessionType,
        tab_entity: TabEntity,
        left: Endpoint,
        right: Endpoint,
        cx: &mut Context<Self>,
    ) {
        let config = SessionConfig {
            name: left.pair_title(&right),
            session_type,
            left: left.to_provider_ref(),
            right: right.to_provider_ref(),
            center: None,
            settings: SessionSettings::default(),
        };
        self.record_history(config.clone(), cx);
        let session = OpenSession {
            tab_id: next_tab_id(),
            config,
            dirty: false,
            tab_entity,
        };
        self.open_sessions.push(session);
        self.active_index = self.open_sessions.len() - 1;
        cx.notify();
    }

    /// Open a folder tab of the given session type (compare, sync, or
    /// merge) and make it active. `center` is the ancestor of a merge.
    pub fn add_folder_tab_with_type(
        &mut self,
        session_type: SessionType,
        left: Endpoint,
        right: Endpoint,
        center: Option<Endpoint>,
        cx: &mut Context<Self>,
    ) {
        let config = SessionConfig {
            name: left.pair_title(&right),
            session_type,
            left: left.to_provider_ref(),
            right: right.to_provider_ref(),
            center: center.map(|c| c.to_provider_ref()),
            settings: SessionSettings::default(),
        };
        self.open_folder_tab(config, left, right, cx);
    }

    /// Add a text diff tab over two in-memory texts ("compare selection
    /// to clipboard") and make it active.
    pub fn add_text_diff_tab_from_texts(
        &mut self,
        left_text: &str,
        right_text: &str,
        title: gpui::SharedString,
        cx: &mut Context<Self>,
    ) {
        self.add_in_memory_diff_tab(
            left_text,
            right_text,
            title,
            "selection vs clipboard",
            "selection",
            "clipboard",
            cx,
        );
    }

    /// Add a text diff tab over two in-memory texts with an explicit
    /// session name and side labels, and make it active.
    ///
    /// In-memory tabs are placeholders (nothing to reopen), so they are
    /// never recorded as history.
    #[allow(clippy::too_many_arguments)]
    pub fn add_in_memory_diff_tab(
        &mut self,
        left_text: &str,
        right_text: &str,
        title: gpui::SharedString,
        name: &str,
        left_label: &str,
        right_label: &str,
        cx: &mut Context<Self>,
    ) {
        let mgr = cx.entity().clone();
        let view = crate::text_diff::new_text_diff_view_from_texts(
            left_text,
            right_text,
            title,
            Some(mgr),
            cx,
        );
        let tab_entity = TabEntity::from_text_diff(view);
        let session = OpenSession {
            tab_id: next_tab_id(),
            config: SessionConfig {
                name: name.to_string(),
                session_type: SessionType::TextCompare,
                left: ProviderRef {
                    provider: Default::default(),
                    path: left_label.into(),
                    profile: None,
                },
                right: ProviderRef {
                    provider: Default::default(),
                    path: right_label.into(),
                    profile: None,
                },
                center: None,
                settings: SessionSettings::default(),
            },
            dirty: false,
            tab_entity,
        };
        self.open_sessions.push(session);
        self.active_index = self.open_sessions.len() - 1;
        cx.notify();
    }

    /// The active tab's text compare session, if it is one.
    pub fn active_text_session(
        &self,
        cx: &gpui::App,
    ) -> Option<gpui::Entity<crate::text_diff::TextDiffSession>> {
        self.open_sessions
            .get(self.active_index)
            .and_then(|s| s.tab_entity.text_state(cx))
    }

    /// The active tab's folder compare session, if it is one.
    pub fn active_folder_session(
        &self,
        cx: &gpui::App,
    ) -> Option<gpui::Entity<crate::state::AppState>> {
        self.open_sessions
            .get(self.active_index)
            .and_then(|s| s.tab_entity.folder_state(cx))
    }

    /// The active tab's text merge session, if it is one.
    pub fn active_merge_session(
        &self,
        cx: &gpui::App,
    ) -> Option<gpui::Entity<crate::text_merge::MergeSession>> {
        self.open_sessions
            .get(self.active_index)
            .and_then(|s| s.tab_entity.merge_state(cx))
    }

    /// Open a directory compare in a new tab.
    pub fn add_dir_diff_tab(
        &mut self,
        left: Endpoint,
        right: Endpoint,
        cx: &mut Context<Self>,
    ) {
        self.add_folder_tab(left, right, true, cx);
    }

    /// Open a folder-compare tab for the given directories and make it
    /// active.
    ///
    /// `content` enables file-content comparison (hashing); without it
    /// the comparison uses metadata only.
    pub fn add_folder_tab(
        &mut self,
        left: Endpoint,
        right: Endpoint,
        content: bool,
        cx: &mut Context<Self>,
    ) {
        let config = SessionConfig {
            name: left.pair_title(&right),
            session_type: SessionType::DirCompare,
            left: left.to_provider_ref(),
            right: right.to_provider_ref(),
            center: None,
            settings: SessionSettings {
                compare_files: content,
                ..SessionSettings::default()
            },
        };
        self.open_folder_tab(config, left, right, cx);
    }

    /// Open a tab for a loaded session config, dispatching on its session
    /// type and rebuilding all endpoints from the provider refs recorded
    /// in it.
    ///
    /// Remote refs resolve through the credential cache; when one needs
    /// credentials the dialog from [`crate::credentials`] opens and this
    /// open re-runs once the user confirms, so the return value is `Ok`
    /// while the open is merely pending. A non-credential failure is
    /// returned for the caller to report.
    pub fn open_session_config(
        &mut self,
        config: SessionConfig,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        // Re-running the whole open is the retry path after the
        // credential dialog confirms; the cache makes it succeed.
        let retry: Rc<dyn Fn(&mut App)> = {
            let mgr = cx.entity().clone();
            let retry_config = config.clone();
            Rc::new(move |cx: &mut App| {
                mgr.update(cx, |m, cx| {
                    if let Err(e) =
                        m.open_session_config(retry_config.clone(), cx)
                    {
                        log::push(
                            LogLevel::Error,
                            format!("Open session failed: {e}"),
                            cx,
                        );
                    }
                });
            })
        };
        // One fresh local scope per open attempt, shared by the left,
        // right, and center resolutions of the tab.
        let local = LocalEndpoints::new();
        let resolve =
            |p: &ProviderRef, what: &str, cx: &mut App| -> RemoteOpen {
                resolve_remote(
                    &p.provider,
                    p.profile.as_deref(),
                    p.path.clone(),
                    &local,
                    what,
                    retry.clone(),
                    cx,
                )
            };
        let left = match resolve(&config.left, "The left side", cx) {
            RemoteOpen::Resolved(endpoint) => endpoint,
            RemoteOpen::Prompted => return Ok(()),
            RemoteOpen::Failed(e) => {
                return Err(e.context(format!(
                    "failed to resolve left endpoint: {}",
                    config.left.path.display()
                )));
            }
        };
        let right = match resolve(&config.right, "The right side", cx) {
            RemoteOpen::Resolved(endpoint) => endpoint,
            RemoteOpen::Prompted => return Ok(()),
            RemoteOpen::Failed(e) => {
                return Err(e.context(format!(
                    "failed to resolve right endpoint: {}",
                    config.right.path.display()
                )));
            }
        };
        match config.session_type {
            SessionType::TextCompare => {
                self.add_text_diff_tab(left, right, None, cx);
            }
            SessionType::TextMerge => {
                let ancestor = match &config.center {
                    Some(c) => match resolve(c, "The ancestor", cx) {
                        RemoteOpen::Resolved(endpoint) => Some(endpoint),
                        RemoteOpen::Prompted => return Ok(()),
                        RemoteOpen::Failed(e) => {
                            return Err(e.context(format!(
                                "failed to resolve ancestor endpoint: {}",
                                c.path.display()
                            )));
                        }
                    },
                    None => None,
                };
                self.add_text_merge_tab(left, right, ancestor, cx);
            }
            SessionType::TableCompare => {
                self.add_file_pair_tab(
                    FileViewKind::Table,
                    left,
                    right,
                    None,
                    cx,
                );
            }
            SessionType::HexCompare => {
                self.add_file_pair_tab(
                    FileViewKind::Hex,
                    left,
                    right,
                    None,
                    cx,
                );
            }
            SessionType::PixCompare => {
                self.add_file_pair_tab(
                    FileViewKind::Picture,
                    left,
                    right,
                    None,
                    cx,
                );
            }
            _ => {
                self.open_folder_tab(config, left, right, cx);
            }
        }
        Ok(())
    }

    /// Open a tab for a saved session, dispatching on its session type.
    ///
    /// Every serializable type opens in its own view; the dispatch lives
    /// in [`Self::open_session_config`].
    pub fn open_saved(
        &mut self,
        config: SessionConfig,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.open_session_config(config, cx)
    }

    /// Open a session of `kind` from paths dropped onto a Home card.
    ///
    /// One path is used for both sides, two paths become left and right
    /// (for a merge: left, ancestor, right with three). Dropped items are
    /// always local, so the endpoints are built directly and validated
    /// with a synchronous metadata read.
    pub fn start_dropped_session(
        &mut self,
        kind: SessionType,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        match resolve_dropped_paths(kind, paths) {
            Ok((left, ancestor, right)) => match kind {
                SessionType::TextCompare => {
                    self.add_text_diff_tab(left, right, None, cx);
                }
                SessionType::TextMerge => {
                    self.add_text_merge_tab(left, right, ancestor, cx);
                }
                SessionType::TableCompare => {
                    self.add_file_pair_tab(
                        FileViewKind::Table,
                        left,
                        right,
                        None,
                        cx,
                    );
                }
                SessionType::HexCompare => {
                    self.add_file_pair_tab(
                        FileViewKind::Hex,
                        left,
                        right,
                        None,
                        cx,
                    );
                }
                SessionType::PixCompare => {
                    self.add_file_pair_tab(
                        FileViewKind::Picture,
                        left,
                        right,
                        None,
                        cx,
                    );
                }
                SessionType::DirSync | SessionType::DirMerge => {
                    self.add_folder_tab_with_type(
                        kind, left, right, ancestor, cx,
                    );
                }
                _ => {
                    let config = SessionConfig {
                        name: left.pair_title(&right),
                        session_type: SessionType::DirCompare,
                        left: left.to_provider_ref(),
                        right: right.to_provider_ref(),
                        center: None,
                        settings: SessionSettings::default(),
                    };
                    self.open_folder_tab(config, left, right, cx);
                }
            },
            Err(message) => {
                log::push(LogLevel::Error, message.clone(), cx);
                crate::menus::notify_error(message, cx);
            }
        }
    }

    /// Return the active tab's content, if any.
    pub fn active_tab_content(&self) -> Option<&TabEntity> {
        self.open_sessions
            .get(self.active_index)
            .map(|s| &s.tab_entity)
    }

    /// Return clones of all tab entities.
    pub fn tab_entities(&self) -> Vec<TabEntity> {
        self.open_sessions
            .iter()
            .map(|s| s.tab_entity.clone())
            .collect()
    }

    /// Update the active session's endpoints.
    pub fn set_active_paths(&mut self, left: Endpoint, right: Endpoint) {
        if let Some(session) = self.open_sessions.get_mut(self.active_index) {
            session.config.left = left.to_provider_ref();
            session.config.right = right.to_provider_ref();
        }
    }

    /// Replace the active tab's entity.
    pub fn replace_active_tab(&mut self, entity: TabEntity) {
        if let Some(session) = self.open_sessions.get_mut(self.active_index) {
            session.tab_entity = entity;
        }
    }

    /// Close the session at the given index.
    pub fn close_session(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.open_sessions.len() {
            return;
        }

        let removed = self.open_sessions.remove(index);
        log::push(
            LogLevel::Info,
            format!("Closed session: {}", removed.config.name),
            cx,
        );
        self.adjust_active_index(index);
        cx.notify();
        self.after_last_tab_closed(cx);
    }

    /// Apply the last-tab preference to this window.
    ///
    /// Every close path ends here once its tab list has gone empty, so a
    /// window never sits with an empty tab bar above the view of the tab it
    /// just closed: either Home takes over as the launcher, or the window
    /// closes (which ends the run when it was the last one).
    fn after_last_tab_closed(&mut self, cx: &mut Context<Self>) {
        if !self.open_sessions.is_empty() {
            return;
        }
        // The options global is installed before any window exists; falling
        // back to the default keeps a bare manager usable in tests.
        let action = cx
            .try_global::<AppOptions>()
            .map_or_else(LastTabAction::default, |options| {
                options.last_tab_action
            });
        match action {
            LastTabAction::ShowHome => self.open_home(cx),
            LastTabAction::CloseWindow => {
                let manager_id = cx.entity_id();
                crate::windows::close_window_for(manager_id, cx);
            }
        }
    }

    /// Close the session at `index`, prompting first when it has unsaved
    /// changes.
    ///
    /// The prompt is an alert dialog because discarding unsaved session
    /// edits cannot be undone.
    pub fn request_close_session(
        &mut self,
        index: usize,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.open_sessions.get(index) else {
            return;
        };
        if !session.dirty {
            self.close_session(index, cx);
            return;
        }
        let name = session.config.name.clone();
        let mgr = cx.entity().clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            // Clone per builder call: the builder is an `Fn` closure that
            // may run on every layer rebuild.
            let mgr = mgr.clone();
            alert
                .confirm()
                .title(format!("Close \"{name}\"?"))
                .description(
                    "This session has unsaved changes. Closing discards them.",
                )
                .ok_text("Close without saving")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    mgr.update(cx, |m, cx| m.close_session(index, cx));
                    true
                })
        });
    }

    /// Close the active session.
    pub fn close_active_session(&mut self, cx: &mut Context<Self>) {
        if !self.open_sessions.is_empty() {
            self.close_session(self.active_index, cx);
        }
    }

    /// Close every open session without prompting.
    fn close_all_sessions(&mut self, cx: &mut Context<Self>) {
        let count = self.open_sessions.len();
        if count == 0 {
            return;
        }
        self.open_sessions.clear();
        self.active_index = 0;
        log::push(
            LogLevel::Info,
            format!("Closed all sessions ({count})"),
            cx,
        );
        cx.notify();
        self.after_last_tab_closed(cx);
    }

    /// Close all sessions of this window, prompting once when any of
    /// them has unsaved changes.
    ///
    /// A single batched alert replaces the per-session prompts: closing
    /// all is one deliberate action, so the user confirms the discard of
    /// every dirty session at once.
    pub fn request_close_all_sessions(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_sessions.is_empty() {
            return;
        }
        let dirty = self.open_sessions.iter().filter(|s| s.dirty).count();
        if dirty == 0 {
            self.close_all_sessions(cx);
            return;
        }
        let mgr = cx.entity().clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            // Clone per builder call: the builder is an `Fn` closure that
            // may run on every layer rebuild.
            let mgr = mgr.clone();
            alert
                .confirm()
                .title("Close all sessions?")
                .description(format!(
                    "{dirty} sessions have unsaved changes. Closing all \
                     discards them."
                ))
                .ok_text("Close all without saving")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    mgr.update(cx, |m, cx| m.close_all_sessions(cx));
                    true
                })
        });
    }

    /// Switch to the session at the given index.
    pub fn activate_session(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.open_sessions.len() {
            self.active_index = index;
            cx.notify();
        }
    }

    /// Activate the folder tab that owns `parent`, if it is still open.
    ///
    /// Backs "Compare parent folders" from a text tab opened out of a
    /// folder session. Returns `false` when the parent tab was closed.
    pub fn activate_folder_tab(
        &mut self,
        parent: &gpui::WeakEntity<crate::state::AppState>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(parent) = parent.upgrade() else {
            return false;
        };
        let Some(index) = self.open_sessions.iter().position(|session| {
            session
                .tab_entity
                .folder_state(cx)
                .is_some_and(|state| state == parent)
        }) else {
            return false;
        };
        self.activate_session(index, cx);
        true
    }

    /// Mark the active session as dirty.
    pub fn mark_dirty(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.open_sessions.get_mut(self.active_index) {
            session.dirty = true;
            cx.notify();
        }
    }

    /// Mark the active session as clean.
    pub fn mark_clean(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.open_sessions.get_mut(self.active_index) {
            session.dirty = false;
            cx.notify();
        }
    }

    /// Refresh the active session's config from its live view state so
    /// a save captures the current endpoints, rules, and filters. Folder
    /// tabs carry their state in the view; other tab kinds keep their
    /// config authoritative and are left untouched.
    pub fn sync_active_config(&mut self, cx: &mut App) {
        let Some(session) = self.open_sessions.get_mut(self.active_index)
        else {
            return;
        };
        let Some(state) = session.tab_entity.folder_state(cx) else {
            return;
        };
        let name = session.config.name.clone();
        session.config = state.read(cx).to_config(name);
    }

    /// Record an ancestor on the active merge session's config so a
    /// two-way merge promoted to three-way persists its base file.
    pub fn set_active_merge_ancestor(
        &mut self,
        ancestor: &Endpoint,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.open_sessions.get_mut(self.active_index) {
            session.config.center = Some(ancestor.to_provider_ref());
            session.dirty = true;
            cx.notify();
        }
    }

    // -----------------------------------------------------------------------
    // Moving tabs between windows
    // -----------------------------------------------------------------------

    /// Return the index of the tab with `tab_id`, if it is open here.
    pub fn session_index(&self, tab_id: usize) -> Option<usize> {
        self.open_sessions.iter().position(|s| s.tab_id == tab_id)
    }

    /// Remove the tab at `index` and hand it to the caller.
    ///
    /// The tab's views still point back at this manager; the receiving
    /// manager re-points them through [`TabEntity::set_manager`].
    pub fn take_session(&mut self, index: usize) -> Option<OpenSession> {
        if index >= self.open_sessions.len() {
            return None;
        }
        let session = self.open_sessions.remove(index);
        self.adjust_active_index(index);
        Some(session)
    }

    /// Add an existing tab, re-pointing its views at this manager.
    ///
    /// `index` is where to insert it; `None` appends. The moved tab becomes
    /// the active one, which is what a "move to new window" should feel
    /// like from the user's side.
    pub fn insert_session(
        &mut self,
        session: OpenSession,
        index: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let mgr = cx.entity().clone();
        session.tab_entity.set_manager(mgr, cx);
        let at = index
            .unwrap_or(self.open_sessions.len())
            .min(self.open_sessions.len());
        self.open_sessions.insert(at, session);
        self.active_index = at;
        cx.notify();
    }

    /// Reorder a tab within this window.
    pub fn move_session(
        &mut self,
        from: usize,
        to: usize,
        cx: &mut Context<Self>,
    ) {
        let len = self.open_sessions.len();
        if from >= len || to >= len || from == to {
            return;
        }
        let active_id = self.open_sessions[self.active_index].tab_id;
        let session = self.open_sessions.remove(from);
        self.open_sessions.insert(to, session);
        if let Some(index) = self
            .open_sessions
            .iter()
            .position(|s| s.tab_id == active_id)
        {
            self.active_index = index;
        }
        cx.notify();
    }

    /// Keep the active index valid after removing the entry at `index`.
    fn adjust_active_index(&mut self, index: usize) {
        if self.open_sessions.is_empty() {
            self.active_index = 0;
        } else if self.active_index >= self.open_sessions.len() {
            self.active_index = self.open_sessions.len() - 1;
        } else if index < self.active_index {
            self.active_index -= 1;
        }
    }

    // -----------------------------------------------------------------------
    // Workspace
    // -----------------------------------------------------------------------

    /// Snapshot this window's tabs for workspace persistence.
    ///
    /// Home tabs are launchers, not sessions, so they are left out; the
    /// active index is recomputed against the filtered list.
    pub fn workspace_snapshot(&self) -> WindowWorkspace {
        let mut tabs = Vec::new();
        let mut active_index = 0;
        for (index, session) in self.open_sessions.iter().enumerate() {
            if session.tab_entity.is_home() {
                continue;
            }
            if index == self.active_index {
                active_index = tabs.len();
            }
            tabs.push(session.config.clone());
        }
        WindowWorkspace::new(tabs, active_index)
    }

    /// Open every tab recorded in `snapshot`, returning how many opened.
    ///
    /// A tab whose endpoints no longer resolve is logged and skipped, so
    /// one stale entry cannot swallow the rest of the workspace.
    pub fn restore_workspace_tabs(
        &mut self,
        snapshot: &WindowWorkspace,
        cx: &mut Context<Self>,
    ) -> usize {
        let mut restored = 0;
        for config in &snapshot.tabs {
            match self.open_saved(config.clone(), cx) {
                Ok(()) => restored += 1,
                Err(e) => {
                    log::push(
                        LogLevel::Warning,
                        format!("Couldn't restore {}: {e}", config.name),
                        cx,
                    );
                }
            }
        }
        if !snapshot.tabs.is_empty() {
            let index =
                snapshot.active_index.min(self.len().saturating_sub(1));
            self.activate_session(index, cx);
        }
        restored
    }

    // -----------------------------------------------------------------------
    // Save / Load (delegated to the shared store)
    // -----------------------------------------------------------------------

    /// Save the active session to its file.
    pub fn save_active_session(
        &self,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(config) = self.active_config() else {
            return cx.background_spawn(async { Ok(()) });
        };
        let config = config.clone();
        self.store
            .update(cx, |store, cx| store.save_config(&config, cx))
    }

    /// Save the active session with a specific name.
    pub fn save_as(
        &mut self,
        name: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if let Some(session) = self.open_sessions.get_mut(self.active_index) {
            session.config.name = name.clone();
        }
        let Some(config) = self.active_config() else {
            return cx.background_spawn(async { Ok(()) });
        };
        let config = config.clone();
        self.store
            .update(cx, |store, cx| store.save_config(&config, cx))
    }

    /// Load a session from a `.toml` file path.
    pub fn load_session_file(
        &self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<SessionConfig>> {
        self.store
            .update(cx, |store, cx| store.load_session_file(path, cx))
    }

    /// Delete a saved session file and refresh the saved list.
    pub fn delete_saved_session(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.store
            .update(cx, |store, cx| store.delete_saved_session(path, cx));
    }

    /// Rename a saved session and refresh the saved list.
    pub fn rename_saved_session(
        &mut self,
        old_path: PathBuf,
        new_name: String,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |store, cx| {
            store.rename_saved_session(old_path, new_name, cx);
        });
    }

    /// Mark a saved session as the default, clearing the mark when it is
    /// already the default one.
    pub fn set_default_session(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.store
            .update(cx, |store, cx| store.set_default_session(path, cx));
    }

    /// Record an opened session in the shared history.
    fn record_history(
        &mut self,
        config: SessionConfig,
        cx: &mut Context<Self>,
    ) {
        self.store
            .update(cx, |store, cx| store.record_history(config, cx));
    }
}

/// Create a session manager for a new window, backed by the shared store.
///
/// # Errors
///
/// Returns an error when the configuration directory cannot be resolved to
/// a safe path.
pub fn create_window_manager(
    cx: &mut App,
) -> ConfigDirResult<Entity<GuiSessionManager>> {
    let store = shared_store(cx)?;
    Ok(cx.new(|_| GuiSessionManager::new(store)))
}

/// Current wall-clock seconds since the Unix epoch, used to keep history
/// file names unique.
fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Read every loadable file with the extension `ext` in `dir`, together
/// with its modification time.
///
/// A missing directory is tolerated and yields nothing; any other directory
/// error fails the whole read. Files that cannot be parsed are skipped, and
/// their number is returned so callers can warn about them.
async fn read_session_files(
    dir: &Path,
    ext: &str,
) -> Result<(Vec<(SystemTime, SavedSession)>, usize)> {
    let mut entries = match fs_err::tokio::read_dir(dir).await {
        Ok(entries) => entries,
        // A missing directory is not an error: nothing was saved (or
        // recorded) yet.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), 0));
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!("failed to read session directory: {:?}", dir)
            });
        }
    };
    let mut found = Vec::new();
    let mut unreadable = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some(ext) {
            continue;
        }
        match SessionConfig::load_from_file(&path).await {
            Ok(config) => {
                let mtime = entry
                    .metadata()
                    .await
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                found.push((mtime, SavedSession { config, path }));
            }
            Err(_) => unreadable += 1,
        }
    }
    Ok((found, unreadable))
}

/// Read the default-session marker, if present.
async fn read_default_marker(session_dir: &Path) -> Option<String> {
    let name =
        fs_err::tokio::read_to_string(session_dir.join(DEFAULT_MARKER_FILE))
            .await
            .ok()?;
    let name = name.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Reload the saved sessions (sorted by name) and the default marker.
///
/// Returns the sessions, the default marker's file name, and the number of
/// session files that could not be parsed.
async fn reload_saved(
    session_dir: &Path,
) -> Result<(Vec<SavedSession>, Option<String>, usize)> {
    let (mut sessions, unreadable) =
        read_session_files(session_dir, SESSION_FILE_EXT).await?;
    sessions.sort_by(|a, b| a.1.config.name.cmp(&b.1.config.name));
    let default_name = read_default_marker(session_dir).await;
    Ok((
        sessions.into_iter().map(|(_, saved)| saved).collect(),
        default_name,
        unreadable,
    ))
}

/// Remove history snapshots beyond the newest [`HISTORY_LIMIT`].
async fn prune_history(dir: &Path) -> Result<()> {
    let (mut entries, _unreadable) =
        read_session_files(dir, HISTORY_FILE_EXT).await?;
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    for (_, stale) in entries.iter().skip(HISTORY_LIMIT) {
        let _ = fs_err::tokio::remove_file(&stale.path).await;
    }
    Ok(())
}

/// Validate dropped paths for a session kind and build local endpoints.
///
/// One path is used for both sides, two paths become left and right;
/// a merge accepts two (two-way) or three files (left, ancestor, right).
/// Folder kinds require directories, text kinds require files.
fn resolve_dropped_paths(
    kind: SessionType,
    paths: &[PathBuf],
) -> std::result::Result<(Endpoint, Option<Endpoint>, Endpoint), String> {
    let is_text_merge = kind == SessionType::TextMerge;
    let is_dir_merge = kind == SessionType::DirMerge;
    let min = if is_dir_merge {
        3
    } else if is_text_merge {
        2
    } else {
        1
    };
    let max = if is_text_merge || is_dir_merge { 3 } else { 2 };
    if paths.len() < min || paths.len() > max {
        return Err(if is_dir_merge {
            "Drop three folders onto the card to start a merge: left, \
             ancestor, right."
                .into()
        } else if is_text_merge {
            "Drop two or three files onto the card to start a merge.".into()
        } else {
            "Drop one or two items onto the card to start a session.".into()
        });
    }
    let (left, ancestor, right) = if is_text_merge || is_dir_merge {
        if paths.len() == 2 {
            (&paths[0], None, &paths[1])
        } else {
            (&paths[0], Some(&paths[1]), &paths[2])
        }
    } else if paths.len() == 1 {
        (&paths[0], None, &paths[0])
    } else {
        (&paths[0], None, &paths[1])
    };
    let want_dir = matches!(
        kind,
        SessionType::DirCompare | SessionType::DirSync | SessionType::DirMerge
    );
    for path in [Some(left), ancestor, Some(right)].into_iter().flatten() {
        let metadata = fs_err::metadata(path)
            .map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
        if want_dir && !metadata.is_dir() {
            return Err(format!("{} is not a directory.", path.display()));
        }
        if !want_dir && !metadata.is_file() {
            return Err(format!("{} is not a file.", path.display()));
        }
    }
    let local = LocalEndpoints::new();
    Ok((
        local.endpoint(left.clone()),
        ancestor.map(|p| local.endpoint(p.clone())),
        local.endpoint(right.clone()),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::TestAppContext;

    use super::*;

    fn config_named(name: &str) -> SessionConfig {
        SessionConfig {
            name: name.to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/left"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/right"),
                profile: None,
            },
            center: None,
            settings: SessionSettings::default(),
        }
    }

    /// A manager over a throwaway store, for tab-list behavior tests.
    fn manager_in(
        cx: &mut TestAppContext,
        tag: &str,
    ) -> Entity<GuiSessionManager> {
        let store =
            cx.new(|_| SavedSessionStore::new(std::env::temp_dir().join(tag)));
        cx.new(|_| GuiSessionManager::new(store))
    }

    /// Install a tokio runtime handle so folder-tab auto-loads can spawn
    /// their I/O; the returned runtime must outlive the test.
    fn init_tokio_handle() -> tokio::runtime::Runtime {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        crate::runtime::set_handle();
        rt
    }

    #[gpui::test]
    fn manager_new_starts_empty(cx: &mut TestAppContext) {
        let mgr = manager_in(cx, "cocomo-test-empty");
        mgr.update(cx, |m, _| {
            assert!(m.is_empty());
            assert!(m.active_config().is_none());
            assert!(!m.has_dirty());
        });
    }

    #[gpui::test]
    fn open_home_opens_a_home_tab(cx: &mut TestAppContext) {
        let mgr = manager_in(cx, "cocomo-test-home");
        mgr.update(cx, |m, cx| m.open_home(cx));
        mgr.update(cx, |m, _| {
            assert_eq!(m.len(), 1);
            assert_eq!(m.active_index(), 0);
            let config = m.active_config().unwrap();
            assert_eq!(config.session_type, SessionType::Home);
            assert!(!m.active_session().unwrap().dirty);
        });
    }

    /// `add_file_pair_tab` opens the view matching each kind, and the
    /// tab reports its pair for "View as ▸".
    #[gpui::test]
    fn add_file_pair_tab_opens_the_matching_view(cx: &mut TestAppContext) {
        let local_scope = LocalEndpoints::new();
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(crate::log::LogBuffer::default()));
        let mgr = manager_in(cx, "cocomo-test-file-pair-kinds");
        let cases = [
            (
                crate::file_formats::FileViewKind::Text,
                SessionType::TextCompare,
            ),
            (
                crate::file_formats::FileViewKind::Table,
                SessionType::TableCompare,
            ),
            (
                crate::file_formats::FileViewKind::Hex,
                SessionType::HexCompare,
            ),
            (
                crate::file_formats::FileViewKind::Picture,
                SessionType::PixCompare,
            ),
        ];
        for (kind, session_type) in cases {
            mgr.update(cx, |m, cx| {
                m.add_file_pair_tab(
                    kind,
                    local_scope.endpoint("/pair-left"),
                    local_scope.endpoint("/pair-right"),
                    None,
                    cx,
                );
            });
            mgr.read_with(cx, |m, cx| {
                let session = m.active_session().unwrap();
                assert_eq!(session.config.session_type, session_type);
                let (left, right) =
                    session.tab_entity.pair_endpoints(cx).unwrap_or_else(
                        || panic!("{kind:?} tab must report its pair"),
                    );
                assert_eq!(left.path(), std::path::Path::new("/pair-left"));
                assert_eq!(right.path(), std::path::Path::new("/pair-right"));
            });
        }
    }

    /// Independently opened tabs and managers must not share their local
    /// provider cache, while the two sides of one tab still share one.
    #[gpui::test]
    fn independent_tabs_do_not_share_a_local_provider(
        cx: &mut TestAppContext,
    ) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(crate::log::LogBuffer::default()));
        let first = manager_in(cx, "cocomo-test-scope-first");
        let second = manager_in(cx, "cocomo-test-scope-second");

        let endpoints_of = |m: &GuiSessionManager, cx: &mut App| {
            let state = m
                .active_session()
                .unwrap()
                .tab_entity
                .folder_state(cx)
                .unwrap();
            state.read_with(cx, |s, _| (s.left().clone(), s.right().clone()))
        };
        let first_tab = first.update(cx, |m, cx| {
            m.open_session_config(config_named("a"), cx).unwrap();
            endpoints_of(m, cx)
        });
        let first_other_tab = first.update(cx, |m, cx| {
            m.open_session_config(config_named("b"), cx).unwrap();
            endpoints_of(m, cx)
        });
        let second_tab = second.update(cx, |m, cx| {
            m.open_session_config(config_named("c"), cx).unwrap();
            endpoints_of(m, cx)
        });

        assert!(
            first_tab.0.same_provider(&first_tab.1),
            "the two sides of one tab share a local scope"
        );
        assert!(
            !first_tab.0.same_provider(&first_other_tab.0),
            "two tabs of one window must not share a local provider"
        );
        assert!(
            !first_tab.0.same_provider(&second_tab.0),
            "two windows must not share a local provider"
        );
    }

    #[gpui::test]
    fn activate_folder_tab_finds_the_owning_tab(cx: &mut TestAppContext) {
        let local_scope = LocalEndpoints::new();
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(crate::log::LogBuffer::default()));
        let mgr = manager_in(cx, "cocomo-test-activate-parent");
        let first = mgr.update(cx, |m, cx| {
            m.open_session_config(config_named("a"), cx).unwrap();
            m.open_session_config(config_named("b"), cx).unwrap();
            m.open_sessions[0].tab_entity.folder_state(cx).unwrap()
        });
        assert_eq!(mgr.read_with(cx, |m, _| m.active_index()), 1);

        mgr.update(cx, |m, cx| {
            assert!(m.activate_folder_tab(&first.downgrade(), cx));
        });
        assert_eq!(mgr.read_with(cx, |m, _| m.active_index()), 0);

        // A folder state that no tab owns activates nothing.
        let stray = cx.new(|cx| {
            crate::state::AppState::new(
                local_scope.endpoint("/stray-left"),
                local_scope.endpoint("/stray-right"),
                "stray".into(),
                cx,
            )
        });
        mgr.update(cx, |m, cx| {
            assert!(!m.activate_folder_tab(&stray.downgrade(), cx));
        });
        assert_eq!(mgr.read_with(cx, |m, _| m.active_index()), 0);
    }

    #[gpui::test]
    fn close_all_sessions_leaves_only_home(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| {
            cx.set_global(crate::log::LogBuffer::default());
            cx.set_global(AppOptions::default());
        });
        let mgr = manager_in(cx, "cocomo-test-close-all");
        mgr.update(cx, |m, cx| {
            m.open_session_config(config_named("a"), cx).unwrap();
            m.open_session_config(config_named("b"), cx).unwrap();
            m.mark_dirty(cx);
            assert_eq!(m.len(), 2);
            assert!(m.has_dirty());

            m.close_all_sessions(cx);

            // The sessions are gone, and the window falls back to Home
            // rather than to an empty tab bar.
            assert_eq!(m.len(), 1);
            assert_eq!(m.active_index(), 0);
            assert_eq!(
                m.active_config().unwrap().session_type,
                SessionType::Home
            );
            assert!(!m.has_dirty());
        });
    }

    /// Closing the last tab must not leave the window on an empty tab list:
    /// the default preference hands it to Home.
    #[gpui::test]
    fn closing_the_last_tab_shows_home(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| {
            cx.set_global(crate::log::LogBuffer::default());
            cx.set_global(AppOptions::default());
        });
        let mgr = manager_in(cx, "cocomo-test-last-tab-home");
        let closed_tab = mgr.update(cx, |m, cx| {
            m.open_session_config(config_named("a"), cx).unwrap();
            m.active_tab_id().expect("one open tab")
        });
        mgr.update(cx, |m, cx| m.close_session(0, cx));
        mgr.read_with(cx, |m, _| {
            assert_eq!(m.len(), 1);
            assert_eq!(
                m.active_config().unwrap().session_type,
                SessionType::Home
            );
            // The index is 0 again, exactly as it was for the closed tab, so
            // only the tab id tells the window root that the content
            // changed. Without this, the closed tab's view stays on screen.
            let home_tab = m.active_tab_id().expect("the home tab is active");
            assert_ne!(home_tab, closed_tab);
        });
    }

    /// The alternative preference closes the window instead. No window is
    /// registered in this test app, so the close resolves to nothing and the
    /// manager is left with no tabs — what matters here is that no Home tab
    /// is inserted behind the user's back.
    #[gpui::test]
    fn closing_the_last_tab_can_close_the_window(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| {
            cx.set_global(crate::log::LogBuffer::default());
            cx.set_global(AppOptions {
                last_tab_action: LastTabAction::CloseWindow,
                ..AppOptions::default()
            });
        });
        let mgr = manager_in(cx, "cocomo-test-last-tab-close");
        mgr.update(cx, |m, cx| {
            m.open_session_config(config_named("a"), cx).unwrap();
            m.close_session(0, cx);
            assert!(m.is_empty());
            assert_eq!(m.active_tab_id(), None);
        });
    }

    #[gpui::test]
    fn close_all_sessions_on_an_empty_manager_is_a_noop(
        cx: &mut TestAppContext,
    ) {
        let mgr = manager_in(cx, "cocomo-test-close-all-empty");
        mgr.update(cx, |m, cx| {
            m.close_all_sessions(cx);
            assert!(m.is_empty());
        });
    }

    #[gpui::test]
    fn open_home_reuses_the_existing_home_tab(cx: &mut TestAppContext) {
        let mgr = manager_in(cx, "cocomo-test-home-reuse");
        mgr.update(cx, |m, cx| m.open_home(cx));
        mgr.update(cx, |m, cx| m.open_home(cx));
        mgr.update(cx, |m, _| assert_eq!(m.len(), 1));
    }

    #[gpui::test]
    fn tab_ids_are_unique_across_managers(cx: &mut TestAppContext) {
        let first = manager_in(cx, "cocomo-test-ids-a");
        let second = manager_in(cx, "cocomo-test-ids-b");
        first.update(cx, |m, cx| m.open_home(cx));
        second.update(cx, |m, cx| m.open_home(cx));
        let first_id = first.read_with(cx, |m, _| m.open_tab_ids()[0].0);
        let second_id = second.read_with(cx, |m, _| m.open_tab_ids()[0].0);
        assert_ne!(first_id, second_id, "tab ids must not collide");
    }

    #[gpui::test]
    fn take_and_insert_move_a_tab_between_managers(cx: &mut TestAppContext) {
        let source = manager_in(cx, "cocomo-test-move-src");
        let target = manager_in(cx, "cocomo-test-move-dst");
        source.update(cx, |m, cx| m.open_home(cx));
        let taken = source.update(cx, |m, _| m.take_session(0));
        let taken = taken.expect("the only tab");
        source.update(cx, |m, _| {
            assert!(m.is_empty());
            assert_eq!(m.active_index(), 0);
        });
        target.update(cx, |m, cx| m.insert_session(taken, None, cx));
        target.update(cx, |m, _| {
            assert_eq!(m.len(), 1);
            assert_eq!(m.active_index(), 0);
            assert!(m.active_session().unwrap().tab_entity.is_home());
        });
    }

    #[gpui::test]
    fn take_session_keeps_the_active_tab_selected(cx: &mut TestAppContext) {
        let mgr = manager_in(cx, "cocomo-test-move-active");
        // Two Home-less tabs would need real endpoints; two home tabs are
        // not possible, so use the tab list directly through move_session.
        mgr.update(cx, |m, cx| m.open_home(cx));
        let taken = mgr.update(cx, |m, _| m.take_session(0)).expect("tab");
        mgr.update(cx, |m, cx| m.insert_session(taken, None, cx));
        mgr.update(cx, |m, _| assert_eq!(m.active_index(), 0));
    }

    #[gpui::test]
    fn move_session_reorders_within_a_window(cx: &mut TestAppContext) {
        let mgr = manager_in(cx, "cocomo-test-reorder");
        mgr.update(cx, |m, cx| m.open_home(cx));
        let ids = mgr.read_with(cx, |m, _| m.open_tab_ids());
        assert_eq!(ids.len(), 1);
        // Reordering to the same position is a no-op, not a panic.
        mgr.update(cx, |m, cx| m.move_session(0, 0, cx));
        mgr.update(cx, |m, cx| m.move_session(0, 5, cx));
        mgr.update(cx, |m, _| assert_eq!(m.len(), 1));
    }

    #[gpui::test]
    fn workspace_snapshot_skips_the_home_tab(cx: &mut TestAppContext) {
        let mgr = manager_in(cx, "cocomo-test-snapshot");
        mgr.update(cx, |m, cx| m.open_home(cx));
        let snapshot = mgr.read_with(cx, |m, _| m.workspace_snapshot());
        assert!(snapshot.tabs.is_empty());
    }

    #[test]
    fn dropped_single_directory_serves_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let (left, ancestor, right) = resolve_dropped_paths(
            SessionType::DirCompare,
            &[dir.path().to_path_buf()],
        )
        .unwrap();
        assert_eq!(left.path(), dir.path());
        assert!(ancestor.is_none());
        assert_eq!(right.path(), dir.path());
    }

    #[test]
    fn dropped_pair_maps_left_to_right() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("left");
        let right = root.path().join("right");
        fs_err::create_dir(&left).unwrap();
        fs_err::create_dir(&right).unwrap();
        let (l, ancestor, r) = resolve_dropped_paths(
            SessionType::DirCompare,
            &[left.clone(), right.clone()],
        )
        .unwrap();
        assert_eq!(l.path(), left);
        assert!(ancestor.is_none());
        assert_eq!(r.path(), right);
    }

    #[test]
    fn dropped_merge_pair_has_no_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("left.txt");
        let right = root.path().join("right.txt");
        fs_err::write(&left, b"a").unwrap();
        fs_err::write(&right, b"b").unwrap();
        let (l, ancestor, r) = resolve_dropped_paths(
            SessionType::TextMerge,
            &[left.clone(), right.clone()],
        )
        .unwrap();
        assert_eq!(l.path(), left);
        assert!(ancestor.is_none());
        assert_eq!(r.path(), right);
    }

    #[test]
    fn dropped_merge_triple_places_the_ancestor_in_the_middle() {
        let root = tempfile::tempdir().unwrap();
        let left = root.path().join("left.txt");
        let ancestor_file = root.path().join("base.txt");
        let right = root.path().join("right.txt");
        fs_err::write(&left, b"a").unwrap();
        fs_err::write(&ancestor_file, b"a").unwrap();
        fs_err::write(&right, b"a").unwrap();
        let (l, ancestor, r) = resolve_dropped_paths(
            SessionType::TextMerge,
            &[left.clone(), ancestor_file.clone(), right.clone()],
        )
        .unwrap();
        assert_eq!(l.path(), left);
        assert_eq!(ancestor.expect("ancestor").path(), ancestor_file);
        assert_eq!(r.path(), right);
    }

    #[test]
    fn dropped_single_file_is_rejected_for_merges() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("f.txt");
        fs_err::write(&file, b"x").unwrap();
        let err = resolve_dropped_paths(
            SessionType::TextMerge,
            std::slice::from_ref(&file),
        )
        .unwrap_err();
        assert!(err.contains("two or three"), "unexpected error: {err}");
    }

    #[test]
    fn dropped_files_are_rejected_for_folder_sessions() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("f.txt");
        fs_err::write(&file, b"x").unwrap();
        let err = resolve_dropped_paths(
            SessionType::DirCompare,
            std::slice::from_ref(&file),
        )
        .unwrap_err();
        assert!(err.contains("not a directory"), "unexpected error: {err}");
    }

    #[test]
    fn dropped_directories_are_rejected_for_text_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_dropped_paths(
            SessionType::TextCompare,
            &[dir.path().to_path_buf()],
        )
        .unwrap_err();
        assert!(err.contains("not a file"), "unexpected error: {err}");
    }

    #[test]
    fn too_many_dropped_paths_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> =
            (0..3).map(|i| root.path().join(format!("p{i}"))).collect();
        let err = resolve_dropped_paths(SessionType::DirCompare, &paths)
            .unwrap_err();
        assert!(err.contains("one or two items"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn prune_history_keeps_the_newest_entries() {
        let dir = tempfile::tempdir().unwrap();
        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for i in 0..(HISTORY_LIMIT as u64 + 2) {
            let path = dir.path().join(format!("s{i}.bcs"));
            config_named(&format!("s{i}"))
                .save_to_file(&path)
                .await
                .unwrap();
            let file =
                std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(base + Duration::from_secs(i)).unwrap();
        }

        prune_history(dir.path()).await.unwrap();

        let remaining = fs_err::read_dir(dir.path()).unwrap().count();
        assert_eq!(remaining, HISTORY_LIMIT);
        // The two oldest snapshots are pruned; the newest survives.
        assert!(!dir.path().join("s0.bcs").exists());
        assert!(!dir.path().join("s1.bcs").exists());
        assert!(
            dir.path()
                .join(format!("s{}.bcs", HISTORY_LIMIT + 1))
                .exists()
        );
    }

    #[tokio::test]
    async fn reload_saved_sorts_by_name_and_reads_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        config_named("zeta")
            .save_to_file(&dir.path().join("zeta.toml"))
            .await
            .unwrap();
        config_named("alpha")
            .save_to_file(&dir.path().join("alpha.toml"))
            .await
            .unwrap();
        fs_err::write(dir.path().join(DEFAULT_MARKER_FILE), "alpha.toml\n")
            .unwrap();

        let (sessions, default_name, _unreadable) =
            reload_saved(dir.path()).await.unwrap();
        let names: Vec<&str> =
            sessions.iter().map(|s| s.config().name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zeta"]);
        assert_eq!(default_name.as_deref(), Some("alpha.toml"));
    }

    #[tokio::test]
    async fn reload_saved_tolerates_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let (sessions, default_name, unreadable) =
            reload_saved(&missing).await.unwrap();
        assert!(sessions.is_empty());
        assert_eq!(default_name, None);
        assert_eq!(unreadable, 0);
    }

    /// Drive the gpui and tokio executors until the global [`LogBuffer`]
    /// records at least one entry at `level`, or the pass budget runs out,
    /// and return the messages found. A tokio-bridged load's completion
    /// wakes from a worker thread, so the executor is allowed to park
    /// between passes.
    fn drive_until_logged(
        cx: &mut TestAppContext,
        level: LogLevel,
    ) -> Vec<String> {
        for _ in 0..500 {
            cx.run_until_parked();
            let messages: Vec<String> = cx.update(|cx| {
                cx.global::<log::LogBuffer>()
                    .entries()
                    .filter(|entry| entry.level == level)
                    .map(|entry| entry.message.to_string())
                    .collect()
            });
            if !messages.is_empty() {
                return messages;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Vec::new()
    }

    /// Drive the gpui and tokio executors until `condition` holds, or the
    /// pass budget runs out and the test panics.
    fn drive_until(
        cx: &mut TestAppContext,
        condition: impl Fn(&mut TestAppContext) -> bool,
    ) {
        for _ in 0..500 {
            cx.run_until_parked();
            if condition(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the expected state was not reached");
    }

    /// A session directory that exists but is not a directory must be
    /// reported as an error, not silently dropped.
    #[gpui::test]
    fn load_recent_sessions_logs_a_directory_error(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(log::LogBuffer::default()));
        // The load completion wakes from a tokio worker thread, so the test
        // executor must be allowed to park and wait for it.
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        // `session_dir` points at a regular file, so `read_dir` fails with
        // ENOTDIR; a missing directory is a tolerated, non-error case.
        let session_file = dir.path().join("sessions");
        fs_err::write(&session_file, b"").unwrap();
        let store = cx.new(|_| SavedSessionStore::new(session_file));
        store.update(cx, |s, cx| s.load_recent_sessions(cx));

        let errors = drive_until_logged(cx, LogLevel::Error);
        assert!(
            !errors.is_empty(),
            "a failing session directory must be logged as an error: \
             {errors:?}"
        );
    }

    /// A session directory that cannot be created (its parent is a regular
    /// file) must be surfaced as an error mentioning the failed creation,
    /// not silently swallowed.
    #[gpui::test]
    fn load_recent_sessions_surfaces_a_session_dir_failure(
        cx: &mut TestAppContext,
    ) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(log::LogBuffer::default()));
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        // `blocker` is a regular file, so creating `blocker/sessions`
        // fails with ENOTDIR.
        let blocker = dir.path().join("blocker");
        fs_err::write(&blocker, b"").unwrap();
        let session_dir = blocker.join("sessions");
        let store = cx.new(|_| SavedSessionStore::new(session_dir));
        store.update(cx, |s, cx| s.load_recent_sessions(cx));

        let errors = drive_until_logged(cx, LogLevel::Error);
        assert!(
            errors.iter().any(|message| message
                .contains("failed to create session directory")),
            "the creation failure must be surfaced: {errors:?}"
        );
        store.read_with(cx, |s, _| {
            assert!(s.recent_sessions().is_empty());
            assert!(s.sessions_load_error().is_some());
        });
    }

    /// The async load creates a missing session directory, so the UI thread
    /// never performs the blocking creation.
    #[gpui::test]
    fn load_recent_sessions_creates_a_missing_directory(
        cx: &mut TestAppContext,
    ) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(log::LogBuffer::default()));
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        assert!(!session_dir.exists());
        let store = cx.new(|_| SavedSessionStore::new(session_dir.clone()));
        store.update(cx, |s, cx| s.load_recent_sessions(cx));

        drive_until(cx, |cx| {
            session_dir.is_dir()
                || store
                    .read_with(cx, |s, _| s.sessions_load_error().is_some())
        });
        store.read_with(cx, |s, _| {
            assert!(
                s.sessions_load_error().is_none(),
                "the load must not fail: {:?}",
                s.sessions_load_error()
            );
        });
        assert!(session_dir.is_dir());
    }

    /// Same as above, for the auto-saved history directory.
    #[gpui::test]
    fn load_history_logs_a_directory_error(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(log::LogBuffer::default()));
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        // `history_dir` is `session_dir`'s sibling `history`; make it a
        // regular file so `read_dir` fails with ENOTDIR.
        let history_file = dir.path().join("history");
        fs_err::write(&history_file, b"").unwrap();
        let session_dir = dir.path().join("sessions");
        let store = cx.new(|_| SavedSessionStore::new(session_dir));
        store.update(cx, |s, cx| s.load_history(cx));

        let errors = drive_until_logged(cx, LogLevel::Error);
        assert!(
            !errors.is_empty(),
            "a failing history directory must be logged as an error: \
             {errors:?}"
        );
    }

    /// A failed load records the error on the store; a subsequent successful
    /// load clears it and fills the list.
    #[gpui::test]
    fn load_recent_sessions_tracks_the_error_state(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(log::LogBuffer::default()));
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        // `session_dir` points at a regular file, so `read_dir` fails with
        // ENOTDIR.
        let session_dir = dir.path().join("sessions");
        fs_err::write(&session_dir, b"").unwrap();
        let store = cx.new(|_| SavedSessionStore::new(session_dir.clone()));
        store.update(cx, |s, cx| s.load_recent_sessions(cx));

        drive_until_logged(cx, LogLevel::Error);
        store.read_with(cx, |s, _| {
            assert!(s.sessions_load_error().is_some());
        });

        // Replace the file with a real directory holding a loadable
        // session: the reload must clear the error and fill the list.
        fs_err::remove_file(&session_dir).unwrap();
        fs_err::create_dir(&session_dir).unwrap();
        let config = config_named("alpha");
        fs_err::write(
            session_dir.join("alpha.toml"),
            config.to_toml().unwrap(),
        )
        .unwrap();
        store.update(cx, |s, cx| s.load_recent_sessions(cx));

        drive_until(cx, |cx| {
            store.read_with(cx, |s, _| !s.recent_sessions().is_empty())
        });
        store.read_with(cx, |s, _| {
            assert!(s.sessions_load_error().is_none());
            assert_eq!(s.recent_sessions().len(), 1);
        });
    }

    /// A failed history load records the error on the store; a missing
    /// history directory is tolerated and clears it again.
    #[gpui::test]
    fn load_history_tracks_the_error_state(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(log::LogBuffer::default()));
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        // The history directory is `session_dir`'s sibling `history`; make
        // it a regular file so `read_dir` fails with ENOTDIR.
        let history_dir = dir.path().join("history");
        fs_err::write(&history_dir, b"").unwrap();
        let store =
            cx.new(|_| SavedSessionStore::new(dir.path().join("sessions")));
        store.update(cx, |s, cx| s.load_history(cx));

        drive_until_logged(cx, LogLevel::Error);
        store.read_with(cx, |s, _| {
            assert!(s.history_load_error().is_some());
        });

        // A missing history directory is not an error: the reload clears
        // the error and leaves the history empty.
        fs_err::remove_file(&history_dir).unwrap();
        store.update(cx, |s, cx| s.load_history(cx));
        drive_until(cx, |cx| {
            store.read_with(cx, |s, _| s.history_load_error().is_none())
        });
        store.read_with(cx, |s, _| {
            assert!(s.history().is_empty());
        });
    }

    /// A corrupted session file is skipped with a warning, not a load
    /// error.
    #[gpui::test]
    fn unreadable_session_files_warn_but_do_not_fail(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.update(|cx| cx.set_global(log::LogBuffer::default()));
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        fs_err::create_dir(&session_dir).unwrap();
        fs_err::write(
            session_dir.join("corrupt.toml"),
            b"this is not a session config",
        )
        .unwrap();
        let store = cx.new(|_| SavedSessionStore::new(session_dir));
        store.update(cx, |s, cx| s.load_recent_sessions(cx));

        let warnings = drive_until_logged(cx, LogLevel::Warning);
        assert!(
            !warnings.is_empty(),
            "a corrupted session file must be logged as a warning: \
             {warnings:?}"
        );
        store.read_with(cx, |s, _| {
            assert!(s.sessions_load_error().is_none());
            assert!(s.recent_sessions().is_empty());
        });
    }

    /// A session whose name contains characters that are unsafe for file
    /// names is saved under the sanitized stem with the shared `.toml`
    /// extension, while the raw name survives as the display name inside
    /// the file.
    #[gpui::test]
    fn save_config_writes_a_sanitized_toml_file(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        let store = cx.new(|_| SavedSessionStore::new(session_dir.clone()));

        let task = store.update(cx, |s, cx| {
            s.save_config(&config_named("abc vs zyx"), cx)
        });
        cx.spawn(|_| async move {
            task.await.expect("the save must succeed");
        })
        .detach();

        let saved = session_dir.join("abc_vs_zyx.toml");
        drive_until(cx, |_| saved.exists());
        assert!(!session_dir.join("abc vs zyx.toml").exists());
        let content = fs_err::read_to_string(&saved).unwrap();
        assert!(
            content.contains("abc vs zyx"),
            "the display name must stay raw: {content}"
        );
    }

    /// The directory holding saved sessions must be created owner-only.
    #[cfg(unix)]
    #[gpui::test]
    fn save_config_creates_a_private_sessions_dir(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        let _rt = init_tokio_handle();
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        let store = cx.new(|_| SavedSessionStore::new(session_dir.clone()));

        let task = store
            .update(cx, |s, cx| s.save_config(&config_named("alpha"), cx));
        cx.spawn(|_| async move {
            task.await.expect("the save must succeed");
        })
        .detach();

        drive_until(cx, |_| session_dir.join("alpha.toml").exists());
        // Sessions name local paths, so the directory created for them must
        // be owner-only, regardless of the process umask.
        let mode =
            fs_err::metadata(&session_dir).unwrap().permissions().mode()
                & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// The auto-saved history directory, a sibling of the sessions
    /// directory, must be created owner-only as well.
    #[cfg(unix)]
    #[gpui::test]
    fn record_history_creates_a_private_history_dir(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        let _rt = init_tokio_handle();
        cx.executor().allow_parking();

        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        let history_dir = dir.path().join("history");
        let store = cx.new(|_| SavedSessionStore::new(session_dir));

        store.update(cx, |s, cx| {
            s.record_history(config_named("alpha"), cx);
        });

        let snapshot_written = || {
            fs_err::read_dir(&history_dir).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry.path().extension().and_then(|e| e.to_str())
                        == Some(HISTORY_FILE_EXT)
                })
            })
        };
        drive_until(cx, |_| snapshot_written());
        // History snapshots hold the same local paths as saved sessions, so
        // their directory must be owner-only, regardless of the process
        // umask.
        let mode =
            fs_err::metadata(&history_dir).unwrap().permissions().mode()
                & 0o777;
        assert_eq!(mode, 0o700);
    }
}
