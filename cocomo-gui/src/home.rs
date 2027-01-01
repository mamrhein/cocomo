// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Home view: the start screen for launching and reopening sessions.
//!
//! [`HomeView`] renders as a tab (see [`crate::tabview::TabEntity`]). Its
//! left region offers large per-type launcher cards that accept file-system
//! drops (one item for both sides, two items for left and right); its right
//! panel lists saved sessions (searchable, with a context menu) and the
//! auto-saved history of recently opened sessions.

use std::{cell::Cell, path::PathBuf, sync::Arc};

use cocomo_lib::{
    Endpoint, LocalEndpoints, Provider, SessionConfig, SessionType, Url, ZipFs,
};
use gpui::{
    App, AsyncApp, ClickEvent, Context, ElementId, Entity, ExternalPaths,
    FocusHandle, Focusable, FontWeight, Hsla, KeyBinding, PathPromptOptions,
    Render, SharedString, Subscription, Window, actions,
    assets::IconName,
    component::{
        ActiveTheme, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariant, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        menu::{ContextMenuExt as _, PopupMenuItem},
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::{
    file_formats::FileViewKind,
    log::{self, LogLevel},
    session_manager::{GuiSessionManager, SavedSession},
};

// ---------------------------------------------------------------------------
// Actions and key bindings
// ---------------------------------------------------------------------------

actions!(
    home,
    [OpenSavedSession, SelectSessionNext, SelectSessionPrev]
);

/// Key bindings for the Home view's saved-session list.
///
/// Bound globally but handled only while the Home view is in the focused
/// region, so they never collide with the folder view's own `enter`.
pub fn home_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("down", SelectSessionNext, None),
        KeyBinding::new("up", SelectSessionPrev, None),
        KeyBinding::new("enter", OpenSavedSession, None),
    ]
}

// ---------------------------------------------------------------------------
// Launcher prompt flows
// ---------------------------------------------------------------------------

/// Ask for two files in sequence, then open a file-pair tab of the given
/// view kind.
///
/// The second dialog is only shown after the first file is chosen;
/// cancelling either step abandons the flow silently.
fn prompt_file_pair(
    kind: FileViewKind,
    mgr: Entity<GuiSessionManager>,
    cx: &mut App,
) {
    let options = |prompt: &'static str| PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(prompt.into()),
    };
    let left_receiver = cx.prompt_for_paths(options("Choose the left file"));
    cx.spawn(move |cx: &mut AsyncApp| {
        let cx = cx.clone();
        async move {
            let Ok(Ok(Some(paths))) = left_receiver.await else {
                return;
            };
            let Some(left) = paths.into_iter().next() else {
                return;
            };
            let right_receiver = cx.update(|cx| {
                cx.prompt_for_paths(options("Choose the right file"))
            });
            let Ok(Ok(Some(paths))) = right_receiver.await else {
                return;
            };
            let Some(right) = paths.into_iter().next() else {
                return;
            };
            cx.update(|cx| {
                let local = LocalEndpoints::new();
                let left = local.endpoint(left);
                let right = local.endpoint(right);
                mgr.update(cx, |m, cx| {
                    m.add_file_pair_tab(kind, left, right, None, cx);
                });
            });
        }
    })
    .detach();
}

/// Ask for a left, right, and ancestor file in sequence, then open a
/// Text Merge tab.
///
/// Cancelling the left or right prompt abandons the flow; cancelling the
/// ancestor prompt opens a two-way merge instead, as the dialog text
/// announces.
fn prompt_text_merge_triple(mgr: Entity<GuiSessionManager>, cx: &mut App) {
    let options = |prompt: &'static str| PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(prompt.into()),
    };
    let left_receiver = cx.prompt_for_paths(options("Choose the left file"));
    cx.spawn(move |cx: &mut AsyncApp| {
        let cx = cx.clone();
        async move {
            let Ok(Ok(Some(paths))) = left_receiver.await else {
                return;
            };
            let Some(left) = paths.into_iter().next() else {
                return;
            };
            let right_receiver = cx.update(|cx| {
                cx.prompt_for_paths(options("Choose the right file"))
            });
            let Ok(Ok(Some(paths))) = right_receiver.await else {
                return;
            };
            let Some(right) = paths.into_iter().next() else {
                return;
            };
            let ancestor_receiver = cx.update(|cx| {
                cx.prompt_for_paths(options(
                    "Choose the ancestor file (Cancel for a two-way merge)",
                ))
            });
            let local = LocalEndpoints::new();
            let ancestor = match ancestor_receiver.await {
                Ok(Ok(Some(paths))) => {
                    paths.into_iter().next().map(|p| local.endpoint(p))
                }
                _ => None,
            };
            cx.update(|cx| {
                let left = local.endpoint(left);
                let right = local.endpoint(right);
                mgr.update(cx, |m, cx| {
                    m.add_text_merge_tab(left, right, ancestor, cx);
                });
            });
        }
    })
    .detach();
}

/// Turn a picked path into a folder endpoint.
///
/// A directory becomes a local endpoint; a `.zip` file is opened as a
/// read-only archive side (the archive provider).
fn folder_or_archive_endpoint(
    local: &LocalEndpoints,
    path: PathBuf,
) -> anyhow::Result<Endpoint> {
    if path.is_file() {
        anyhow::ensure!(
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip")),
            "Only .zip archives can be used as a folder side, not {}.",
            path.display()
        );
        // The label of a zip provider names its archive, so two archives
        // never share a cache namespace.
        let zip = ZipFs::open(&path)?;
        let mut url = Url::from_path(&path);
        url.scheme = Url::ZIP_SCHEME.to_string();
        Ok(Endpoint::new(Arc::new(Provider::Zip(zip)), url))
    } else {
        Ok(local.endpoint(path))
    }
}

/// Ask for two folders in sequence, then open a Folder Sync tab.
///
/// Either side may also be a `.zip` archive, which opens as a read-only
/// folder side. The second dialog is only shown after the first folder
/// is chosen; cancelling either step abandons the flow silently.
fn prompt_dir_pair(mgr: Entity<GuiSessionManager>, cx: &mut App) {
    let options = |prompt: &'static str| PathPromptOptions {
        files: true,
        directories: true,
        multiple: false,
        prompt: Some(prompt.into()),
    };
    let left_receiver =
        cx.prompt_for_paths(options("Choose the left folder or ZIP archive"));
    cx.spawn(move |cx: &mut AsyncApp| {
        let cx = cx.clone();
        async move {
            let Ok(Ok(Some(paths))) = left_receiver.await else {
                return;
            };
            let Some(left) = paths.into_iter().next() else {
                return;
            };
            let right_receiver = cx.update(|cx| {
                cx.prompt_for_paths(options(
                    "Choose the right folder or ZIP archive",
                ))
            });
            let Ok(Ok(Some(paths))) = right_receiver.await else {
                return;
            };
            let Some(right) = paths.into_iter().next() else {
                return;
            };
            let opened = cx.update(|cx| -> anyhow::Result<()> {
                let local = LocalEndpoints::new();
                let left = folder_or_archive_endpoint(&local, left)?;
                let right = folder_or_archive_endpoint(&local, right)?;
                mgr.update(cx, |m, cx| {
                    m.add_folder_tab_with_type(
                        SessionType::DirSync,
                        left,
                        right,
                        None,
                        cx,
                    );
                });
                Ok(())
            });
            if let Err(err) = opened {
                cx.update(|cx| {
                    log::push(
                        LogLevel::Error,
                        format!("Cannot open folder session: {err}."),
                        cx,
                    );
                });
            }
        }
    })
    .detach();
}

/// Ask for a left, right, and ancestor folder in sequence, then open a
/// Folder Merge tab.
///
/// Any side may also be a `.zip` archive, which opens as a read-only
/// folder side. Unlike a text merge, a folder merge needs an ancestor,
/// so cancelling the ancestor prompt abandons the flow silently rather
/// than falling back to a two-way merge.
fn prompt_dir_triple(mgr: Entity<GuiSessionManager>, cx: &mut App) {
    let options = |prompt: &'static str| PathPromptOptions {
        files: true,
        directories: true,
        multiple: false,
        prompt: Some(prompt.into()),
    };
    let left_receiver =
        cx.prompt_for_paths(options("Choose the left folder or ZIP archive"));
    cx.spawn(move |cx: &mut AsyncApp| {
        let cx = cx.clone();
        async move {
            let Ok(Ok(Some(paths))) = left_receiver.await else {
                return;
            };
            let Some(left) = paths.into_iter().next() else {
                return;
            };
            let right_receiver = cx.update(|cx| {
                cx.prompt_for_paths(options(
                    "Choose the right folder or ZIP archive",
                ))
            });
            let Ok(Ok(Some(paths))) = right_receiver.await else {
                return;
            };
            let Some(right) = paths.into_iter().next() else {
                return;
            };
            let ancestor_receiver = cx.update(|cx| {
                cx.prompt_for_paths(options(
                    "Choose the ancestor folder or ZIP archive",
                ))
            });
            let Ok(Ok(Some(paths))) = ancestor_receiver.await else {
                return;
            };
            let Some(ancestor) = paths.into_iter().next() else {
                return;
            };
            let opened = cx.update(|cx| -> anyhow::Result<()> {
                let local = LocalEndpoints::new();
                let left = folder_or_archive_endpoint(&local, left)?;
                let right = folder_or_archive_endpoint(&local, right)?;
                let ancestor = folder_or_archive_endpoint(&local, ancestor)?;
                mgr.update(cx, |m, cx| {
                    m.add_folder_tab_with_type(
                        SessionType::DirMerge,
                        left,
                        right,
                        Some(ancestor),
                        cx,
                    );
                });
                Ok(())
            });
            if let Err(err) = opened {
                cx.update(|cx| {
                    log::push(
                        LogLevel::Error,
                        format!("Cannot open folder session: {err}."),
                        cx,
                    );
                });
            }
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Launcher cards
// ---------------------------------------------------------------------------

/// One large launcher card in the new-session grid.
///
/// The card div owns the drop target (a [`Button`] cannot carry drop
/// listeners); the button inside owns the click. A drop needs no preceding
/// mouse-down, and a click has no active drag, so the two never collide.
fn session_card(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    drop_kind: Option<SessionType>,
    session_manager: Entity<GuiSessionManager>,
    cx: &App,
) -> gpui::AnyElement {
    let theme = cx.theme();
    let primary = theme.primary;

    let button = Button::new(ElementId::Name(format!("{id}-launch").into()))
        .icon(icon)
        .label(title)
        .outline()
        .large();
    let mgr = session_manager.clone();
    let button = match drop_kind {
        Some(SessionType::TextCompare) => button.on_click(move |_, _, cx| {
            prompt_file_pair(FileViewKind::Text, mgr.clone(), cx);
        }),
        Some(SessionType::TableCompare) => button.on_click(move |_, _, cx| {
            prompt_file_pair(FileViewKind::Table, mgr.clone(), cx);
        }),
        Some(SessionType::HexCompare) => button.on_click(move |_, _, cx| {
            prompt_file_pair(FileViewKind::Hex, mgr.clone(), cx);
        }),
        Some(SessionType::PixCompare) => button.on_click(move |_, _, cx| {
            prompt_file_pair(FileViewKind::Picture, mgr.clone(), cx);
        }),
        Some(SessionType::TextMerge) => button.on_click(move |_, _, cx| {
            prompt_text_merge_triple(mgr.clone(), cx);
        }),
        Some(SessionType::DirSync) => button.on_click(move |_, _, cx| {
            prompt_dir_pair(mgr.clone(), cx);
        }),
        Some(SessionType::DirMerge) => button.on_click(move |_, _, cx| {
            prompt_dir_triple(mgr.clone(), cx);
        }),
        // Folder Compare (and the Home fallback): an empty folder tab.
        _ => button.on_click(move |_, _, cx| {
            mgr.update(cx, |m, cx| m.add_new_folder_tab(cx));
        }),
    };

    let card = div()
        .id(ElementId::Name(format!("{id}-card").into()))
        .flex()
        .items_center()
        .justify_center()
        .w_56()
        .p_2()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .child(button);

    match drop_kind {
        Some(kind) => card
            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                style.border_color(primary)
            })
            .on_drop::<ExternalPaths>(move |paths, _, cx| {
                session_manager.update(cx, |m, cx| {
                    m.start_dropped_session(kind, paths.paths(), cx);
                });
            })
            .into_any_element(),
        None => card.into_any_element(),
    }
}

// ---------------------------------------------------------------------------
// Dialog helpers
// ---------------------------------------------------------------------------

/// Open the rename dialog for a saved session file.
fn open_rename_dialog(
    mgr: Entity<GuiSessionManager>,
    path: std::path::PathBuf,
    current_name: String,
    window: &mut Window,
    cx: &mut App,
) {
    // Created before opening: the dialog builder re-runs on every layer
    // rebuild, so persistent entities must live outside it.
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("Session name")
            .default_value(current_name)
    });
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            input.focus_handle(cx).focus(window, cx);
        }
        let rename_mgr = mgr.clone();
        let rename_path = path.clone();
        let rename_input = input.clone();
        dialog
            .title("Rename session")
            .child(Input::new(&input))
            .footer(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("rename_cancel").label("Cancel").on_click(
                            |_, window, cx| {
                                window.close_dialog(cx);
                            },
                        ),
                    )
                    .child(
                        Button::new("rename_ok")
                            .label("Rename")
                            .primary()
                            .on_click(move |_, window, cx| {
                                let name = rename_input
                                    .read(cx)
                                    .value()
                                    .trim()
                                    .to_string();
                                if !name.is_empty() {
                                    rename_mgr.update(cx, |m, cx| {
                                        m.rename_saved_session(
                                            rename_path.clone(),
                                            name,
                                            cx,
                                        );
                                    });
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

/// Working state of an open session-settings dialog.
///
/// The dialog builder re-runs on every layer rebuild, so the edited
/// checkbox values live here rather than in the builder closure.
struct SettingsDraft {
    compare_files: bool,
    compare_structure: bool,
    ignore_whitespace: bool,
    show_hidden: bool,
}

/// One checkbox bound to a `bool` field of the settings draft.
fn draft_checkbox(
    id: &'static str,
    label: &'static str,
    checked: bool,
    draft: Entity<SettingsDraft>,
    set: fn(&mut SettingsDraft, bool),
) -> Checkbox {
    Checkbox::new(ElementId::Name(id.into()))
        .label(label)
        .checked(checked)
        .on_click(move |checked, _, cx| {
            let checked = *checked;
            draft.update(cx, |d, cx| {
                set(d, checked);
                cx.notify();
            });
        })
}

/// Parse name-filter textarea contents into glob patterns: one pattern
/// per line, trimmed, with empty lines dropped.
fn parse_name_filter(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Persist an edited session config, then refresh the saved-session list
/// when the write succeeded.
fn save_settings(
    mgr: Entity<GuiSessionManager>,
    config: SessionConfig,
    cx: &mut App,
) {
    let store = mgr.read(cx).store().clone();
    let task = store.update(cx, |store, cx| store.save_config(&config, cx));
    cx.spawn(move |cx: &mut AsyncApp| {
        let cx = cx.clone();
        async move {
            match task.await {
                Ok(()) => {
                    cx.update(|cx| {
                        store.update(cx, |store, cx| {
                            store.load_recent_sessions(cx);
                        });
                    });
                }
                Err(e) => {
                    cx.update(|cx| {
                        log::push(
                            LogLevel::Error,
                            format!("Couldn't save session settings. {e}"),
                            cx,
                        );
                    });
                }
            }
        }
    })
    .detach();
}

/// Open the "Edit settings…" dialog for a saved session.
///
/// Edits a subset of the session's settings; Save writes the config back
/// to its file and reloads the saved-session list.
fn open_settings_dialog(
    mgr: Entity<GuiSessionManager>,
    config: SessionConfig,
    window: &mut Window,
    cx: &mut App,
) {
    // Created before opening: the dialog builder re-runs on every layer
    // rebuild, so persistent entities must live outside it.
    let name_filter = config.settings.name_filter.join("\n");
    let name_filter_input = cx.new(|cx| {
        TextareaState::new(window, cx)
            .placeholder("One glob pattern per line")
            .default_value(name_filter)
    });
    let draft = cx.new(|_| SettingsDraft {
        compare_files: config.settings.compare_files,
        compare_structure: config.settings.compare_structure,
        ignore_whitespace: config.settings.ignore_whitespace,
        show_hidden: config.settings.show_hidden,
    });
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            name_filter_input.focus_handle(cx).focus(window, cx);
        }
        let body = v_flex()
            .gap_3()
            .child(draft_checkbox(
                "settings_compare_files",
                "Compare file contents",
                draft.read(cx).compare_files,
                draft.clone(),
                |d, checked| d.compare_files = checked,
            ))
            .child(draft_checkbox(
                "settings_compare_structure",
                "Compare directory structure",
                draft.read(cx).compare_structure,
                draft.clone(),
                |d, checked| d.compare_structure = checked,
            ))
            .child(draft_checkbox(
                "settings_ignore_whitespace",
                "Ignore whitespace",
                draft.read(cx).ignore_whitespace,
                draft.clone(),
                |d, checked| d.ignore_whitespace = checked,
            ))
            .child(draft_checkbox(
                "settings_show_hidden",
                "Show hidden entries",
                draft.read(cx).show_hidden,
                draft.clone(),
                |d, checked| d.show_hidden = checked,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("Name filter (one glob pattern per line)"),
                    )
                    .child(Textarea::new(&name_filter_input).h(rems(5.))),
            );

        let draft_ok = draft.clone();
        let filter_ok = name_filter_input.clone();
        let save_mgr = mgr.clone();
        let save_config = config.clone();
        dialog.title("Session settings").child(body).footer(
            h_flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("settings_cancel").label("Cancel").on_click(
                        |_, window, cx| {
                            window.close_dialog(cx);
                        },
                    ),
                )
                .child(
                    Button::new("settings_ok")
                        .label("Save")
                        .primary()
                        .on_click(move |_, window, cx| {
                            let mut config = save_config.clone();
                            {
                                let d = draft_ok.read(cx);
                                config.settings.compare_files =
                                    d.compare_files;
                                config.settings.compare_structure =
                                    d.compare_structure;
                                config.settings.ignore_whitespace =
                                    d.ignore_whitespace;
                                config.settings.show_hidden = d.show_hidden;
                            }
                            config.settings.name_filter =
                                parse_name_filter(&filter_ok.read(cx).value());
                            save_settings(save_mgr.clone(), config, cx);
                            window.close_dialog(cx);
                        }),
                ),
        )
    });
}

/// Confirm and delete a saved session file. Deletion cannot be undone, so
/// the confirm uses the danger variant.
fn open_delete_confirm(
    mgr: Entity<GuiSessionManager>,
    path: std::path::PathBuf,
    name: String,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_alert_dialog(cx, move |alert, _, _| {
        // Clone per builder call: the builder is an `Fn` closure that may
        // run on every layer rebuild.
        let delete_mgr = mgr.clone();
        let delete_path = path.clone();
        alert
            .confirm()
            .title(format!("Delete \"{name}\"?"))
            .description(
                "The saved session file is removed. This cannot be undone.",
            )
            .ok_text("Delete")
            .ok_variant(ButtonVariant::Danger)
            .on_ok(move |_, _, cx| {
                delete_mgr.update(cx, |m, cx| {
                    m.delete_saved_session(delete_path.clone(), cx);
                });
                true
            })
    });
}

// ---------------------------------------------------------------------------
// Home View
// ---------------------------------------------------------------------------

/// The Home start screen: new-session launchers and saved sessions.
///
/// Keyboard focus lives on the view's root; the up/down/enter actions walk
/// and open the saved-session list. The view never requests focus from its
/// own `render` (the window root focuses it on tab activation).
pub struct HomeView {
    focus_handle: FocusHandle,
    session_manager: Entity<GuiSessionManager>,
    /// Search field filtering the saved-session list. Created lazily in
    /// `render` because `InputState` needs a window handle.
    search_input: Option<Entity<InputState>>,
    /// Subscription that re-renders on search changes and opens on Enter.
    _search_subscription: Option<Subscription>,
    /// Observer of the session manager, keeping the lists current.
    _manager_subscription: Subscription,
    /// Selected row in the filtered saved-session list.
    selected_index: Option<usize>,
}

impl HomeView {
    pub fn new(
        session_manager: Entity<GuiSessionManager>,
        cx: &mut Context<Self>,
    ) -> Self {
        let _manager_subscription =
            cx.observe(&session_manager, |_, _, cx| cx.notify());
        Self {
            focus_handle: cx.focus_handle(),
            session_manager,
            search_input: None,
            _search_subscription: None,
            _manager_subscription,
            selected_index: None,
        }
    }

    pub fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// The saved sessions matching the current search text, in list order.
    fn filtered_saved(&self, cx: &App) -> Vec<SavedSession> {
        let query = self
            .search_input
            .as_ref()
            .map(|input| input.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();
        let mgr = self.session_manager.read(cx);
        mgr.recent_sessions(cx)
            .into_iter()
            .filter(|saved| {
                query.is_empty()
                    || saved.config().name.to_lowercase().contains(&query)
            })
            .collect()
    }

    /// Open the selected saved session, or the first one when nothing is
    /// selected yet.
    fn open_active_saved(&mut self, cx: &mut Context<Self>) {
        let saved = self.filtered_saved(cx);
        let Some(index) = self
            .selected_index
            .or_else(|| (!saved.is_empty()).then_some(0))
        else {
            return;
        };
        let Some(entry) = saved.get(index) else {
            return;
        };
        let config = entry.config().clone();
        self.session_manager.update(cx, |m, cx| {
            if let Err(e) = m.open_saved(config, cx) {
                log::push(
                    LogLevel::Error,
                    format!("Open session failed: {e}"),
                    cx,
                );
            }
        });
    }

    fn select_next(
        &mut self,
        _: &SelectSessionNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.filtered_saved(cx).len();
        if count > 0 {
            self.selected_index = Some(
                self.selected_index.map_or(0, |ix| (ix + 1).min(count - 1)),
            );
            cx.notify();
        }
    }

    fn select_prev(
        &mut self,
        _: &SelectSessionPrev,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.filtered_saved(cx).is_empty() {
            return;
        }
        self.selected_index =
            Some(self.selected_index.map_or(0, |ix| ix.saturating_sub(1)));
        cx.notify();
    }

    fn open_selected(
        &mut self,
        _: &OpenSavedSession,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_active_saved(cx);
    }

    /// One row of the saved-session list: click selects, double-click
    /// opens, and the context menu carries rename, settings, delete, and
    /// default.
    fn saved_row(
        &self,
        index: usize,
        entry: &SavedSession,
        is_default: bool,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = cx.theme();
        let name: SharedString = entry.config().name.clone().into();
        let path = entry.path().to_path_buf();

        let open_mgr = self.session_manager.clone();
        let open_config = entry.config().clone();
        let rename_mgr = self.session_manager.clone();
        let rename_path = path.clone();
        let rename_name = entry.config().name.clone();
        let delete_mgr = self.session_manager.clone();
        let delete_path = path.clone();
        let delete_name = entry.config().name.clone();
        let settings_mgr = self.session_manager.clone();
        let settings_config = entry.config().clone();
        let default_mgr = self.session_manager.clone();
        let default_path = path.clone();

        div()
            .id(ElementId::Name(path.to_string_lossy().into_owned().into()))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .hover(|style| style.bg(theme.muted))
            .when(index % 2 == 1 && !selected, |row| row.bg(theme.table_even))
            .when(selected, |row| row.bg(theme.accent))
            .child(div().flex_1().min_w_0().truncate().child(name))
            .when(is_default, |row| {
                row.child(
                    div()
                        .text_xs()
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground)
                        .child("Default"),
                )
            })
            .on_click(cx.listener(
                move |this, event: &ClickEvent, window: &mut Window, cx| {
                    this.selected_index = Some(index);
                    if event.click_count() >= 2 {
                        this.open_active_saved(cx);
                    } else {
                        // Keep keyboard focus on the view so up/down/enter
                        // keep working after a click.
                        this.focus_handle.focus(window, cx);
                    }
                    cx.notify();
                },
            ))
            .context_menu(move |menu, _, _| {
                // Clone per builder call: the builder is an `Fn` closure
                // that may run on every menu open.
                let open_mgr = open_mgr.clone();
                let open_config = open_config.clone();
                let rename_mgr = rename_mgr.clone();
                let rename_path = rename_path.clone();
                let rename_name = rename_name.clone();
                let delete_mgr = delete_mgr.clone();
                let delete_path = delete_path.clone();
                let delete_name = delete_name.clone();
                let settings_mgr = settings_mgr.clone();
                let settings_config = settings_config.clone();
                let default_mgr = default_mgr.clone();
                let default_path = default_path.clone();
                menu.item(PopupMenuItem::new("Open").on_click(
                    move |_, _, cx| {
                        open_mgr.update(cx, |m, cx| {
                            if let Err(e) =
                                m.open_saved(open_config.clone(), cx)
                            {
                                log::push(
                                    LogLevel::Error,
                                    format!("Open session failed: {e}"),
                                    cx,
                                );
                            }
                        });
                    },
                ))
                .item(PopupMenuItem::new("Rename…").on_click(
                    move |_, window, cx| {
                        open_rename_dialog(
                            rename_mgr.clone(),
                            rename_path.clone(),
                            rename_name.clone(),
                            window,
                            cx,
                        );
                    },
                ))
                .item(PopupMenuItem::new("Edit settings…").on_click(
                    move |_, window, cx| {
                        open_settings_dialog(
                            settings_mgr.clone(),
                            settings_config.clone(),
                            window,
                            cx,
                        );
                    },
                ))
                .item(PopupMenuItem::new("Delete…").on_click(
                    move |_, window, cx| {
                        open_delete_confirm(
                            delete_mgr.clone(),
                            delete_path.clone(),
                            delete_name.clone(),
                            window,
                            cx,
                        );
                    },
                ))
                .item(
                    PopupMenuItem::new(if is_default {
                        "Unset as default"
                    } else {
                        "Set as default"
                    })
                    .on_click(move |_, _, cx| {
                        default_mgr.update(cx, |m, cx| {
                            m.set_default_session(default_path.clone(), cx);
                        });
                    }),
                )
            })
            .into_any_element()
    }

    /// One row of the auto-saved history list. History is transient, so a
    /// single click opens it and there is no context menu.
    fn history_row(
        index: usize,
        entry: &SavedSession,
        stripe: Hsla,
        session_manager: Entity<GuiSessionManager>,
    ) -> gpui::AnyElement {
        let config = entry.config().clone();
        let tooltip: SharedString = format!(
            "{} vs {}",
            config.left.path.display(),
            config.right.path.display()
        )
        .into();
        div()
            .w_full()
            .rounded_md()
            .when(index % 2 == 1, |row| row.bg(stripe))
            .child(
                Button::new(ElementId::Name(
                    format!("history-{}", entry.path().display()).into(),
                ))
                .label(config.name.clone())
                .ghost()
                .small()
                .w_full()
                .justify_start()
                .truncate()
                .tooltip(tooltip)
                .on_click(move |_, _, cx| {
                    session_manager.update(cx, |m, cx| {
                        if let Err(e) = m.open_saved(config.clone(), cx) {
                            log::push(
                                LogLevel::Error,
                                format!("Open session failed: {e}"),
                                cx,
                            );
                        }
                    });
                }),
            )
            .into_any_element()
    }
}

impl Focusable for HomeView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for HomeView {
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Create the search input on first render: re-render on every
        // change so the list filters live, and open on Enter.
        if self.search_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Search sessions")
            });
            self._search_subscription = Some(cx.subscribe(
                &input,
                |this, _input, event, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => {
                        this.open_active_saved(cx);
                    }
                    _ => {}
                },
            ));
            self.search_input = Some(input);
        }

        // Copy the theme colors up front: `cx.theme()` borrows the app,
        // and building rows needs mutable app access.
        let (bg, fg, border, muted_foreground, table_even, danger) = {
            let theme = cx.theme();
            (
                theme.background,
                theme.foreground,
                theme.border,
                theme.muted_foreground,
                theme.table_even,
                theme.danger,
            )
        };
        let focus_handle = self.focus_handle(cx);
        let query_empty = self
            .search_input
            .as_ref()
            .is_none_or(|input| input.read(cx).value().trim().is_empty());

        let saved = self.filtered_saved(cx);
        // Drop a selection that the current filter no longer contains.
        if let Some(ix) = self.selected_index
            && ix >= saved.len()
        {
            self.selected_index = None;
        }

        // Reading the store through the manager also registers it as a
        // render dependency, so a load error landing later re-renders this
        // view without an explicit subscription.
        let (history, default_name, sessions_error, history_error) = {
            let mgr = self.session_manager.read(cx);
            (
                if query_empty {
                    mgr.history(cx)
                } else {
                    Vec::new()
                },
                mgr.default_session_name(cx),
                mgr.sessions_load_error(cx),
                mgr.history_load_error(cx),
            )
        };

        let mgr = self.session_manager.clone();
        let cards = h_flex()
            .flex_wrap()
            .gap_3()
            .items_start()
            .child(session_card(
                "folder-compare",
                IconName::Folder,
                "Folder Compare",
                Some(SessionType::DirCompare),
                mgr.clone(),
                cx,
            ))
            .child(session_card(
                "text-compare",
                IconName::FileDiff,
                "Text Compare",
                Some(SessionType::TextCompare),
                mgr.clone(),
                cx,
            ))
            .child(session_card(
                "text-merge",
                IconName::Merge,
                "Text Merge",
                Some(SessionType::TextMerge),
                mgr.clone(),
                cx,
            ))
            .child(session_card(
                "folder-sync",
                IconName::FolderSync,
                "Folder Sync",
                Some(SessionType::DirSync),
                mgr.clone(),
                cx,
            ))
            .child(session_card(
                "folder-merge",
                IconName::GitMerge,
                "Folder Merge",
                Some(SessionType::DirMerge),
                mgr.clone(),
                cx,
            ))
            .child(session_card(
                "table-compare",
                IconName::Table,
                "Table Compare",
                Some(SessionType::TableCompare),
                mgr.clone(),
                cx,
            ))
            .child(session_card(
                "hex-compare",
                IconName::Binary,
                "Hex Compare",
                Some(SessionType::HexCompare),
                mgr.clone(),
                cx,
            ))
            .child(session_card(
                "picture-compare",
                IconName::Image,
                "Picture Compare",
                Some(SessionType::PixCompare),
                mgr.clone(),
                cx,
            ));

        let left = v_flex()
            .id(ElementId::Name("home-new-scroll".into()))
            .flex_1()
            .min_w_0()
            .overflow_y_scroll()
            .p_6()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("New session"),
                    )
                    .child(
                        div().text_sm().text_color(muted_foreground).child(
                            "Pick a session type, or drop one or two items \
                             onto a card to start it.",
                        ),
                    ),
            )
            .child(cards);

        let mut rows = Vec::new();
        for (index, entry) in saved.iter().enumerate() {
            let is_default = default_name.as_deref().is_some_and(|name| {
                entry.path().file_name().is_some_and(|file| file == name)
            });
            let selected = self.selected_index == Some(index);
            rows.push(self.saved_row(index, entry, is_default, selected, cx));
        }
        let history_rows: Vec<gpui::AnyElement> = history
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                Self::history_row(index, entry, table_even, mgr.clone())
            })
            .collect();

        let right = v_flex()
            .w_80()
            .flex_shrink_0()
            .border_l_1()
            .border_color(border)
            .p_4()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Saved sessions"),
            )
            .child(Input::new(
                self.search_input
                    .as_ref()
                    .expect("search input created above"),
            ))
            .child(
                v_flex()
                    .id(ElementId::Name("saved-scroll".into()))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_0p5()
                    .when(saved.is_empty(), |list| {
                        // A failed load explains the empty list instead of
                        // the neutral hint, painted in the danger color so
                        // the error state stays distinct from "nothing yet".
                        let (message, color) = if query_empty {
                            match sessions_error {
                                Some(err) => (err, danger),
                                None => (
                                    SharedString::from(
                                        "No saved sessions yet.",
                                    ),
                                    muted_foreground,
                                ),
                            }
                        } else {
                            (
                                SharedString::from(
                                    "No sessions match the search.",
                                ),
                                muted_foreground,
                            )
                        };
                        list.child(
                            div().text_xs().text_color(color).child(message),
                        )
                    })
                    .children(rows)
                    .when(query_empty, |list| {
                        list.child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .pt_3()
                                .child("History"),
                        )
                        .when(history.is_empty(), |list| {
                            let (message, color) = match history_error {
                                Some(err) => (err, danger),
                                None => (
                                    SharedString::from(
                                        "No recently opened sessions.",
                                    ),
                                    muted_foreground,
                                ),
                            };
                            list.child(
                                div()
                                    .text_xs()
                                    .text_color(color)
                                    .child(message),
                            )
                        })
                        .children(history_rows)
                    }),
            );

        div()
            .key_context("Home")
            .track_focus(&focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(fg)
            .text_sm()
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::open_selected))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(left)
                    .child(right),
            )
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn parse_name_filter_splits_trims_and_drops_empties(
        _cx: &mut gpui::TestAppContext,
    ) {
        assert_eq!(
            parse_name_filter(" *.rs\n*.toml\n\n  \n  README*  \n"),
            vec!["*.rs".to_string(), "*.toml".into(), "README*".into()]
        );
        assert!(parse_name_filter("").is_empty());
        assert!(parse_name_filter("\n\n").is_empty());
    }
}
