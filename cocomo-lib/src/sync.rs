// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Synchronization engine that applies sync strategies over directory
//! comparison results.
//!
//! A [`SyncOperation`] defines the strategy (mirror, update newer, etc.).
//! The engine compares two directory trees, plans the necessary transfers,
//! and executes them using the node-based API. Both the comparison and
//! the executor address the two sides through an [`FsPair`]: one
//! provider instance shared by both sides, or two distinct instances.
//!
//! # Dry-run mode
//!
//! When `dry_run` is `true`, the engine plans all transfers but does not
//! execute them. The returned [`SyncResult`] contains the planned actions
//! for review.

use std::{fmt, path::Path};

use crate::{
    CompareConfig, CopyOptions, DirComparison, DirEntryStatus,
    compare::{compare_directories_node, compare_directories_pair_node},
    transfer::{
        FsPair, TransferAction, TransferItem, TransferResult,
        execute_transfers,
    },
};
// Used in tests via `use super::*`.
#[allow(unused_imports)]
use crate::{DirEntry, EntryInfo};

// ---------------------------------------------------------------------------
// Sync operations
// ---------------------------------------------------------------------------

/// The synchronization strategy to apply.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SyncOperation {
    /// Make right match left exactly. Copies left-only and different files to
    /// right, deletes right-only files.
    #[default]
    MirrorLeft,
    /// Make left match right exactly. Copies right-only and different files to
    /// left, deletes left-only files.
    MirrorRight,
    /// Copy newer files over older ones.
    UpdateNewer,
    /// Copy newer and orphan files in both directions.
    UpdateBoth,
    /// Copy right-only and different files to left, does not delete
    /// anything.
    ///
    /// A pair whose left (target) side alone is newer is never
    /// overwritten; it is counted in [`SyncResult::skipped_newer`].
    CopyLeft,
    /// Copy left-only and different files to right, does not delete
    /// anything.
    ///
    /// A pair whose right (target) side alone is newer is never
    /// overwritten; it is counted in [`SyncResult::skipped_newer`].
    CopyRight,
    /// Copy only newer files.
    CopyNewer,
    /// Delete files that exist on one side only.
    DeleteOrphans,
}

impl SyncOperation {
    /// Every sync operation, in a stable order.
    ///
    /// Frontends that list or cycle through the operations iterate over
    /// this list instead of hardcoding the variant set, so a newly added
    /// variant becomes reachable without touching the frontend.
    pub const ALL: [SyncOperation; 8] = [
        SyncOperation::MirrorLeft,
        SyncOperation::MirrorRight,
        SyncOperation::UpdateNewer,
        SyncOperation::UpdateBoth,
        SyncOperation::CopyLeft,
        SyncOperation::CopyRight,
        SyncOperation::CopyNewer,
        SyncOperation::DeleteOrphans,
    ];

    /// Return a human-readable label for this operation.
    pub fn label(&self) -> &'static str {
        match self {
            SyncOperation::MirrorLeft => "mirror left → right",
            SyncOperation::MirrorRight => "mirror right → left",
            SyncOperation::UpdateNewer => "update newer",
            SyncOperation::UpdateBoth => "update both",
            SyncOperation::CopyLeft => "copy right → left",
            SyncOperation::CopyRight => "copy left → right",
            SyncOperation::CopyNewer => "copy newer",
            SyncOperation::DeleteOrphans => "delete orphans",
        }
    }
}

// ---------------------------------------------------------------------------
// Sync rules
// ---------------------------------------------------------------------------

/// Configuration for a synchronization operation.
#[derive(Clone, Debug, Default)]
pub struct SyncRules {
    /// The sync strategy to apply.
    pub operation: SyncOperation,
    /// Whether to execute the sync or just plan it.
    pub dry_run: bool,
    /// Compare file contents. If `false`, uses size/mtime only.
    pub compare_content: bool,
    /// Resolve links to their final target before comparing them,
    /// mirroring [`CompareConfig::follow_links`]. Planning must use the
    /// same link policy the executed transfers would reflect.
    pub follow_links: bool,
    /// POSIX `cp`-like preservation behavior for executed copies.
    ///
    /// Only consulted when transfers are executed; planning ignores it.
    /// See [`CopyOptions`].
    pub copy_options: CopyOptions,
}

// ---------------------------------------------------------------------------
// Sync result
// ---------------------------------------------------------------------------

/// Result of a synchronization operation.
#[derive(Clone, Debug, Default)]
pub struct SyncResult {
    /// The transfer result, if transfers were executed.
    pub transfer: Option<TransferResult>,
    /// Planned transfer items (present in dry-run mode or alongside
    /// execution).
    pub planned: Vec<TransferItem>,
    /// Name clashes (file vs. directory) that were excluded from the
    /// plan. They never appear in [`Self::planned`]; the caller must
    /// surface them so the user learns why those entries were skipped.
    pub conflicts: Vec<NameConflict>,
    /// Two-sided differing entries that were skipped because the
    /// target side alone is newer than the source.
    ///
    /// Only the directional copy operations ([`SyncOperation::CopyLeft`]
    /// / [`SyncOperation::CopyRight`]) count skips; every other
    /// operation leaves this at zero. Frontends use it to report that
    /// newer target files were not overwritten.
    pub skipped_newer: usize,
    /// Errors encountered during comparison or planning.
    pub errors: Vec<crate::FsError>,
    /// Non-fatal scan warnings from the compared providers, kept separate
    /// from [`Self::errors`] so warnings do not change failure or exit codes.
    pub warnings: Vec<crate::scan::ScanWarning>,
}

/// A name that denotes a file on one side of the comparison and a
/// directory on the other.
///
/// The two halves cannot be paired, so the comparison reports each as an
/// orphan and every sync operation excludes them from planning; the planner
/// records a conflict instead of a [`TransferItem`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NameConflict {
    /// Entry name shared by the file and the directory.
    pub name: String,
    /// Path of the colliding entry, relative to the left comparison root.
    pub path: String,
    /// Whether the left half of the clash is the directory.
    pub left_is_dir: bool,
}

impl fmt::Display for NameConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (left_kind, right_kind) = if self.left_is_dir {
            ("directory", "file")
        } else {
            ("file", "directory")
        };
        write!(
            f,
            "name conflict: `{}` is a {left_kind} on the left and a \
             {right_kind} on the right",
            self.path
        )
    }
}

impl SyncResult {
    /// Return the total number of planned operations.
    pub fn planned_count(&self) -> usize {
        self.planned.len()
    }

    /// Return `true` if this is a dry-run result (no transfers executed).
    pub fn is_dry_run(&self) -> bool {
        self.transfer.is_none()
    }
}

// ---------------------------------------------------------------------------
// Sync pipeline
// ---------------------------------------------------------------------------

/// Plan all transfers for a pair of filesystem providers without executing
/// them.
///
/// Compares the two directory trees and returns a [`SyncResult`] with the
/// planned actions. No I/O is performed beyond the comparison scan. With a
/// [`FsPair::Separate`] pair each side is scanned on its own provider;
/// [`plan_sync`] is the thin single-provider wrapper around this function.
pub async fn plan_sync_pair<L, R>(
    pair: FsPair<'_, L, R>,
    left_path: &Path,
    right_path: &Path,
    rules: &SyncRules,
) -> crate::Result<SyncResult>
where
    L: crate::NodeFileSystem<Nid = u64>,
    R: crate::NodeFileSystem<Nid = u64>,
{
    let cache = crate::hash::ContentCache::default_config();
    let compare_config = CompareConfig {
        compare_content: rules.compare_content,
        compare_meta_data: true,
        // Planning must reflect copy semantics: both link options come
        // from the rules, so the plan matches what a transfer driven by
        // the same rules would do.
        follow_links: rules.follow_links,
        preserve_links: rules.copy_options.preserve_links,
    };

    let comparison = match pair {
        // One provider instance addresses both sides.
        FsPair::Shared(fs) => {
            compare_directories_node(
                fs,
                left_path,
                right_path,
                &compare_config,
                Some(&cache),
                None,
            )
            .await?
        }
        // Two distinct provider instances, one per side.
        FsPair::Separate(left_fs, right_fs) => {
            compare_directories_pair_node(
                left_fs,
                right_fs,
                left_path,
                right_path,
                &compare_config,
                Some(&cache),
                None,
            )
            .await?
        }
    };

    let (planned, conflicts, skipped_newer) =
        plan_sync_items(&comparison, rules.operation);

    Ok(SyncResult {
        transfer: None,
        planned,
        conflicts,
        skipped_newer,
        // Surface non-fatal scan errors instead of dropping them.
        errors: comparison.errors,
        warnings: comparison.warnings,
    })
}

/// Plan all transfers for a given sync operation without executing them.
///
/// Thin wrapper around [`plan_sync_pair`] that addresses both sides with
/// the same provider instance.
pub async fn plan_sync<N>(
    fs: &N,
    left_path: &Path,
    right_path: &Path,
    rules: &SyncRules,
) -> crate::Result<SyncResult>
where
    N: crate::NodeFileSystem<Nid = u64>,
{
    plan_sync_pair(FsPair::shared(fs), left_path, right_path, rules).await
}

/// Plan all transfers for a pair of filesystem providers and execute them.
///
/// This is the main entry point for synchronization. It compares the two
/// directory trees, plans the necessary transfers, and executes them if
/// `dry_run` is `false`. Cross-boundary copies and moves in a
/// [`FsPair::Separate`] pair stream the source content into a freshly
/// created destination entry (directories are mirrored recursively, moves
/// run as copy + delete).
pub async fn sync_directories_pair<L, R>(
    pair: FsPair<'_, L, R>,
    left_path: &Path,
    right_path: &Path,
    rules: &SyncRules,
) -> crate::Result<SyncResult>
where
    L: crate::fs::WritableFileSystem<Nid = u64>,
    R: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Plan the sync.
    let mut result =
        plan_sync_pair(pair, left_path, right_path, rules).await?;

    // Refuse to execute when the planning comparison carried errors: a
    // missing entry could turn a mirror into a mass deletion. Dry runs keep
    // the errors in the result so the caller can surface them.
    if !rules.dry_run && !result.errors.is_empty() {
        return Err(crate::FsError::Incomplete {
            errors: std::mem::take(&mut result.errors),
        });
    }

    // Nothing to execute: leave `transfer` as `None`, which is what marks
    // the result as dry-run (no transfers executed).
    if rules.dry_run || result.planned.is_empty() {
        return Ok(result);
    }

    // Execute the planned transfers.
    let transfer_result = execute_transfers(
        &result.planned,
        left_path,
        right_path,
        pair,
        &rules.copy_options,
    )
    .await;

    result.transfer = Some(transfer_result);
    Ok(result)
}

/// Plan all transfers and execute them with a single filesystem shared by
/// both sides.
///
/// Thin wrapper around [`sync_directories_pair`] that addresses both sides
/// with the same provider instance.
pub async fn sync_directories<N>(
    fs: &N,
    left_path: &Path,
    right_path: &Path,
    rules: &SyncRules,
) -> crate::Result<SyncResult>
where
    N: crate::fs::WritableFileSystem<Nid = u64>,
{
    sync_directories_pair(FsPair::shared(fs), left_path, right_path, rules)
        .await
}

// ---------------------------------------------------------------------------
// Sync planning logic
// ---------------------------------------------------------------------------

/// Generate transfer items, name conflicts and the newer-target skip
/// count for a given sync operation.
///
/// Entries whose name denotes a file on one side and a directory on the
/// other never produce transfer items; they are collected as
/// [`NameConflict`]s instead, reported once per colliding name. The skip
/// count is only ever non-zero for the directional copy operations
/// (`CopyLeft` / `CopyRight`), whose planner leaves entries whose target
/// side alone is newer untouched.
fn plan_sync_items(
    comparison: &DirComparison,
    operation: SyncOperation,
) -> (Vec<TransferItem>, Vec<NameConflict>, usize) {
    let mut items = Vec::new();
    let mut conflicts = Vec::new();
    let mut skipped_newer = 0usize;
    match operation {
        SyncOperation::MirrorLeft => {
            collect_mirror_items(
                comparison,
                &mut items,
                &mut conflicts,
                MirrorDir::Right,
            );
        }
        SyncOperation::MirrorRight => {
            collect_mirror_items(
                comparison,
                &mut items,
                &mut conflicts,
                MirrorDir::Left,
            );
        }
        SyncOperation::UpdateNewer | SyncOperation::CopyNewer => {
            collect_update_newer_items(
                comparison,
                &mut items,
                &mut conflicts,
                false,
            );
        }
        SyncOperation::UpdateBoth => {
            // Propagate newer *and* orphan entries to the other side.
            collect_update_newer_items(
                comparison,
                &mut items,
                &mut conflicts,
                true,
            );
        }
        SyncOperation::CopyLeft => {
            // Copy right-only and different to left, never overwriting
            // a newer left file.
            collect_copy_items(
                comparison,
                &mut items,
                &mut conflicts,
                &mut skipped_newer,
                CopyDir::ToLeft,
            );
        }
        SyncOperation::CopyRight => {
            // Copy left-only and different to right, never overwriting
            // a newer right file.
            collect_copy_items(
                comparison,
                &mut items,
                &mut conflicts,
                &mut skipped_newer,
                CopyDir::ToRight,
            );
        }
        SyncOperation::DeleteOrphans => {
            collect_orphan_delete_items(
                comparison,
                &mut items,
                &mut conflicts,
            );
        }
    }
    (items, conflicts, skipped_newer)
}

/// Which direction to mirror.
#[derive(Clone, Copy, PartialEq)]
enum MirrorDir {
    /// Make right match left.
    Right,
    /// Make left match right.
    Left,
}

/// Return `true` when the entry is an orphan directory.
///
/// An orphan directory is planned as a single recursive operation on the
/// directory itself; its compared sub-entries carry the full subtree and
/// must not be expanded into duplicate per-child operations. Only a row
/// with a missing side is an orphan: a shared directory aggregates orphan
/// bits of its subtree but is still planned per child.
fn is_orphan_dir(entry: &DirEntry) -> bool {
    entry.status.intersects(DirEntryStatus::ORPHAN)
        && (entry.left.is_none() || entry.right.is_none())
        && (entry.left.as_ref().is_some_and(|l| l.is_dir)
            || entry.right.as_ref().is_some_and(|r| r.is_dir))
}

/// Return `true` when the entry is a name clash that must be skipped.
///
/// Both halves of a file-vs-directory clash carry the flag; only the half
/// with a left side records the conflict, so each colliding name is
/// reported exactly once regardless of the operation.
fn skip_name_conflict(
    entry: &DirEntry,
    conflicts: &mut Vec<NameConflict>,
) -> bool {
    if !entry.name_conflict {
        return false;
    }
    if let Some(left) = &entry.left {
        conflicts.push(NameConflict {
            name: entry.name.clone(),
            path: left.path.clone(),
            left_is_dir: left.is_dir,
        });
    }
    true
}

/// Collect transfer items for a mirror operation.
fn collect_mirror_items(
    comparison: &DirComparison,
    items: &mut Vec<TransferItem>,
    conflicts: &mut Vec<NameConflict>,
    direction: MirrorDir,
) {
    for entry in &comparison.entries {
        if skip_name_conflict(entry, conflicts) {
            continue;
        }
        // Orphan branches require a missing side: a shared directory
        // aggregates the orphan bits of its subtree but is handled per
        // child via the recursion below.
        if entry.right.is_none()
            && entry.status.intersects(DirEntryStatus::LeftOrphan)
        {
            if direction == MirrorDir::Right {
                // Copy left → right.
                items.push(TransferItem::new(
                    TransferAction::CopyRight,
                    entry.name.clone(),
                    entry.left.as_ref().is_some_and(|l| l.is_dir),
                    entry
                        .left
                        .as_ref()
                        .map(|l| l.path.clone())
                        .unwrap_or_default(),
                ));
            } else {
                // Delete from left.
                items.push(TransferItem::new(
                    TransferAction::DeleteLeft,
                    entry.name.clone(),
                    entry.left.as_ref().is_some_and(|l| l.is_dir),
                    entry
                        .left
                        .as_ref()
                        .map(|l| l.path.clone())
                        .unwrap_or_default(),
                ));
            }
        } else if entry.left.is_none()
            && entry.status.intersects(DirEntryStatus::RightOrphan)
        {
            if direction == MirrorDir::Left {
                // Copy right → left.
                items.push(TransferItem::new(
                    TransferAction::CopyLeft,
                    entry.name.clone(),
                    entry.right.as_ref().is_some_and(|r| r.is_dir),
                    entry
                        .right
                        .as_ref()
                        .map(|r| r.path.clone())
                        .unwrap_or_default(),
                ));
            } else {
                // Delete from right.
                items.push(TransferItem::new(
                    TransferAction::DeleteRight,
                    entry.name.clone(),
                    entry.right.as_ref().is_some_and(|r| r.is_dir),
                    entry
                        .right
                        .as_ref()
                        .map(|r| r.path.clone())
                        .unwrap_or_default(),
                ));
            }
        } else if entry.status.intersects(DirEntryStatus::DIFFERENT) {
            if direction == MirrorDir::Right {
                // Copy left → right (overwrite).
                items.push(TransferItem::new(
                    TransferAction::CopyRight,
                    entry.name.clone(),
                    entry.left.as_ref().is_some_and(|l| l.is_dir),
                    entry
                        .left
                        .as_ref()
                        .map(|l| l.path.clone())
                        .unwrap_or_default(),
                ));
            } else {
                // Copy right → left (overwrite).
                items.push(TransferItem::new(
                    TransferAction::CopyLeft,
                    entry.name.clone(),
                    entry.right.as_ref().is_some_and(|r| r.is_dir),
                    entry
                        .right
                        .as_ref()
                        .map(|r| r.path.clone())
                        .unwrap_or_default(),
                ));
            }
        }

        // Recurse into sub-directories. An orphan directory is already
        // planned as one recursive operation, so its subtree must not add
        // duplicate child items.
        if !is_orphan_dir(entry)
            && let Some(ref sub) = entry.sub_entries
        {
            collect_mirror_items(sub, items, conflicts, direction);
        }
    }
}

/// Which direction to copy.
#[derive(Clone, Copy, PartialEq)]
enum CopyDir {
    ToLeft,
    ToRight,
}

/// Collect copy items (no deletion).
///
/// A two-sided differing pair is copied only when the source side is
/// not provably older than the target: a pair whose *target* side
/// alone carries the newer bit is left untouched and counted in
/// `skipped_newer`. Every other difference (including the exact
/// `DIFFERENT` combination of differing content with equal dates)
/// keeps the source-wins behavior so an update run still converges.
///
/// A two-sided directory is never copied as a whole: its aggregated
/// bitmap carries the subtree's bits, but the recursion below syncs the
/// differing children individually (each under the newer guard).
fn collect_copy_items(
    comparison: &DirComparison,
    items: &mut Vec<TransferItem>,
    conflicts: &mut Vec<NameConflict>,
    skipped_newer: &mut usize,
    direction: CopyDir,
) {
    for entry in &comparison.entries {
        if skip_name_conflict(entry, conflicts) {
            continue;
        }
        // Orphan branches require a missing side; shared directories
        // aggregating orphan bits are handled per child via recursion.
        if entry.right.is_none()
            && entry.status.intersects(DirEntryStatus::LeftOrphan)
        {
            if direction == CopyDir::ToRight {
                items.push(TransferItem::new(
                    TransferAction::CopyRight,
                    entry.name.clone(),
                    entry.left.as_ref().is_some_and(|l| l.is_dir),
                    entry
                        .left
                        .as_ref()
                        .map(|l| l.path.clone())
                        .unwrap_or_default(),
                ));
            }
        } else if entry.left.is_none()
            && entry.status.intersects(DirEntryStatus::RightOrphan)
        {
            if direction == CopyDir::ToLeft {
                items.push(TransferItem::new(
                    TransferAction::CopyLeft,
                    entry.name.clone(),
                    entry.right.as_ref().is_some_and(|r| r.is_dir),
                    entry
                        .right
                        .as_ref()
                        .map(|r| r.path.clone())
                        .unwrap_or_default(),
                ));
            }
        } else if entry.status.intersects(DirEntryStatus::DIFFERENT) {
            let src = match direction {
                CopyDir::ToRight => entry.left.as_ref(),
                CopyDir::ToLeft => entry.right.as_ref(),
            };
            let is_dir = src.is_some_and(|info| info.is_dir);
            // A shared directory is planned per child via the recursion
            // below; copying it as a whole would overwrite its newer
            // descendants wholesale.
            if !is_dir {
                // Skip the pair when the target side alone carries the
                // newer bit; the source must not overwrite it.
                let (target_newer_bit, source_newer_bit) = match direction {
                    CopyDir::ToRight => {
                        (DirEntryStatus::RightNewer, DirEntryStatus::LeftNewer)
                    }
                    CopyDir::ToLeft => {
                        (DirEntryStatus::LeftNewer, DirEntryStatus::RightNewer)
                    }
                };
                if entry.status.contains(target_newer_bit)
                    && !entry.status.contains(source_newer_bit)
                {
                    *skipped_newer += 1;
                } else if let Some(src) = src {
                    let action = match direction {
                        CopyDir::ToRight => TransferAction::CopyRight,
                        CopyDir::ToLeft => TransferAction::CopyLeft,
                    };
                    items.push(TransferItem::new(
                        action,
                        entry.name.clone(),
                        src.is_dir,
                        src.path.clone(),
                    ));
                }
            }
        }

        if !is_orphan_dir(entry)
            && let Some(ref sub) = entry.sub_entries
        {
            collect_copy_items(
                sub,
                items,
                conflicts,
                skipped_newer,
                direction,
            );
        }
    }
}

/// Collect update-newer items.
///
/// The direction comes from the status bits: a pair whose bitmap carries
/// exactly `LeftNewer` (respectively `RightNewer`) is updated in the
/// corresponding direction. The combined `DIFFERENT` bitmap (differing
/// content with equal dates) has no direction and is skipped, and
/// directory rows are left to their descendants.
///
/// With `include_orphans` set, entries that exist on one side only
/// (`LeftOrphan` / `RightOrphan`) are additionally copied to the other
/// side; an orphan directory is then planned as a single recursive
/// operation instead of expanding its subtree.
fn collect_update_newer_items(
    comparison: &DirComparison,
    items: &mut Vec<TransferItem>,
    conflicts: &mut Vec<NameConflict>,
    include_orphans: bool,
) {
    for entry in &comparison.entries {
        if skip_name_conflict(entry, conflicts) {
            continue;
        }
        // Orphan branches require a missing side; shared directories
        // aggregating orphan bits are handled per child via recursion.
        if include_orphans
            && entry.right.is_none()
            && entry.status.intersects(DirEntryStatus::LeftOrphan)
        {
            items.push(TransferItem::new(
                TransferAction::CopyRight,
                entry.name.clone(),
                entry.left.as_ref().is_some_and(|l| l.is_dir),
                entry
                    .left
                    .as_ref()
                    .map(|l| l.path.clone())
                    .unwrap_or_default(),
            ));
        } else if include_orphans
            && entry.left.is_none()
            && entry.status.intersects(DirEntryStatus::RightOrphan)
        {
            items.push(TransferItem::new(
                TransferAction::CopyLeft,
                entry.name.clone(),
                entry.right.as_ref().is_some_and(|r| r.is_dir),
                entry
                    .right
                    .as_ref()
                    .map(|r| r.path.clone())
                    .unwrap_or_default(),
            ));
        } else {
            let is_dir = entry.left.as_ref().is_some_and(|l| l.is_dir)
                || entry.right.as_ref().is_some_and(|r| r.is_dir);
            if !is_dir {
                let newer =
                    entry.status.intersection(DirEntryStatus::DIFFERENT);
                if newer == DirEntryStatus::LeftNewer {
                    // Left is newer: copy left → right.
                    if let Some(left) = &entry.left {
                        items.push(TransferItem::new(
                            TransferAction::CopyRight,
                            entry.name.clone(),
                            left.is_dir,
                            left.path.clone(),
                        ));
                    }
                } else if newer == DirEntryStatus::RightNewer {
                    // Right is newer: copy right → left.
                    if let Some(right) = &entry.right {
                        items.push(TransferItem::new(
                            TransferAction::CopyLeft,
                            entry.name.clone(),
                            right.is_dir,
                            right.path.clone(),
                        ));
                    }
                }
                // The combined `DIFFERENT` bitmap (equal dates) stays
                // skipped.
            }
        }

        // An orphan directory is copied as one recursive operation; do
        // not expand its subtree into duplicate child copies.
        if !is_orphan_dir(entry)
            && let Some(ref sub) = entry.sub_entries
        {
            collect_update_newer_items(sub, items, conflicts, include_orphans);
        }
    }
}

/// Collect orphan deletion items.
fn collect_orphan_delete_items(
    comparison: &DirComparison,
    items: &mut Vec<TransferItem>,
    conflicts: &mut Vec<NameConflict>,
) {
    for entry in &comparison.entries {
        if skip_name_conflict(entry, conflicts) {
            continue;
        }
        // Only rows with a missing side are orphans; shared directories
        // aggregating orphan bits of their subtree are deleted per child.
        if entry.right.is_none()
            && entry.status.intersects(DirEntryStatus::LeftOrphan)
        {
            items.push(TransferItem::new(
                TransferAction::DeleteLeft,
                entry.name.clone(),
                entry.left.as_ref().is_some_and(|l| l.is_dir),
                entry
                    .left
                    .as_ref()
                    .map(|l| l.path.clone())
                    .unwrap_or_default(),
            ));
        } else if entry.left.is_none()
            && entry.status.intersects(DirEntryStatus::RightOrphan)
        {
            items.push(TransferItem::new(
                TransferAction::DeleteRight,
                entry.name.clone(),
                entry.right.as_ref().is_some_and(|r| r.is_dir),
                entry
                    .right
                    .as_ref()
                    .map(|r| r.path.clone())
                    .unwrap_or_default(),
            ));
        }

        // An orphan directory is deleted as one recursive operation; do not
        // expand its subtree into duplicate child deletions.
        if !is_orphan_dir(entry)
            && let Some(ref sub) = entry.sub_entries
        {
            collect_orphan_delete_items(sub, items, conflicts);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{
        env,
        path::{Path, PathBuf},
        process,
        sync::Arc,
    };

    use tempfile::TempDir;

    use super::*;
    use crate::{
        FsError, FsOperation, LocalFs, MockFs, Provider, ZipFs,
        fs::NodeFileSystem,
    };

    /// Read a file's content from a `MockFs` tree.
    async fn mock_content(fs: &MockFs, path: &str) -> Vec<u8> {
        fs.read_path(Path::new(path), None).await.unwrap().to_vec()
    }

    fn make_sync_dirs() -> (PathBuf, PathBuf) {
        let base =
            env::temp_dir().join(format!("cocomo_sync_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();

        // Left-only.
        fs_err::write(left.join("left_only.txt"), "left").unwrap();
        // Right-only.
        fs_err::write(right.join("right_only.txt"), "right").unwrap();
        // Same.
        fs_err::write(left.join("same.txt"), "identical").unwrap();
        fs_err::write(right.join("same.txt"), "identical").unwrap();

        (left, right)
    }

    // Helper for time-based sync tests (UpdateNewer/UpdateBoth).
    #[allow(dead_code)]
    fn make_time_dirs() -> (PathBuf, PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_sync_time_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();

        // Different content — mtime will be set by filesystem.
        fs_err::write(left.join("file.txt"), "version 1").unwrap();
        // Small delay to ensure different mtime.
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs_err::write(right.join("file.txt"), "version 2").unwrap();

        (left, right)
    }

    /// Build a `left`/`right` directory pair under `base`: one file on
    /// the left side only, one on the right side only, and one
    /// identical file on both sides.
    fn make_sync_dirs_at(base: &Path) -> (PathBuf, PathBuf) {
        let left = base.join("left");
        let right = base.join("right");

        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();

        fs_err::write(left.join("left_only.txt"), "left").unwrap();
        fs_err::write(right.join("right_only.txt"), "right").unwrap();
        fs_err::write(left.join("same.txt"), "identical").unwrap();
        fs_err::write(right.join("same.txt"), "identical").unwrap();

        (left, right)
    }

    /// Flatten a plan into `(action label, name)` pairs, so single-`fs`
    /// and pair plans can be compared for equality.
    fn flatten_plan(items: &[TransferItem]) -> Vec<(&'static str, String)> {
        items
            .iter()
            .map(|item| (item.action.label(), item.name.clone()))
            .collect()
    }

    #[test]
    fn sync_operation_labels() {
        assert_eq!(SyncOperation::MirrorLeft.label(), "mirror left → right");
        assert_eq!(SyncOperation::DeleteOrphans.label(), "delete orphans");
        assert_eq!(SyncOperation::UpdateBoth.label(), "update both");
    }

    #[test]
    fn sync_operation_all_has_unique_labels_and_default() {
        // The default must be reachable through `ALL` so a frontend that
        // starts from `SyncOperation::default()` can cycle back to it.
        assert!(SyncOperation::ALL.contains(&SyncOperation::default()));
        // Distinct labels keep a cycled UI from showing two identical rows.
        let mut labels: Vec<&str> = SyncOperation::ALL
            .iter()
            .map(SyncOperation::label)
            .collect();
        let count = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), count);
        assert!(labels.iter().all(|l| !l.is_empty()));
    }

    #[test]
    fn sync_result_dry_run() {
        let result = SyncResult {
            planned: vec![TransferItem::new(
                TransferAction::CopyLeft,
                "test.txt".to_string(),
                false,
                "/test.txt".to_string(),
            )],
            ..Default::default()
        };
        assert!(result.is_dry_run());
        assert_eq!(result.planned_count(), 1);
    }

    #[test]
    fn plan_mirror_items_left_only() {
        let comparison = DirComparison {
            entries: vec![
                DirEntry {
                    name: "left_only.txt".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(EntryInfo {
                        name: "left_only.txt".to_string(),
                        path: "/left/left_only.txt".to_string(),
                        size: 10,
                        modified: "2026-01-01T00:00:00Z".to_string(),
                        is_dir: false,
                        is_symlink: false,
                        hash: None,
                    }),
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "same.txt".to_string(),
                    status: DirEntryStatus::Same,
                    left: Some(EntryInfo {
                        name: "same.txt".to_string(),
                        path: "/left/same.txt".to_string(),
                        size: 10,
                        modified: "2026-01-01T00:00:00Z".to_string(),
                        is_dir: false,
                        is_symlink: false,
                        hash: None,
                    }),
                    right: Some(EntryInfo {
                        name: "same.txt".to_string(),
                        path: "/right/same.txt".to_string(),
                        size: 10,
                        modified: "2026-01-01T00:00:00Z".to_string(),
                        is_dir: false,
                        is_symlink: false,
                        hash: None,
                    }),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        };

        // Mirror left → right: copy left_only to right.
        let (items, conflicts, _) =
            plan_sync_items(&comparison, SyncOperation::MirrorLeft);
        assert!(conflicts.is_empty());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, TransferAction::CopyRight);
        assert_eq!(items[0].name, "left_only.txt");

        // Mirror right → left: delete left_only.
        let (items, conflicts, _) =
            plan_sync_items(&comparison, SyncOperation::MirrorRight);
        assert!(conflicts.is_empty());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, TransferAction::DeleteLeft);
    }

    #[test]
    fn plan_delete_orphans() {
        let comparison = DirComparison {
            entries: vec![
                DirEntry {
                    name: "left_only.txt".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(EntryInfo {
                        name: "left_only.txt".to_string(),
                        path: "/left/left_only.txt".to_string(),
                        size: 10,
                        modified: "2026-01-01T00:00:00Z".to_string(),
                        is_dir: false,
                        is_symlink: false,
                        hash: None,
                    }),
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "right_only.txt".to_string(),
                    status: DirEntryStatus::RightOrphan,
                    left: None,
                    right: Some(EntryInfo {
                        name: "right_only.txt".to_string(),
                        path: "/right/right_only.txt".to_string(),
                        size: 10,
                        modified: "2026-01-01T00:00:00Z".to_string(),
                        is_dir: false,
                        is_symlink: false,
                        hash: None,
                    }),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        };

        let (items, conflicts, _) =
            plan_sync_items(&comparison, SyncOperation::DeleteOrphans);
        assert!(conflicts.is_empty());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].action, TransferAction::DeleteLeft);
        assert_eq!(items[1].action, TransferAction::DeleteRight);
    }

    /// Metadata for an entry-info fixture in the update-plan tests.
    fn update_info(name: &str, path: &str) -> EntryInfo {
        EntryInfo {
            name: name.to_string(),
            path: path.to_string(),
            size: 10,
            modified: "2026-01-01T00:00:00Z".to_string(),
            is_dir: false,
            is_symlink: false,
            hash: None,
        }
    }

    /// A comparison carrying an orphan file on each side, a left-only
    /// orphan directory with a child, a pair newer on each side, and a
    /// pair with differing content but equal dates.
    fn update_both_comparison() -> DirComparison {
        DirComparison {
            entries: vec![
                DirEntry {
                    name: "left_only.txt".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(update_info(
                        "left_only.txt",
                        "/left/left_only.txt",
                    )),
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "right_only.txt".to_string(),
                    status: DirEntryStatus::RightOrphan,
                    left: None,
                    right: Some(update_info(
                        "right_only.txt",
                        "/right/right_only.txt",
                    )),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "orphan_dir".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(EntryInfo {
                        is_dir: true,
                        ..update_info("orphan_dir", "/left/orphan_dir")
                    }),
                    right: None,
                    center: None,
                    sub_entries: Some(Arc::new(DirComparison {
                        entries: vec![DirEntry {
                            name: "child.txt".to_string(),
                            status: DirEntryStatus::LeftOrphan,
                            left: Some(update_info(
                                "child.txt",
                                "/left/orphan_dir/child.txt",
                            )),
                            right: None,
                            center: None,
                            sub_entries: None,
                            name_conflict: false,
                        }],
                        ..Default::default()
                    })),
                    name_conflict: false,
                },
                DirEntry {
                    name: "newer_left.txt".to_string(),
                    status: DirEntryStatus::LeftNewer,
                    left: Some(update_info(
                        "newer_left.txt",
                        "/left/newer_left.txt",
                    )),
                    right: Some(update_info(
                        "newer_left.txt",
                        "/right/newer_left.txt",
                    )),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "newer_right.txt".to_string(),
                    status: DirEntryStatus::RightNewer,
                    left: Some(update_info(
                        "newer_right.txt",
                        "/left/newer_right.txt",
                    )),
                    right: Some(update_info(
                        "newer_right.txt",
                        "/right/newer_right.txt",
                    )),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "diff_equal_dates.txt".to_string(),
                    status: DirEntryStatus::DIFFERENT,
                    left: Some(update_info(
                        "diff_equal_dates.txt",
                        "/left/diff_equal_dates.txt",
                    )),
                    right: Some(update_info(
                        "diff_equal_dates.txt",
                        "/right/diff_equal_dates.txt",
                    )),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn plan_update_both_includes_orphans() {
        let comparison = update_both_comparison();

        let (items, conflicts, _) =
            plan_sync_items(&comparison, SyncOperation::UpdateBoth);
        assert!(conflicts.is_empty());
        // Orphans are propagated to the other side in both directions,
        // an orphan directory stays a single recursive item, newer pairs
        // update as before, and a `DIFFERENT` pair (equal dates) stays
        // skipped.
        assert_eq!(
            items
                .iter()
                .map(|item| (item.action.label(), item.name.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("copy left → right", "left_only.txt"),
                ("copy right → left", "right_only.txt"),
                ("copy left → right", "orphan_dir"),
                ("copy left → right", "newer_left.txt"),
                ("copy right → left", "newer_right.txt"),
            ],
        );
    }

    #[test]
    fn plan_newer_only_ops_exclude_orphans() {
        // `UpdateNewer` and `CopyNewer` must keep their newer-only
        // semantics: a comparison carrying nothing but orphans and
        // date-equal differences plans zero items.
        let comparison = DirComparison {
            entries: vec![
                DirEntry {
                    name: "left_only.txt".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(update_info(
                        "left_only.txt",
                        "/left/left_only.txt",
                    )),
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "right_only.txt".to_string(),
                    status: DirEntryStatus::RightOrphan,
                    left: None,
                    right: Some(update_info(
                        "right_only.txt",
                        "/right/right_only.txt",
                    )),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        };

        for operation in [SyncOperation::UpdateNewer, SyncOperation::CopyNewer]
        {
            let (items, conflicts, _) =
                plan_sync_items(&comparison, operation);
            assert!(
                items.is_empty(),
                "{operation:?} must not plan orphan transfers"
            );
            assert!(conflicts.is_empty());
        }
    }

    #[test]
    fn plan_copy_ops_never_overwrite_newer_target() {
        let comparison = update_both_comparison();

        // `CopyRight` must skip the pair whose right (target) side
        // alone is newer and count it as skipped. The left-newer pair,
        // the date-equal difference (the source keeps the win) and the
        // left-side orphans are all kept.
        let (items, conflicts, skipped_newer) =
            plan_sync_items(&comparison, SyncOperation::CopyRight);
        assert!(conflicts.is_empty());
        assert_eq!(
            items
                .iter()
                .map(|item| (item.action.label(), item.name.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("copy left → right", "left_only.txt"),
                ("copy left → right", "orphan_dir"),
                ("copy left → right", "newer_left.txt"),
                ("copy left → right", "diff_equal_dates.txt"),
            ],
        );
        assert_eq!(skipped_newer, 1);

        // `CopyLeft` applies the rule independently in its own
        // direction: the left-newer pair is skipped, the right orphan
        // and the right-newer pair are kept.
        let (items, conflicts, skipped_newer) =
            plan_sync_items(&comparison, SyncOperation::CopyLeft);
        assert!(conflicts.is_empty());
        assert_eq!(
            items
                .iter()
                .map(|item| (item.action.label(), item.name.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("copy right → left", "right_only.txt"),
                ("copy right → left", "newer_right.txt"),
                ("copy right → left", "diff_equal_dates.txt"),
            ],
        );
        assert_eq!(skipped_newer, 1);
    }

    /// Metadata for a clash fixture.
    fn clash_info(name: &str, path: &str, is_dir: bool) -> EntryInfo {
        EntryInfo {
            name: name.to_string(),
            path: path.to_string(),
            size: if is_dir { 4096 } else { 10 },
            modified: "2026-01-01T00:00:00Z".to_string(),
            is_dir,
            is_symlink: false,
            hash: None,
        }
    }

    /// A comparison where a left-side file and a right-side directory share
    /// the name `notes`, plus an unrelated left-only file.
    fn name_clash_comparison() -> DirComparison {
        DirComparison {
            entries: vec![
                DirEntry {
                    name: "notes".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(clash_info("notes", "/left/notes", false)),
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: true,
                },
                DirEntry {
                    name: "notes".to_string(),
                    status: DirEntryStatus::RightOrphan,
                    left: None,
                    right: Some(clash_info("notes", "/right/notes", true)),
                    center: None,
                    // The clash directory is walked during comparison; its
                    // children must never leak into the plan.
                    sub_entries: Some(std::sync::Arc::new(DirComparison {
                        entries: vec![DirEntry {
                            name: "inner.txt".to_string(),
                            status: DirEntryStatus::RightOrphan,
                            left: None,
                            right: Some(clash_info(
                                "inner.txt",
                                "/right/notes/inner.txt",
                                false,
                            )),
                            center: None,
                            sub_entries: None,
                            name_conflict: false,
                        }],
                        ..Default::default()
                    })),
                    name_conflict: true,
                },
                DirEntry {
                    name: "solo.txt".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(clash_info(
                        "solo.txt",
                        "/left/solo.txt",
                        false,
                    )),
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn plan_reports_name_conflicts_instead_of_transferring_them() {
        let comparison = name_clash_comparison();

        for op in SyncOperation::ALL {
            let (items, conflicts, _) = plan_sync_items(&comparison, op);
            assert!(
                items
                    .iter()
                    .all(|i| i.name != "notes" && i.name != "inner.txt"),
                "{op:?} must not plan an operation on the clash: {items:?}"
            );
            assert_eq!(
                conflicts.len(),
                1,
                "{op:?} must report the clash exactly once"
            );
            assert_eq!(conflicts[0].name, "notes");
            assert_eq!(conflicts[0].path, "/left/notes");
            assert!(!conflicts[0].left_is_dir);
        }

        // Non-conflicting orphans are still planned.
        let (items, ..) =
            plan_sync_items(&comparison, SyncOperation::MirrorLeft);
        assert_eq!(items.len(), 1, "planned: {items:?}");
        assert_eq!(items[0].name, "solo.txt");
    }

    #[tokio::test]
    async fn sync_skips_name_conflicts_and_still_executes() {
        let base = env::temp_dir()
            .join(format!("cocomo_sync_clash_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let (left, right) = make_sync_dirs_at(&base);
        fs_err::write(left.join("notes"), "file side").unwrap();
        fs_err::create_dir_all(right.join("notes")).unwrap();
        fs_err::write(right.join("notes/inner.txt"), "inner").unwrap();

        let fs = LocalFs::new("test");
        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: false,
            ..Default::default()
        };

        let result =
            sync_directories(&fs, &left, &right, &rules).await.unwrap();

        // The clash is reported, never planned.
        assert_eq!(result.conflicts.len(), 1);
        assert_eq!(result.conflicts[0].name, "notes");
        assert!(!result.conflicts[0].left_is_dir);
        assert!(
            result.planned.iter().all(|i| i.name != "notes"),
            "planned: {:?}",
            result.planned
        );

        // Everything else executed: the clash halves both survived.
        let transfer = result.transfer.expect("transfers should execute");
        assert!(transfer.is_ok(), "errors: {:?}", transfer.errors);
        assert!(fs_err::metadata(left.join("notes")).unwrap().is_file());
        assert!(fs_err::metadata(right.join("notes")).unwrap().is_dir());
        assert!(right.join("notes/inner.txt").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plan_sync_link_policy_follows_the_rules() {
        // A link facing a directory of the same name on the other side:
        // with links preserved the pair clashes (link vs. dir), while
        // following links types the pair by the resolved target, so the
        // plan must reflect the rules' link policy.
        let base = env::temp_dir()
            .join(format!("cocomo_sync_follow_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(left.join("realdir")).unwrap();
        fs_err::create_dir_all(right.join("lnk")).unwrap();
        fs_err::write(left.join("realdir/file.txt"), "content").unwrap();
        fs_err::write(right.join("lnk/file.txt"), "content").unwrap();
        std::os::unix::fs::symlink("realdir", left.join("lnk")).unwrap();

        let fs = LocalFs::new("sync_follow");

        // Preserved links (the default): the link keeps its own
        // (non-dir) type and clashes with the directory of the same
        // name.
        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: true,
            ..Default::default()
        };
        let result = plan_sync(&fs, &left, &right, &rules).await.unwrap();
        assert_eq!(
            result.conflicts.len(),
            1,
            "conflicts: {:?}",
            result.conflicts
        );
        assert_eq!(result.conflicts[0].name, "lnk");

        // Followed links: both sides are dirs, so no conflict arises.
        let follow_rules = SyncRules {
            follow_links: true,
            ..rules.clone()
        };
        let result =
            plan_sync(&fs, &left, &right, &follow_rules).await.unwrap();
        assert!(
            result.conflicts.is_empty(),
            "conflicts: {:?}",
            result.conflicts
        );

        // Not preserving links resolves the link just as well: the
        // node it points to would be copied.
        let unpreserved_rules = SyncRules {
            copy_options: CopyOptions {
                preserve_links: false,
                ..CopyOptions::default()
            },
            ..rules.clone()
        };
        let result = plan_sync(&fs, &left, &right, &unpreserved_rules)
            .await
            .unwrap();
        assert!(
            result.conflicts.is_empty(),
            "conflicts: {:?}",
            result.conflicts
        );

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn plan_sync_dry_run() {
        let (left, right) = make_sync_dirs();
        let fs = LocalFs::new("test");

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: true,
            ..Default::default()
        };

        let result = plan_sync(&fs, &left, &right, &rules).await.unwrap();
        assert!(result.is_dry_run());
        // Should plan: copy left_only → right, delete right_only.
        assert!(result.planned_count() >= 1);

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn plan_sync_orphan_dir_is_single_item() {
        // An orphan directory whose subtree is compared must still be
        // planned as one recursive operation, not expanded into duplicate
        // per-child items.
        let base = env::temp_dir()
            .join(format!("cocomo_sync_orphan_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let (left, right) = make_sync_dirs_at(&base);
        fs_err::create_dir_all(left.join("orphan_dir/inner")).unwrap();
        fs_err::write(left.join("orphan_dir/inner/n.txt"), "n").unwrap();

        let fs = LocalFs::new("test");
        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: true,
            ..Default::default()
        };

        let result = plan_sync(&fs, &left, &right, &rules).await.unwrap();
        // Base fixture plans two items (copy left_only, delete right_only);
        // the orphan dir adds exactly one more: the directory itself.
        assert_eq!(result.planned_count(), 3, "planned: {:?}", result.planned);
        let dir_item = result
            .planned
            .iter()
            .find(|i| i.name == "orphan_dir")
            .expect("orphan dir should be planned");
        assert!(dir_item.is_dir);
        assert!(!result.planned.iter().any(|i| i.name == "n.txt"));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn sync_mirror_left() {
        let (left, right) = make_sync_dirs();
        let fs = LocalFs::new("test");

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: false,
            ..Default::default()
        };

        let result =
            sync_directories(&fs, &left, &right, &rules).await.unwrap();
        let transfer = result.transfer.unwrap();
        assert!(
            transfer.is_ok(),
            "sync should succeed: {:?}",
            transfer.errors
        );

        // After mirror left → right:
        // - left_only.txt should exist on right
        // - right_only.txt should be deleted from right
        assert!(right.join("left_only.txt").exists());
        assert!(!right.join("right_only.txt").exists());
        // same.txt should still exist
        assert!(right.join("same.txt").exists());

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn sync_delete_orphans() {
        let (left, right) = make_sync_dirs();
        let fs = LocalFs::new("test");

        let rules = SyncRules {
            operation: SyncOperation::DeleteOrphans,
            dry_run: false,
            ..Default::default()
        };

        let result =
            sync_directories(&fs, &left, &right, &rules).await.unwrap();
        let transfer = result.transfer.unwrap();
        assert!(
            transfer.is_ok(),
            "sync should succeed: {:?}",
            transfer.errors
        );

        // Orphans should be deleted.
        assert!(!left.join("left_only.txt").exists());
        assert!(!right.join("right_only.txt").exists());
        // Same file should remain.
        assert!(left.join("same.txt").exists());
        assert!(right.join("same.txt").exists());

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn sync_copy_right() {
        let (left, right) = make_sync_dirs();
        let fs = LocalFs::new("test");

        let rules = SyncRules {
            operation: SyncOperation::CopyRight,
            dry_run: false,
            ..Default::default()
        };

        let result =
            sync_directories(&fs, &left, &right, &rules).await.unwrap();
        let transfer = result.transfer.unwrap();
        assert!(
            transfer.is_ok(),
            "sync should succeed: {:?}",
            transfer.errors
        );

        // CopyRight copies left-only to right, but does NOT delete right-only.
        assert!(right.join("left_only.txt").exists());
        assert!(right.join("right_only.txt").exists()); // not deleted

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn sync_empty_comparison() {
        let base = env::temp_dir()
            .join(format!("cocomo_sync_empty_{}", process::id()));
        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();

        let fs = LocalFs::new("test");

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: false,
            ..Default::default()
        };

        let result =
            sync_directories(&fs, &left, &right, &rules).await.unwrap();
        assert_eq!(result.planned_count(), 0);
        // No transfers were executed, so the result must read as dry-run.
        assert!(result.is_dry_run());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn sync_pair_mirror_left_parity() {
        let base1 = TempDir::new().unwrap();
        let base2 = TempDir::new().unwrap();
        let (left1, right1) = make_sync_dirs_at(base1.path());
        let (left2, right2) = make_sync_dirs_at(base2.path());

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: false,
            ..Default::default()
        };

        // Single-`fs` reference run.
        let fs1 = LocalFs::new("left-parity-1");
        let result1 = sync_directories(&fs1, &left1, &right1, &rules)
            .await
            .unwrap();

        // Pair run: one provider instance, addressed as `Shared`.
        let fs2 = LocalFs::new("left-parity-2");
        let result2 = sync_directories_pair(
            FsPair::shared(&fs2),
            &left2,
            &right2,
            &rules,
        )
        .await
        .unwrap();

        let transfer1 = result1.transfer.unwrap();
        let transfer2 = result2.transfer.unwrap();
        assert!(
            transfer1.is_ok() && transfer2.is_ok(),
            "syncs should succeed: {:?} / {:?}",
            transfer1.errors,
            transfer2.errors
        );
        // Parity: the pair pipeline plans and executes exactly what
        // the single-`fs` wrapper plans and executes...
        assert_eq!(
            flatten_plan(&result1.planned),
            flatten_plan(&result2.planned)
        );
        assert_eq!(transfer1.succeeded, transfer2.succeeded);
        // ...and the same file outcome on both trees.
        assert!(right2.join("left_only.txt").exists());
        assert!(!right2.join("right_only.txt").exists());
    }

    #[tokio::test]
    async fn sync_pair_mirror_right_parity() {
        let base1 = TempDir::new().unwrap();
        let base2 = TempDir::new().unwrap();
        let (left1, right1) = make_sync_dirs_at(base1.path());
        let (left2, right2) = make_sync_dirs_at(base2.path());

        let rules = SyncRules {
            operation: SyncOperation::MirrorRight,
            dry_run: false,
            ..Default::default()
        };

        // Single-`fs` reference run.
        let fs1 = LocalFs::new("right-parity-1");
        let result1 = sync_directories(&fs1, &left1, &right1, &rules)
            .await
            .unwrap();

        // Pair run: one provider instance, addressed as `Shared`.
        let fs2 = LocalFs::new("right-parity-2");
        let result2 = sync_directories_pair(
            FsPair::shared(&fs2),
            &left2,
            &right2,
            &rules,
        )
        .await
        .unwrap();

        let transfer1 = result1.transfer.unwrap();
        let transfer2 = result2.transfer.unwrap();
        assert!(
            transfer1.is_ok() && transfer2.is_ok(),
            "syncs should succeed: {:?} / {:?}",
            transfer1.errors,
            transfer2.errors
        );
        assert_eq!(
            flatten_plan(&result1.planned),
            flatten_plan(&result2.planned)
        );
        assert_eq!(transfer1.succeeded, transfer2.succeeded);
        // Mirror right → left: `right_only.txt` was copied to the
        // left side, `left_only.txt` was deleted from it.
        assert!(left2.join("right_only.txt").exists());
        assert!(!left2.join("left_only.txt").exists());
    }

    #[tokio::test]
    async fn sync_pair_separate_dry_run() {
        let base1 = TempDir::new().unwrap();
        let base2 = TempDir::new().unwrap();
        let (left1, right1) = make_sync_dirs_at(base1.path());
        let (left2, right2) = make_sync_dirs_at(base2.path());

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: true,
            ..Default::default()
        };

        let fs1 = LocalFs::new("dry-1");
        let result1 = plan_sync(&fs1, &left1, &right1, &rules).await.unwrap();

        // Two provider instances, one per side.
        let fs_left = LocalFs::new("dry-left");
        let fs_right = LocalFs::new("dry-right");
        let result2 = plan_sync_pair(
            FsPair::Separate(&fs_left, &fs_right),
            &left2,
            &right2,
            &rules,
        )
        .await
        .unwrap();

        // Dry-run planning must not execute anything...
        assert!(result1.is_dry_run() && result2.is_dry_run());
        // ...and the pair pipeline plans what the single-`fs` wrapper
        // plans.
        assert_eq!(
            flatten_plan(&result1.planned),
            flatten_plan(&result2.planned)
        );
        // Nothing was executed, so tree 2 keeps its original
        // content on both sides.
        assert!(left2.join("left_only.txt").exists());
        assert!(left2.join("same.txt").exists());
        assert!(right2.join("right_only.txt").exists());
        assert!(right2.join("same.txt").exists());
    }

    #[tokio::test]
    async fn sync_pair_separate_cross_boundary() {
        let base = TempDir::new().unwrap();
        let (left, right) = make_sync_dirs_at(base.path());

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: false,
            ..Default::default()
        };

        let fs_left = LocalFs::new("sep-left");
        let fs_right = LocalFs::new("sep-right");
        let result = sync_directories_pair(
            FsPair::Separate(&fs_left, &fs_right),
            &left,
            &right,
            &rules,
        )
        .await
        .unwrap();

        let transfer = result.transfer.unwrap();
        // The cross-boundary copy (left → right) streams the content
        // into a freshly created destination file, and the orphan delete
        // runs on the provider addressing its side.
        assert!(
            transfer.is_ok(),
            "sync should succeed: {:?}",
            transfer.errors
        );
        assert!(right.join("left_only.txt").exists());
        assert!(!right.join("right_only.txt").exists());
    }

    #[tokio::test]
    async fn sync_pair_separate_mockfs_cross_provider() {
        // Two independent `MockFs` trees: the left side has an extra
        // file and a directory, the right side has an orphan.
        let left_fs = MockFs::new("mock-left")
            .with_dir("/left")
            .with_file("/left/left_only.txt", "only left")
            .with_file("/left/same.txt", "identical")
            .with_dir("/left/shared")
            .with_file("/left/shared/nested.txt", "nested");
        let right_fs = MockFs::new("mock-right")
            .with_dir("/right")
            .with_file("/right/right_only.txt", "only right")
            .with_file("/right/same.txt", "identical");

        // `compare_files` must be enabled: the mock's mtimes are
        // non-deterministic, so a size/mtime-only comparison would
        // misclassify the identical file.
        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: false,
            compare_content: true,
            ..Default::default()
        };

        let result = sync_directories_pair(
            FsPair::Separate(&left_fs, &right_fs),
            Path::new("/left"),
            Path::new("/right"),
            &rules,
        )
        .await
        .unwrap();

        // The identical file was classified as Same, so the plan only
        // covers the left-only entries and the right-side orphan.
        assert!(
            !result.planned.iter().any(|i| i.name == "same.txt"),
            "plan should not touch same.txt: {:?}",
            result.planned
        );
        assert_eq!(result.planned_count(), 3);

        let transfer = result.transfer.unwrap();
        assert!(
            transfer.is_ok(),
            "sync should succeed: {:?}",
            transfer.errors
        );
        // Mirror left → right: the left-only file and directory were
        // mirrored across the boundary, the orphan was deleted.
        assert_eq!(
            mock_content(&right_fs, "/right/left_only.txt").await,
            b"only left"
        );
        assert_eq!(
            mock_content(&right_fs, "/right/shared/nested.txt").await,
            b"nested"
        );
        assert!(
            right_fs
                .read_path(Path::new("/right/right_only.txt"), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn sync_pair_refuses_execution_when_comparison_has_errors() {
        // The left side has a subdirectory that cannot be read, so the
        // planning comparison carries an error. Executing a mirror on top
        // of an incomplete plan could delete entries that were never seen,
        // so the sync must abort.
        let left_fs = MockFs::new("mock-left")
            .with_dir("/left")
            .with_file("/left/left_only.txt", "only left")
            .with_dir("/left/blocked")
            .with_error(
                "/left/blocked",
                FsError::permission_denied(
                    FsOperation::ReadDir,
                    PathBuf::from("/left/blocked"),
                ),
            );
        let right_fs = MockFs::new("mock-right").with_dir("/right");

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: false,
            compare_content: true,
            ..Default::default()
        };

        let result = sync_directories_pair(
            FsPair::Separate(&left_fs, &right_fs),
            Path::new("/left"),
            Path::new("/right"),
            &rules,
        )
        .await;

        match result {
            Err(FsError::Incomplete { errors }) => {
                assert_eq!(errors.len(), 1);
                assert!(matches!(errors[0], FsError::PermissionDenied { .. }));
            }
            other => panic!("expected Err(Incomplete), got {other:?}"),
        }

        // Nothing was transferred: the destination tree is untouched.
        assert!(
            right_fs
                .read_path(Path::new("/right/left_only.txt"), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn sync_pair_dry_run_keeps_comparison_errors() {
        // Dry runs never execute, so the errors stay in the result for the
        // caller to surface instead of aborting.
        let left_fs = MockFs::new("mock-left")
            .with_dir("/left")
            .with_file("/left/left_only.txt", "only left")
            .with_dir("/left/blocked")
            .with_error(
                "/left/blocked",
                FsError::permission_denied(
                    FsOperation::ReadDir,
                    PathBuf::from("/left/blocked"),
                ),
            );
        let right_fs = MockFs::new("mock-right").with_dir("/right");

        let rules = SyncRules {
            operation: SyncOperation::MirrorLeft,
            dry_run: true,
            compare_content: true,
            ..Default::default()
        };

        let result = sync_directories_pair(
            FsPair::Separate(&left_fs, &right_fs),
            Path::new("/left"),
            Path::new("/right"),
            &rules,
        )
        .await
        .unwrap();

        assert_eq!(result.errors.len(), 1);
        assert!(matches!(result.errors[0], FsError::PermissionDenied { .. }));
    }

    /// A sync-executed copy honors the rules' `copy_options`: with
    /// `preserve_mode` the file mode inside the planned directory
    /// carries over, and the default `preserve_timestamps` restores the
    /// source mtime.
    #[cfg(unix)]
    #[tokio::test]
    async fn sync_copy_honors_copy_options() {
        use std::{
            fs,
            os::unix::fs::PermissionsExt,
            time::{Duration, UNIX_EPOCH},
        };

        let base = env::temp_dir()
            .join(format!("cocomo_sync_opts_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(left.join("sub")).unwrap();
        fs_err::create_dir_all(&right).unwrap();

        let src_file = left.join("sub/f.txt");
        fs_err::write(&src_file, "content").unwrap();
        fs::set_permissions(&src_file, fs::Permissions::from_mode(0o640))
            .unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::File::open(&src_file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();

        let fs = LocalFs::new("sync-opts");
        let rules = SyncRules {
            operation: SyncOperation::CopyRight,
            dry_run: false,
            copy_options: CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            },
            ..Default::default()
        };

        let result =
            sync_directories(&fs, &left, &right, &rules).await.unwrap();
        let transfer = result.transfer.expect("sync must execute");
        assert!(
            transfer.is_ok(),
            "sync should succeed: {:?}",
            transfer.errors
        );

        let dst_meta = fs_err::metadata(right.join("sub/f.txt")).unwrap();
        assert_eq!(
            dst_meta.permissions().mode() & 0o777,
            0o640,
            "the rules' preserve_mode carries the file mode over"
        );
        assert_eq!(
            dst_meta.modified().unwrap(),
            old,
            "the rules' default timestamp preservation carries the mtime over"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    fn traversal_zip(dir: &Path) -> PathBuf {
        use std::io::Write as _;

        let path = dir.join("evil.zip");
        let mut writer =
            ::zip::ZipWriter::new(fs_err::File::create(&path).unwrap());
        let opts = ::zip::write::SimpleFileOptions::default();
        for name in [
            "../evil.txt",
            "a/../../evil2.txt",
            "/etc/passwd",
            "C:\\evil.txt",
        ] {
            writer.start_file(name, opts).unwrap();
            writer.write_all(b"escape").unwrap();
        }
        writer.start_file("good.txt", opts).unwrap();
        writer.write_all(b"ok").unwrap();
        writer.finish().unwrap();
        path
    }

    #[tokio::test]
    async fn sync_surfaces_rejected_zip_entries_as_warnings() {
        let dir = TempDir::new().unwrap();
        let provider =
            Provider::Zip(ZipFs::open(traversal_zip(dir.path())).unwrap());
        let rules = SyncRules {
            dry_run: true,
            ..SyncRules::default()
        };

        let result = sync_directories(
            &provider,
            Path::new("/"),
            Path::new("/"),
            &rules,
        )
        .await
        .unwrap();

        let entries: Vec<&str> = result
            .warnings
            .iter()
            .map(|warning| warning.entry.as_str())
            .collect();
        assert_eq!(entries.len(), 4);
        for name in [
            "../evil.txt",
            "a/../../evil2.txt",
            "/etc/passwd",
            "C:\\evil.txt",
        ] {
            assert!(entries.contains(&name), "missing warning for {name:?}");
        }
        assert!(result.errors.is_empty());
    }
}
