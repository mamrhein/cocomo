// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Filesystem operations: touch, rename, exchange, folders, copy, exclude,
//! and ignored names.

use std::{ffi::OsStr, future::Future};

use gpui::Context;

use super::{
    AppState,
    session::entry_endpoints,
    view::{StatusCategory, status_category},
};
use crate::{
    color::Side,
    log::{self, LogLevel},
};

impl AppState {
    /// Run a `cocomo-lib` filesystem operation on the tokio runtime, then
    /// re-compare so the panes reflect the change.
    ///
    /// The completion handler maps the library's [`cocomo_lib::FsError`]
    /// to the status notice and log message, mirroring
    /// [`Self::run_transfer`].
    fn run_fs_op(
        &mut self,
        busy: &'static str,
        done: &'static str,
        op: impl Future<Output = cocomo_lib::Result<()>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.run_fs_task(
            busy,
            done,
            async move { op.await.map_err(anyhow::Error::new) },
            cx,
        );
    }

    /// Run a GUI-local filesystem operation whose error is already the
    /// status notice and log message.
    fn run_gui_fs_op(
        &mut self,
        busy: &'static str,
        done: &'static str,
        op: impl Future<Output = crate::fsops::FsResult> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.run_fs_task(
            busy,
            done,
            async move { op.await.map_err(anyhow::Error::msg) },
            cx,
        );
    }

    /// Spawn `op` on the tokio runtime, then re-compare so the panes
    /// reflect the change. Failures land in the notice and the log.
    fn run_fs_task(
        &mut self,
        busy: &'static str,
        done: &'static str,
        op: impl Future<Output = anyhow::Result<()>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.load.loading {
            return;
        }
        self.load.loading = true;
        self.load.busy_label = Some(busy.into());
        self.load.notice = None;
        cx.notify();

        let join_handle = crate::runtime::spawn_on_tokio(op);
        let weak = cx.entity().downgrade();
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r.map_err(|e| e.to_string()),
                    Err(e) => Err(format!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    let Some(state) = weak.upgrade() else { return };
                    state.update(cx, |state, cx| {
                        state.load.loading = false;
                        state.load.busy_label = None;
                        state.load.notice = Some(match result {
                            Ok(()) => {
                                let message = done.to_string();
                                log::push(LogLevel::Info, message.clone(), cx);
                                message.into()
                            }
                            Err(e) => {
                                log::push(LogLevel::Error, e.clone(), cx);
                                e.into()
                            }
                        });
                        state.load_comparison(cx);
                    });
                });
            }
        })
        .detach();
    }

    /// Set the modification time of the selected entry to now, on every
    /// side that has it.
    ///
    /// Only the local provider can set a modification time, so a remote
    /// side fails the whole command up front: touching the local side
    /// first would leave the pair half-updated with only an error to
    /// show for it.
    pub fn touch_selected(&mut self, cx: &mut Context<Self>) {
        let Some((left, right)) = self.selected_endpoints() else {
            return;
        };
        let has_left = self.selected_entry().is_some_and(|e| e.left.is_some());
        let has_right =
            self.selected_entry().is_some_and(|e| e.right.is_some());
        if (has_left && !left.is_local()) || (has_right && !right.is_local()) {
            self.set_notice(
                "Touch is only supported for local folders".to_string(),
                cx,
            );
            return;
        }
        self.run_fs_op(
            "Touching…",
            "Touched the selected entry",
            async move {
                if has_left {
                    cocomo_lib::touch(&left).await?;
                }
                if has_right {
                    cocomo_lib::touch(&right).await?;
                }
                Ok(())
            },
            cx,
        );
    }

    /// Rename the selected entry to `new_name` on every side that has
    /// it, sequentially so a failure on one side is reported before the
    /// other is attempted.
    pub fn rename_selected(
        &mut self,
        new_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some((left, right)) = self.selected_endpoints() else {
            return;
        };
        let has_left = self.selected_entry().is_some_and(|e| e.left.is_some());
        let has_right =
            self.selected_entry().is_some_and(|e| e.right.is_some());
        self.run_fs_op(
            "Renaming…",
            "Renamed the selected entry",
            async move {
                if has_left {
                    cocomo_lib::rename(&left, OsStr::new(&new_name)).await?;
                }
                if has_right {
                    cocomo_lib::rename(&right, OsStr::new(&new_name)).await?;
                }
                Ok(())
            },
            cx,
        );
    }

    /// Swap the selected entry between the two sides.
    pub fn exchange_selected(&mut self, cx: &mut Context<Self>) {
        let Some((left, right)) = self.selected_endpoints() else {
            return;
        };
        self.run_fs_op(
            "Exchanging…",
            "Exchanged the selected entry",
            async move { cocomo_lib::exchange(&left, &right).await },
            cx,
        );
    }

    /// Whether the selected entry can be exchanged: both sides exist,
    /// neither is a name clash, and the entry actually differs.
    pub fn can_exchange(&self) -> bool {
        self.selected_entry().is_some_and(|e| {
            !e.name_conflict
                && e.left.is_some()
                && e.right.is_some()
                && status_category(&e.status) != StatusCategory::Same
        })
    }

    /// Create a new folder inside `side`'s current directory.
    pub fn new_folder(&mut self, side: Side, cx: &mut Context<Self>) {
        let endpoint = match side {
            Side::Left => self.session.left.clone(),
            Side::Right => self.session.right.clone(),
        };
        self.run_fs_op(
            "Creating folder…",
            "Created a new folder",
            async move {
                cocomo_lib::create_folder(&endpoint).await.map(|_| ())
            },
            cx,
        );
    }

    /// Create a new folder with the same name inside both sides' current
    /// directories, backing the context menu's New Folder command.
    ///
    /// The name is decided on the left side and reproduced on the right,
    /// which fails when the right side already carries that name. Both
    /// sides go through the provider, so a remote side is supported.
    pub fn new_folder_both(&mut self, cx: &mut Context<Self>) {
        let left = self.session.left.clone();
        let right = self.session.right.clone();
        self.run_fs_op(
            "Creating folder…",
            "Created a new folder on both sides",
            async move {
                let name = cocomo_lib::create_folder(&left).await?;
                cocomo_lib::create_folder_named(&right, &name).await
            },
            cx,
        );
    }

    /// Copy (or move) the selected entry into `dest_dir`.
    pub fn copy_selected_to_folder(
        &mut self,
        dest_dir: std::path::PathBuf,
        move_entry: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        // Copy from the side that exists, preferring the left.
        let source = if entry.left.is_some() {
            entry_endpoints(entry, &self.session.left, &self.session.right).0
        } else {
            entry_endpoints(entry, &self.session.left, &self.session.right).1
        };
        let busy = if move_entry {
            "Moving to folder…"
        } else {
            "Copying to folder…"
        };
        let done = if move_entry {
            "Moved the selected entry"
        } else {
            "Copied the selected entry"
        };
        let copy_options = self.resolved_copy_options();
        self.run_gui_fs_op(
            busy,
            done,
            async move {
                crate::fsops::copy_to_folder(
                    source,
                    dest_dir,
                    move_entry,
                    copy_options,
                )
                .await
            },
            cx,
        );
    }

    /// Toggle `name` in the session's ignore list.
    pub fn toggle_ignored(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(pos) =
            self.session.settings.ignored.iter().position(|n| n == name)
        {
            self.session.settings.ignored.remove(pos);
        } else {
            self.session.settings.ignored.push(name.to_string());
        }
        cx.notify();
    }

    /// Add the selected entry's name to the session's name filter as an
    /// exclude pattern, so the Exclude command hides it from the panes.
    pub fn exclude_selected(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.selected_entry().map(|e| e.name.clone()) else {
            return;
        };
        self.push_filter_pattern(&format!("!{name}"), cx);
    }

    /// Whether the entry name is marked ignored in the session settings.
    pub fn is_ignored(&self, name: &str) -> bool {
        self.session.is_ignored(name)
    }
}
