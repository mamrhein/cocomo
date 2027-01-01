// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Transfer planning, sync planning, and transfer execution.

use cocomo_lib::{
    DirComparison, DirEntry, DirEntryStatus, FsPair, TransferAction,
    TransferItem, execute_transfers,
};
use gpui::Context;
use serde::{Deserialize, Serialize};

use super::{AppState, view::entry_is_dir};
use crate::log::{self, LogLevel};

/// A whole-comparison synchronization run offered by the Synchronize
/// submenu of the row context menu.
///
/// Also the payload of a persisted folder-sync preset (see
/// [`crate::sync_presets`]), hence the serde derives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncKind {
    /// Bring the right side up to date (copy newer and left-only
    /// entries to the right); nothing is deleted.
    UpdateRight,
    /// Bring the left side up to date; nothing is deleted.
    UpdateLeft,
    /// Propagate each side's newer and orphan entries to the other.
    UpdateBoth,
    /// Make the right side an exact copy of the left, deleting
    /// right-side extras.
    MirrorRight,
    /// Make the left side an exact copy of the right, deleting
    /// left-side extras.
    MirrorLeft,
}

impl SyncKind {
    /// All kinds, in menu order.
    pub const ALL: [Self; 5] = [
        Self::UpdateRight,
        Self::UpdateLeft,
        Self::UpdateBoth,
        Self::MirrorRight,
        Self::MirrorLeft,
    ];

    /// Label for the confirmation dialog and the completion notice.
    pub fn label(self) -> &'static str {
        match self {
            Self::UpdateRight => "Update right",
            Self::UpdateLeft => "Update left",
            Self::UpdateBoth => "Update both",
            Self::MirrorRight => "Mirror to right",
            Self::MirrorLeft => "Mirror to left",
        }
    }

    /// Whether the run deletes content (mirrors remove the target
    /// side's extras) and therefore confirms as destructive.
    pub fn destructive(self) -> bool {
        matches!(self, Self::MirrorRight | Self::MirrorLeft)
    }
}

/// Collect the transfer items a sync run performs over a comparison
/// tree, walking expanded and collapsed subdirectories alike.
///
/// Two-sided pairs whose target side alone is newer are never copied
/// by a one-directional update; they are counted in `skipped_newer`
/// so the completion notice can report them. Update-both runs resolve
/// every newer pair toward its older side and mirrors are exempt by
/// design, so neither ever increments the counter.
pub(super) fn collect_sync_items(
    comparison: &DirComparison,
    kind: SyncKind,
    items: &mut Vec<TransferItem>,
    skipped_newer: &mut usize,
) {
    for entry in &comparison.entries {
        if entry.name_conflict {
            continue;
        }
        let is_dir = entry_is_dir(entry);
        // A two-sided directory is never copied as a whole: its aggregated
        // bitmap carries the subtree's bits, but the subtree walk below
        // syncs the differing children individually.
        let differs =
            !is_dir && entry.status.intersects(DirEntryStatus::DIFFERENT);
        let to_right = matches!(
            kind,
            SyncKind::UpdateRight
                | SyncKind::MirrorRight
                | SyncKind::UpdateBoth
        );
        let to_left = matches!(
            kind,
            SyncKind::UpdateLeft | SyncKind::MirrorLeft | SyncKind::UpdateBoth
        );
        if to_right {
            match (&entry.left, &entry.right) {
                (Some(l), Some(_)) if differs => {
                    // Mirrors are exempt: they make the target an exact
                    // copy and so overwrite newer target files.
                    if left_is_source(&entry.status)
                        || kind == SyncKind::MirrorRight
                    {
                        items.push(TransferItem::new(
                            TransferAction::CopyRight,
                            entry.name.clone(),
                            is_dir,
                            l.path.clone(),
                        ));
                    } else if kind == SyncKind::UpdateRight {
                        // The right (target) side alone is newer; the
                        // update must not overwrite it.
                        *skipped_newer += 1;
                    }
                }
                (Some(l), None) => items.push(TransferItem::new(
                    TransferAction::CopyRight,
                    entry.name.clone(),
                    is_dir,
                    l.path.clone(),
                )),
                _ => {}
            }
        }
        if to_left {
            match (&entry.left, &entry.right) {
                (Some(_), Some(r)) if differs => {
                    if !left_is_source(&entry.status)
                        || kind == SyncKind::MirrorLeft
                    {
                        items.push(TransferItem::new(
                            TransferAction::CopyLeft,
                            entry.name.clone(),
                            is_dir,
                            r.path.clone(),
                        ));
                    } else if kind == SyncKind::UpdateLeft {
                        // The left (target) side alone is newer; the
                        // update must not overwrite it. Equal dates
                        // keep the left as the source, so only a
                        // left-alone-newer pair counts as a skip.
                        if entry.status.contains(DirEntryStatus::LeftNewer)
                            && !entry
                                .status
                                .contains(DirEntryStatus::RightNewer)
                        {
                            *skipped_newer += 1;
                        }
                    }
                }
                (None, Some(r)) => items.push(TransferItem::new(
                    TransferAction::CopyLeft,
                    entry.name.clone(),
                    is_dir,
                    r.path.clone(),
                )),
                _ => {}
            }
        }
        if kind == SyncKind::MirrorRight
            && entry.left.is_none()
            && let Some(r) = &entry.right
        {
            items.push(TransferItem::new(
                TransferAction::DeleteRight,
                entry.name.clone(),
                r.is_dir,
                r.path.clone(),
            ));
        }
        if kind == SyncKind::MirrorLeft
            && entry.right.is_none()
            && let Some(l) = &entry.left
        {
            items.push(TransferItem::new(
                TransferAction::DeleteLeft,
                entry.name.clone(),
                l.is_dir,
                l.path.clone(),
            ));
        }
        if let Some(sub) = &entry.sub_entries {
            collect_sync_items(sub, kind, items, skipped_newer);
        }
    }
}

/// Whether the left side of a differing pair is the newer source when
/// syncing toward the right.
///
/// The newer bits carry the comparison's verdict: only an entry whose
/// right side alone is newer syncs toward the left. Every other
/// difference (including the exact `DIFFERENT` combination of equal
/// dates) keeps the left as the source so an update run still
/// converges.
fn left_is_source(status: &DirEntryStatus) -> bool {
    !status.contains(DirEntryStatus::RightNewer)
        || status.contains(DirEntryStatus::LeftNewer)
}

/// A transfer the UI can run on the selected entry, with the labels and
/// the confirmation requirement derived from the entry's shape.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TransferPlan {
    /// The transfer item to execute.
    pub(crate) item: TransferItem,
    /// Whether the operation overwrites or destroys existing content and
    /// therefore needs an explicit confirmation before running.
    pub(crate) confirm: bool,
    /// Label shown while the operation runs.
    pub(crate) busy: &'static str,
    /// Label prefix shown when the operation completes.
    pub(crate) done: &'static str,
}

/// Build the transfer plan for `action` on `entry`, if the entry's shape
/// allows it.
///
/// The action names the destination side: `CopyLeft`/`MoveLeft` take the
/// right side as source, `CopyRight`/`MoveRight` the left side, and the
/// deletes remove the entry from the named side. A delete is offered
/// whenever its target exists, whatever the entry's status; a copy or
/// move additionally requires something to reconcile. An action requires
/// confirmation whenever it overwrites an existing target or deletes
/// content.
pub(crate) fn transfer_plan_for(
    entry: &DirEntry,
    action: TransferAction,
) -> Option<TransferPlan> {
    // A delete removes content instead of reconciling it, so it is
    // offered for every status (equal, same, differing, and orphans
    // alike) whenever the named side holds the entry; only the copy and
    // move shapes below are restricted.
    let deletes = matches!(
        action,
        TransferAction::DeleteLeft | TransferAction::DeleteRight
    );
    // Copying either half of a file-vs-directory name clash onto the
    // other half is impossible, so those transfers are blocked; deleting
    // one of the halves is fine.
    if entry.name_conflict && !deletes {
        return None;
    }
    let (source, overwrite, busy, done) = match action {
        TransferAction::CopyLeft => (
            entry.right.as_ref()?,
            entry.left.is_some(),
            "Copying to left…",
            "Copied to the left",
        ),
        TransferAction::CopyRight => (
            entry.left.as_ref()?,
            entry.right.is_some(),
            "Copying to right…",
            "Copied to the right",
        ),
        TransferAction::MoveLeft => (
            entry.right.as_ref()?,
            entry.left.is_some(),
            "Moving to left…",
            "Moved to the left",
        ),
        TransferAction::MoveRight => (
            entry.left.as_ref()?,
            entry.right.is_some(),
            "Moving to right…",
            "Moved to the right",
        ),
        TransferAction::DeleteLeft => (
            entry.left.as_ref()?,
            true,
            "Deleting from left…",
            "Deleted from the left",
        ),
        TransferAction::DeleteRight => (
            entry.right.as_ref()?,
            true,
            "Deleting from right…",
            "Deleted from the right",
        ),
    };
    // Copying or moving an entry that is equal on both sides would only
    // rewrite equal content, so those actions are not offered for equal
    // entries.
    if !deletes && entry.status.intersection(!DirEntryStatus::EQUAL).is_empty()
    {
        return None;
    }
    Some(TransferPlan {
        item: TransferItem::new(
            action,
            entry.name.clone(),
            source.is_dir,
            source.path.clone(),
        ),
        confirm: overwrite,
        busy,
        done,
    })
}

impl AppState {
    /// Build the transfer plan for `action` on the selected entry.
    ///
    /// `None` means the entry's shape does not allow the action, which
    /// drives the enabled state of the menu and context-menu commands.
    pub fn transfer_plan(
        &self,
        action: TransferAction,
    ) -> Option<super::TransferPlan> {
        let entry = self.selected_entry()?;
        super::transfer_plan_for(entry, action)
    }

    /// Whether the selected entry can be reconciled with `action`, for
    /// the enabled state of the File menu commands.
    pub fn can_transfer(&self, action: TransferAction) -> bool {
        self.transfer_plan(action).is_some()
    }

    /// Surface why a reconcile command was not possible for the selected
    /// entry, so a shortcut on a blocked entry is not a silent no-op.
    ///
    /// A file-vs-directory name clash is the one blocked shape worth
    /// explaining; other blocked shapes are simply not offered.
    pub fn explain_blocked_transfer(&mut self, cx: &mut Context<Self>) {
        let conflict = self
            .selected_entry()
            .filter(|e| e.name_conflict)
            .map(|e| e.name.clone());
        if let Some(name) = conflict {
            self.load.notice = Some(
                format!(
                    "Skipped \"{name}\": a file and a directory share this \
                     name"
                )
                .into(),
            );
            cx.notify();
        }
    }

    /// Label naming both session endpoints, e.g.
    /// `[left: /a | right: ftp://h/b]`. Failure messages carry it so the
    /// user sees which sides — and therefore which nodes of which
    /// providers — a failure happened between.
    fn endpoints_label(&self) -> String {
        format!(
            "[left: {} | right: {}]",
            self.session.left.url(),
            self.session.right.url()
        )
    }

    /// Execute a previously planned transfer on the selected entry, then
    /// re-compare so the table reflects the transfer.
    pub fn run_transfer(
        &mut self,
        plan: super::TransferPlan,
        cx: &mut Context<Self>,
    ) {
        let TransferPlan {
            item, busy, done, ..
        } = plan;
        self.run_transfer_items(vec![item], busy, done, cx);
    }

    /// The delete items that remove the selected entry from both sides,
    /// or `None` when either side lacks the entry. On a shared root one
    /// item suffices: both sides address the same file.
    pub fn delete_both_items(&self) -> Option<Vec<TransferItem>> {
        let entry = self.selected_entry()?;
        let left = transfer_plan_for(entry, TransferAction::DeleteLeft)?;
        let right = transfer_plan_for(entry, TransferAction::DeleteRight)?;
        // When both endpoints address the same directory the entry is a
        // single file, so a second delete would fail on what the first
        // one just removed.
        if self.session.left.same_provider(&self.session.right)
            && self.session.left.path() == self.session.right.path()
        {
            return Some(vec![left.item]);
        }
        Some(vec![left.item, right.item])
    }

    /// Delete the selected entry from both sides in one batched
    /// transfer.
    pub fn run_delete_both(&mut self, cx: &mut Context<Self>) {
        let Some(items) = self.delete_both_items() else {
            return;
        };
        self.run_transfer_items(
            items,
            "Deleting from both sides…",
            "Deleted from both sides",
            cx,
        );
    }

    /// Execute a batch of transfers on the current pair, then re-compare
    /// so the table reflects them.
    ///
    /// A batch shares one busy/notice cycle: delete-both submits both
    /// side items together so a provider failure on either side surfaces
    /// through the same message. Runs on the tokio runtime through the
    /// node-based provider API, which needs the tokio reactor, like the
    /// comparison itself.
    fn run_transfer_items(
        &mut self,
        items: Vec<TransferItem>,
        busy: &'static str,
        done: &'static str,
        cx: &mut Context<Self>,
    ) {
        if self.load.loading {
            return;
        }
        let name = items.first().map(|i| i.name.clone()).unwrap_or_default();
        self.load.loading = true;
        self.load.busy_label = Some(busy.into());
        self.load.notice = None;
        cx.notify();

        // Both endpoints are moved into the task so the provider borrows
        // the `FsPair` addresses outlive the await.
        let left = self.session.left.clone();
        let right = self.session.right.clone();
        // Endpoint label for failure messages: names the sides (and their
        // providers) a transfer error happened between.
        let endpoints = self.endpoints_label();
        let copy_options = self.resolved_copy_options();
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let pair = if left.same_provider(&right) {
                FsPair::Shared(left.fs())
            } else {
                FsPair::Separate(left.fs(), right.fs())
            };
            let result = execute_transfers(
                &items,
                left.path(),
                right.path(),
                pair,
                &copy_options,
            )
            .await;
            if result.is_ok() {
                Ok(())
            } else {
                let details: Vec<String> =
                    result.errors.iter().map(|e| e.to_string()).collect();
                Err(anyhow::anyhow!(details.join("; ")))
            }
        });

        let weak = cx.entity().downgrade();
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    if let Some(state) = weak.upgrade() {
                        state.update(cx, |state, cx| {
                            state.load.loading = false;
                            state.load.busy_label = None;
                            state.load.notice = Some(match result {
                                Ok(()) => {
                                    let message = format!("{done} \"{name}\"");
                                    log::push(
                                        LogLevel::Info,
                                        message.clone(),
                                        cx,
                                    );
                                    message.into()
                                }
                                Err(e) => {
                                    let message = format!(
                                        "Transfer failed {endpoints}: {e}"
                                    );
                                    log::push(
                                        LogLevel::Error,
                                        message.clone(),
                                        cx,
                                    );
                                    message.into()
                                }
                            });
                            // Re-compare so the reconciled entry shows as
                            // identical instead of stale.
                            state.load_comparison(cx);
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// The transfer items a sync run would execute over the whole
    /// comparison tree, together with the count of entries skipped
    /// because the target side alone is newer; `None` when there is
    /// nothing to do.
    pub fn sync_plan(
        &self,
        kind: SyncKind,
    ) -> Option<(Vec<TransferItem>, usize)> {
        let comparison = self.session.comparison.as_ref()?;
        let mut items = Vec::new();
        let mut skipped_newer = 0usize;
        collect_sync_items(comparison, kind, &mut items, &mut skipped_newer);
        (!items.is_empty()).then_some((items, skipped_newer))
    }

    /// Execute a whole-comparison sync run and re-compare afterwards.
    pub fn run_sync(&mut self, kind: SyncKind, cx: &mut Context<Self>) {
        if self.load.loading {
            return;
        }
        let Some((items, skipped_newer)) = self.sync_plan(kind) else {
            self.load.notice = Some("Nothing to synchronize".into());
            cx.notify();
            return;
        };
        let count = items.len();
        self.load.loading = true;
        self.load.busy_label = Some(format!("{}…", kind.label()).into());
        self.load.notice = None;
        cx.notify();

        let left = self.session.left.clone();
        let right = self.session.right.clone();
        // Endpoint label for failure messages (see `run_transfer_items`).
        let endpoints = self.endpoints_label();
        let copy_options = self.resolved_copy_options();
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let pair = if left.same_provider(&right) {
                FsPair::Shared(left.fs())
            } else {
                FsPair::Separate(left.fs(), right.fs())
            };
            let result = execute_transfers(
                &items,
                left.path(),
                right.path(),
                pair,
                &copy_options,
            )
            .await;
            if result.is_ok() {
                Ok(result.succeeded)
            } else {
                let details: Vec<String> =
                    result.errors.iter().map(|e| e.to_string()).collect();
                Err(anyhow::anyhow!(details.join("; ")))
            }
        });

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
                            Ok(succeeded) => {
                                let mut message = format!(
                                    "{}: {succeeded}/{count} operations",
                                    kind.label()
                                );
                                if skipped_newer > 0 {
                                    message.push_str(&format!(
                                        " ({skipped_newer} skipped: newer on \
                                         target)"
                                    ));
                                }
                                log::push(LogLevel::Info, message.clone(), cx);
                                message.into()
                            }
                            Err(e) => {
                                let message = format!(
                                    "{} failed {endpoints}: {e}",
                                    kind.label()
                                );
                                log::push(
                                    LogLevel::Error,
                                    message.clone(),
                                    cx,
                                );
                                message.into()
                            }
                        });
                        state.load_comparison(cx);
                    });
                });
            }
        })
        .detach();
    }
}
