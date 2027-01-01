// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Transfer operations between filesystem providers.
//!
//! A [`TransferAction`] describes a single copy, move, or delete operation.
//! Actions are collected into a batch and executed via
//! [`execute_transfers`], which uses the node-based [`WritableFileSystem`]
//! API to perform all I/O through opaque node identifiers. The
//! provider(s) addressing the two sides arrive as an [`FsPair`]: one
//! provider instance shared by both sides, or two distinct instances.
//!
//! # Design
//!
//! Transfers operate on a per-entry basis. Each [`TransferItem`] carries the
//! entry's path relative to the compared side roots, and the action to
//! perform. The executor walks the batch sequentially, reporting progress
//! and errors. Non-fatal errors are collected rather than aborting the
//! entire batch. A nested entry transfers to the same relative path on the
//! target side; missing target-side directories are created on demand.

#[allow(unused_imports)]
use std::sync::Arc;
use std::{
    fmt,
    path::{Component, Path, PathBuf},
};

use bytes::Bytes;
use futures::{Stream, StreamExt, future::BoxFuture, stream};

use crate::{
    CopyOptions, DirComparison, DirEntryStatus, FsError, FsOperation,
    node::NodeKind, scan::is_safe_entry_component,
};

// ---------------------------------------------------------------------------
// Transfer actions
// ---------------------------------------------------------------------------

/// The kind of transfer operation to perform on a single entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferAction {
    /// Copy to the left side (from the right).
    CopyLeft,
    /// Copy to the right side (from the left).
    CopyRight,
    /// Delete from the left side.
    DeleteLeft,
    /// Delete from the right side.
    DeleteRight,
    /// Move to the left side (from the right).
    MoveLeft,
    /// Move to the right side (from the left).
    MoveRight,
}

impl TransferAction {
    /// Return a human-readable label for this action.
    pub fn label(&self) -> &'static str {
        match self {
            // The variant names the destination side, so the label shows
            // the data flow in the opposite direction.
            TransferAction::CopyLeft => "copy right → left",
            TransferAction::CopyRight => "copy left → right",
            TransferAction::DeleteLeft => "delete left",
            TransferAction::DeleteRight => "delete right",
            TransferAction::MoveLeft => "move right → left",
            TransferAction::MoveRight => "move left → right",
        }
    }

    /// Return the status mask this action applies to.
    ///
    /// The variant names the destination side, so one-sided actions apply
    /// to entries orphaned on the *other* side. Membership is tested as a
    /// mask intersection on the entry's status bitmap; for directory rows
    /// the aggregated bitmap matches through the bits of its subtree, and
    /// the collection walk expands such directories into per-child items.
    pub fn applicable_statuses(&self) -> DirEntryStatus {
        match self {
            TransferAction::CopyLeft => DirEntryStatus::RightOrphan,
            TransferAction::CopyRight => DirEntryStatus::LeftOrphan,
            TransferAction::DeleteLeft => DirEntryStatus::LeftOrphan,
            TransferAction::DeleteRight => DirEntryStatus::RightOrphan,
            TransferAction::MoveLeft => DirEntryStatus::RightOrphan,
            TransferAction::MoveRight => DirEntryStatus::LeftOrphan,
        }
    }
}

// ---------------------------------------------------------------------------
// Transfer items
// ---------------------------------------------------------------------------

/// A single transfer operation to be executed.
#[derive(Clone, Debug, PartialEq)]
pub struct TransferItem {
    /// The action to perform.
    pub action: TransferAction,
    /// Entry name.
    pub name: String,
    /// Whether this entry is a directory.
    pub is_dir: bool,
    /// Entry path relative to the compared side roots (`/`-separated).
    ///
    /// The executor addresses both sides by this path, so a nested entry
    /// lands at the same relative path on the target side. When empty, the
    /// executor falls back to [`Self::name`].
    pub rel_path: String,
}

impl TransferItem {
    /// Create a new transfer item.
    pub fn new(
        action: TransferAction,
        name: String,
        is_dir: bool,
        rel_path: String,
    ) -> Self {
        Self {
            action,
            name,
            is_dir,
            rel_path,
        }
    }
}

// ---------------------------------------------------------------------------
// Transfer result
// ---------------------------------------------------------------------------

/// A single failed transfer, carrying the item context the executor knows:
/// the [`TransferAction`] that was attempted and the entry's path relative
/// to the side roots. The rendered text names the action and path in front
/// of the underlying [`FsError`], so a batch failure message says *what*
/// failed *where* instead of a bare filesystem error.
#[derive(Clone, Debug)]
pub struct TransferFailure {
    /// The action that was attempted.
    pub action: TransferAction,
    /// The entry path (relative to the side roots) the action failed on.
    pub path: String,
    /// The underlying filesystem error.
    pub error: FsError,
}

impl fmt::Display for TransferFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} `{}`: {}", self.action.label(), self.path, self.error)
    }
}

impl std::error::Error for TransferFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Result of executing a batch of transfers.
#[derive(Clone, Debug, Default)]
pub struct TransferResult {
    /// Number of successfully completed operations.
    pub succeeded: usize,
    /// Number of operations that failed.
    pub failed: usize,
    /// Per-item failures encountered during the transfer, each carrying
    /// the failed action and path.
    pub errors: Vec<TransferFailure>,
}

impl TransferResult {
    /// Return `true` if all operations succeeded.
    pub fn is_ok(&self) -> bool {
        self.failed == 0
    }

    /// Merge another result into this one.
    pub fn merge(&mut self, other: TransferResult) {
        self.succeeded += other.succeeded;
        self.failed += other.failed;
        self.errors.extend(other.errors);
    }
}

// ---------------------------------------------------------------------------
// Transfer planning
// ---------------------------------------------------------------------------

/// Generate a list of transfer items from a [`DirComparison`] result.
///
/// Walks the comparison tree and collects all entries that match the given
/// action. For example, [`TransferAction::CopyLeft`] will collect all
/// `RightOnly` entries, because they need to be copied to the left side.
///
/// Entries flagged with [`crate::DirEntry::name_conflict`] are never
/// collected: a file cannot be transferred onto a directory of the same
/// name. Use [`crate::plan_sync_pair`] to have those clashes reported as
/// [`crate::NameConflict`]s.
pub fn plan_transfers(
    comparison: &DirComparison,
    action: TransferAction,
) -> Vec<TransferItem> {
    let mut items = Vec::new();
    collect_transfer_items(comparison, &action, &mut items);
    items
}

fn collect_transfer_items(
    comparison: &DirComparison,
    action: &TransferAction,
    items: &mut Vec<TransferItem>,
) {
    let applicable = action.applicable_statuses();

    for entry in &comparison.entries {
        // A file colliding with a directory of the same name is never a
        // transfer candidate; the sync planner reports it instead.
        if entry.name_conflict {
            continue;
        }
        if applicable.intersects(entry.status) {
            let is_dir = entry
                .left
                .as_ref()
                .or(entry.right.as_ref())
                .is_some_and(|info| info.is_dir);

            // If the entry is a directory with resolved sub-entries, recurse
            // into them instead of adding the directory itself. This avoids
            // duplicate operations when the executor would process the
            // directory contents individually.
            if is_dir && entry.sub_entries.is_some() {
                if let Some(ref sub) = entry.sub_entries {
                    collect_transfer_items(sub, action, items);
                }
            } else {
                items.push(TransferItem::new(
                    *action,
                    entry.name.clone(),
                    is_dir,
                    entry
                        .left
                        .as_ref()
                        .or(entry.right.as_ref())
                        .map(|info| info.path.clone())
                        .unwrap_or_default(),
                ));
            }
        } else if let Some(ref sub) = entry.sub_entries {
            // Recurse into sub-directories even when the entry itself doesn't
            // match the action, to handle nested differences.
            collect_transfer_items(sub, action, items);
        }
    }
}

// ---------------------------------------------------------------------------
// Filesystem pairs
// ---------------------------------------------------------------------------

/// The filesystem provider(s) addressed by one compare or sync run.
///
/// Node ids are provider-instance local, so the pipeline must know
/// statically whether the two sides share one provider instance or
/// address two distinct ones: a destination `DirId` resolved on a
/// provider other than the one executing the write would silently
/// address the wrong tree. Provider identity (`NodeFileSystem::id`)
/// cannot express this distinction — two `LocalFs` instances on the
/// same volume share a device-id `FileSystemId` while their node
/// caches, path indexes, and tombstones stay per-instance, one cache
/// per [`LocalEndpoints`](crate::LocalEndpoints) scope — so the caller
/// states it explicitly.
///
/// `Clone`/`Copy` are implemented manually (instead of derived) so they
/// do not constrain `L` and `R`: a pair is a pair of *references*, and
/// copying one must stay cheap regardless of the addressed providers.
pub enum FsPair<'a, L, R> {
    /// One provider instance addressing both sides (same-fs fast path).
    Shared(&'a L),
    /// Two distinct provider instances (left, right).
    Separate(&'a L, &'a R),
}

// Manual impls without `L: Clone`/`R: Clone` bounds (a derived `Copy`
// would add implicit bounds on *all* type parameters, which breaks
// reusing one pair across the compare and execute phases).
impl<L, R> Clone for FsPair<'_, L, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<L, R> Copy for FsPair<'_, L, R> {}

impl<'a, N> FsPair<'a, N, N> {
    /// Address both sides with one shared provider instance.
    pub fn shared(fs: &'a N) -> Self {
        Self::Shared(fs)
    }
}

// ---------------------------------------------------------------------------
// Transfer execution
// ---------------------------------------------------------------------------

/// Execute a batch of transfer items using the node-based API.
///
/// This function resolves the source and destination paths to node IDs and
/// performs the actual I/O through [`WritableFileSystem`]. Non-fatal errors
/// are collected rather than aborting the batch.
///
/// # Arguments
///
/// * `items` - The transfer items to execute.
/// * `left_path` - Root path of the left side.
/// * `right_path` - Root path of the right side.
/// * `pair` - The provider(s) addressing the two sides. With a
///   [`FsPair::Separate`] pair, cross-boundary copies stream the source
///   content into a freshly created destination entry (directories are
///   mirrored recursively) and cross-boundary moves run as copy + delete;
///   single-side operations run against the provider addressing their side.
/// * `options` - POSIX `cp`-like preservation behavior for executed copies;
///   see [`CopyOptions`].
///
/// A batch that writes to a read-only destination is rejected once up front:
/// the result reports every item as failed with a single read-only error,
/// and no item is attempted.
pub async fn execute_transfers<L, R>(
    items: &[TransferItem],
    left_path: &Path,
    right_path: &Path,
    pair: FsPair<'_, L, R>,
    options: &CopyOptions,
) -> TransferResult
where
    L: crate::fs::WritableFileSystem<Nid = u64>,
    R: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Check write capability once per destination side before running any
    // item, so a mixed batch cannot partially apply before hitting a
    // read-only provider.
    match pair {
        FsPair::Shared(fs) => {
            if let Some(item) = items.first()
                && let Err(error) = fs.check_writable(FsOperation::Write)
            {
                return preflight_failure(items, item, error);
            }
        }
        FsPair::Separate(left, right) => {
            if let Some(item) =
                items.iter().find(|item| writes_left_side(item.action))
                && let Err(error) = left.check_writable(FsOperation::Write)
            {
                return preflight_failure(items, item, error);
            }
            if let Some(item) =
                items.iter().find(|item| writes_right_side(item.action))
                && let Err(error) = right.check_writable(FsOperation::Write)
            {
                return preflight_failure(items, item, error);
            }
        }
    }

    let mut result = TransferResult::default();

    for item in items {
        match execute_single_transfer(
            item, left_path, right_path, pair, options,
        )
        .await
        {
            Ok(()) => result.succeeded += 1,
            Err(e) => {
                result.failed += 1;
                result.errors.push(TransferFailure {
                    action: item.action,
                    path: item_rel(item).to_owned(),
                    error: e,
                });
            }
        }
    }

    result
}

/// Whether `action` writes to the left side of an [`FsPair::Separate`].
fn writes_left_side(action: TransferAction) -> bool {
    matches!(
        action,
        TransferAction::CopyLeft
            | TransferAction::DeleteLeft
            | TransferAction::MoveLeft
            | TransferAction::MoveRight
    )
}

/// Whether `action` writes to the right side of an [`FsPair::Separate`].
fn writes_right_side(action: TransferAction) -> bool {
    matches!(
        action,
        TransferAction::CopyRight
            | TransferAction::DeleteRight
            | TransferAction::MoveLeft
            | TransferAction::MoveRight
    )
}

/// Build the batch result for a read-only destination refusal: no item ran,
/// every item counts as failed, and the read-only error is reported once
/// against the item that would write the read-only side.
fn preflight_failure(
    items: &[TransferItem],
    item: &TransferItem,
    error: FsError,
) -> TransferResult {
    TransferResult {
        succeeded: 0,
        failed: items.len(),
        errors: vec![TransferFailure {
            action: item.action,
            path: item_rel(item).to_owned(),
            error,
        }],
    }
}

/// Execute a single transfer item against the provider pair.
///
/// The entry is addressed by its path relative to the side roots (see
/// [`item_rel`]), so a nested selection like `def/ghi/b.txt` transfers from
/// `<left_root>/def/ghi/b.txt` to `<right_root>/def/ghi/b.txt`, creating the
/// target-side nesting if needed.
async fn execute_single_transfer<L, R>(
    item: &TransferItem,
    left_path: &Path,
    right_path: &Path,
    pair: FsPair<'_, L, R>,
    options: &CopyOptions,
) -> Result<(), FsError>
where
    L: crate::fs::WritableFileSystem<Nid = u64>,
    R: crate::fs::WritableFileSystem<Nid = u64>,
{
    let rel = item_rel(item);
    match pair {
        // One provider instance addresses both sides, so node IDs
        // resolved on one side are valid on the other and the
        // same-filesystem helpers apply unchanged.
        FsPair::Shared(fs) => match item.action {
            TransferAction::CopyLeft => {
                // Copy from right to left.
                copy_entry(
                    fs,
                    right_path,
                    rel,
                    item.is_dir,
                    fs,
                    left_path,
                    options,
                )
                .await
            }
            TransferAction::CopyRight => {
                // Copy from left to right.
                copy_entry(
                    fs,
                    left_path,
                    rel,
                    item.is_dir,
                    fs,
                    right_path,
                    options,
                )
                .await
            }
            TransferAction::DeleteLeft => {
                delete_entry(fs, left_path, rel, item.is_dir).await
            }
            TransferAction::DeleteRight => {
                delete_entry(fs, right_path, rel, item.is_dir).await
            }
            TransferAction::MoveLeft => {
                // Move from right to left.
                move_entry(fs, right_path, rel, fs, left_path).await
            }
            TransferAction::MoveRight => {
                // Move from left to right.
                move_entry(fs, left_path, rel, fs, right_path).await
            }
        },
        // Two distinct provider instances. `copy_node` and `move_node`
        // execute *within* one provider, so cross-boundary copies stream
        // the source content into a freshly created destination entry and
        // cross-boundary moves run as copy + delete. Deletes only ever
        // touch one side and run against the provider addressing that
        // side.
        FsPair::Separate(left_fs, right_fs) => match item.action {
            TransferAction::CopyLeft => {
                // Copy from right to left.
                copy_entry_cross(
                    right_fs,
                    right_path,
                    rel,
                    item.is_dir,
                    left_fs,
                    left_path,
                    options,
                )
                .await
            }
            TransferAction::CopyRight => {
                // Copy from left to right.
                copy_entry_cross(
                    left_fs,
                    left_path,
                    rel,
                    item.is_dir,
                    right_fs,
                    right_path,
                    options,
                )
                .await
            }
            TransferAction::DeleteLeft => {
                delete_entry(left_fs, left_path, rel, item.is_dir).await
            }
            TransferAction::DeleteRight => {
                delete_entry(right_fs, right_path, rel, item.is_dir).await
            }
            TransferAction::MoveLeft => {
                // Move from right to left.
                move_entry_cross(
                    right_fs,
                    right_path,
                    rel,
                    item.is_dir,
                    left_fs,
                    left_path,
                )
                .await
            }
            TransferAction::MoveRight => {
                // Move from left to right.
                move_entry_cross(
                    left_fs,
                    left_path,
                    rel,
                    item.is_dir,
                    right_fs,
                    right_path,
                )
                .await
            }
        },
    }
}

/// The path a transfer item is addressed by, relative to the side roots.
///
/// Both sides of a comparison share the relative layout, so one path
/// addresses the entry on either side. Falls back to the bare entry name for
/// items built without a relative path.
fn item_rel(item: &TransferItem) -> &str {
    if item.rel_path.is_empty() {
        &item.name
    } else {
        &item.rel_path
    }
}

/// Split a relative entry path into its safe, non-empty components.
///
/// Relative paths are `/`-separated (as produced by the scan); the platform
/// separator is accepted as well. Empty segments are dropped. A `.` or `..`
/// segment is rejected with [`FsError::InvalidArgument`] so a hostile or
/// malformed entry can never make `root.join(rel)` climb above the root it is
/// confined to (see [`is_safe_entry_component`]).
fn rel_components(
    rel: &str,
    operation: FsOperation,
) -> Result<Vec<&str>, FsError> {
    rel.split(std::path::is_separator)
        .filter(|c| !c.is_empty())
        .map(|c| {
            if is_safe_entry_component(c) {
                Ok(c)
            } else {
                Err(FsError::InvalidArgument {
                    operation,
                    path: PathBuf::from(rel),
                    message: format!("unsafe path component {c:?}"),
                })
            }
        })
        .collect()
}

/// Validate a symlink target before recreating it on the destination.
///
/// Called for link targets read from non-local providers, which may be
/// attacker-controlled: only relative targets that lexically stay at or
/// below the destination root are accepted. Absolute and prefixed
/// targets dangle on the destination side or name sensitive paths, and
/// `..` components may not climb above the root — the link sits in the
/// directory addressed by `rel`, so its target may escape at most that
/// far.
fn validate_symlink_target(rel: &str, target: &Path) -> Result<(), FsError> {
    let reject = || {
        let target = target.to_path_buf();
        FsError::InvalidArgument {
            operation: FsOperation::CreateSymlink,
            path: target.clone(),
            message: format!(
                "symlink target {target:?} for {rel:?} is absolute or \
                 escapes the destination root",
            ),
        }
    };
    // Directory depth of the link's parent, relative to the side root.
    let mut depth = rel_components(rel, FsOperation::CreateSymlink)?
        .len()
        .saturating_sub(1);
    for comp in target.components() {
        match comp {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => match depth.checked_sub(1) {
                Some(next) => depth = next,
                None => return Err(reject()),
            },
            // Roots (`/`) and Windows drive or UNC prefixes.
            _ => return Err(reject()),
        }
    }
    Ok(())
}

/// Follow a symlink chain on the source side until a non-link node is
/// reached.
///
/// Each hop addresses a distinct node, so a chain that revisits a node
/// cycles and can never terminate: the walk stops with an error instead
/// of resolving forever.
async fn resolve_symlink_chain<N>(
    src_fs: &N,
    link_id: crate::NodeId<u64>,
    link_path: &Path,
) -> Result<crate::NodeId<u64>, FsError>
where
    N: crate::fs::NodeFileSystem<Nid = u64>,
{
    let mut visited = vec![link_id];
    let mut current = link_id;
    loop {
        let next = src_fs.resolve_symlink(current).await?;
        if visited.contains(&next) {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Copy,
                path: link_path.to_path_buf(),
                message: "symlink chain visits a node twice (cycle)"
                    .to_string(),
            });
        }
        if !src_fs.get_node(next)?.kind().is_symlink() {
            return Ok(next);
        }
        visited.push(next);
        current = next;
    }
}

/// Wrap a content stream so that it fails as soon as more than `max_size`
/// bytes would pass through.
///
/// `path` names the source of the content: stream failures are re-wrapped
/// with it (the chunk never reached the destination, so the error must name
/// the source), and the size-limit error is reported against it too. This
/// is the shared backstop for size-capped transfers; providers additionally
/// enforce their own limits at the source where possible.
pub(crate) fn size_limited_stream<S>(
    stream: S,
    max_size: u64,
    path: PathBuf,
) -> stream::Map<S, impl FnMut(S::Item) -> Result<Bytes, FsError> + Send>
where
    S: Stream<Item = Result<Bytes, FsError>> + Send,
{
    let mut transferred: u64 = 0;
    stream.map(move |item| {
        let chunk = item.map_err(|e| FsError::Io {
            operation: FsOperation::Read,
            path: path.clone(),
            message: format!("stream error: {e}"),
        })?;
        transferred += chunk.len() as u64;
        if transferred > max_size {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Copy,
                path: path.clone(),
                message: format!(
                    "transfer exceeds the maximum size of {max_size} bytes"
                ),
            });
        }
        Ok(chunk)
    })
}

/// Stream a source file's content into an already created destination
/// file, across (or within) provider instances.
///
/// The chunks are piped through
/// [`write_stream_node`](crate::fs::WritableFileSystem::write_stream_node)
/// as they arrive, so a transfer never accumulates the whole file in
/// memory. `max_size` bounds the transferred size in bytes: once the
/// stream grows past it, the transfer fails with
/// [`FsError::InvalidArgument`] and the caller removes the partially
/// written destination file.
async fn stream_file_content<S, D>(
    src_fs: &S,
    src_file_id: crate::FileId<u64>,
    src_path: &Path,
    dst_fs: &D,
    dst_file_id: crate::FileId<u64>,
    max_size: u64,
) -> Result<(), FsError>
where
    S: crate::fs::WritableFileSystem<Nid = u64>,
    D: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Ask the provider for one byte past the limit: a source that honors
    // ranges then stops on its own instead of streaming an unbounded file,
    // and the wrapper still reports the exact "exceeds maximum size" error
    // for the byte that crosses the boundary. `u64::MAX` means unbounded.
    let range = (max_size != u64::MAX).then(|| 0..max_size + 1);
    let stream = src_fs.read_stream_node(src_file_id, range).await?;
    let bounded =
        size_limited_stream(stream, max_size, src_path.to_path_buf());

    dst_fs
        .write_stream_node(dst_file_id, Box::pin(bounded))
        .await
}

/// Create the destination file for a copied entry, replacing any entry
/// that already sits at the destination name.
///
/// `create_file` creates exclusively: it never truncates or follows what
/// is already there. Copy semantics are replace, so an existing
/// non-directory destination entry (regular file or symlink) is removed
/// first. Removal addresses the resolved node id, so a planted symlink
/// is unlinked rather than followed, and the exclusive create that
/// follows cannot be redirected by an entry swapped in during the gap.
async fn create_replaced_file<N>(
    dst_fs: &N,
    dst_root: &Path,
    rel: &str,
    dst_dir_id: crate::DirId<u64>,
    name: &std::ffi::OsStr,
) -> Result<crate::FileId<u64>, FsError>
where
    N: crate::fs::WritableFileSystem<Nid = u64>,
{
    let dst_path = dst_root.join(rel);
    if let Ok(dst_node_id) = dst_fs.resolve_path(&dst_path).await {
        let is_dir = dst_fs.get_node(dst_node_id)?.kind().is_directory();
        if is_dir {
            return Err(FsError::WrongKind {
                expected: "file",
                actual: "directory",
            });
        }
        dst_fs.remove_node(dst_node_id).await?;
    }
    dst_fs.create_file(dst_dir_id, name).await
}

/// Transfer a symlink entry with `preserve_links: false`: follow the
/// link's chain on the source side and copy the node it resolves to as
/// an ordinary file or directory, rather than recreating a link. The
/// destination entry is named `link_name` — the link's own name — not
/// the target's.
///
/// `rel`, `src_root` and the side roots are the same as for
/// [`copy_entry`]; `link_id` is the source symlink's node id. A dangling
/// target or a link cycle surfaces as an error, so a failed dereference
/// never leaves an empty destination entry behind. Because dereferencing
/// reads the target through the source provider (never writes through the
/// link on the destination), no destination-side target validation is
/// needed here.
// Mirrors the call context of `copy_entry` and `copy_entry_cross`; the
// destination side needs the directory id, its root, and the entry's
// relative path for the replacement semantics of a file copy.
#[expect(
    clippy::too_many_arguments,
    reason = "carries the full copy context from both copy entry points"
)]
async fn copy_symlink_dereferenced<S, D>(
    src_fs: &S,
    src_root: &Path,
    rel: &str,
    link_id: crate::NodeId<u64>,
    link_name: &std::ffi::OsStr,
    dst_fs: &D,
    dst_dir_id: crate::DirId<u64>,
    dst_root: &Path,
    options: &CopyOptions,
) -> Result<(), FsError>
where
    S: crate::fs::WritableFileSystem<Nid = u64>,
    D: crate::fs::WritableFileSystem<Nid = u64>,
{
    let src_path = src_root.join(rel);
    let target_id = resolve_symlink_chain(src_fs, link_id, &src_path).await?;
    let target = src_fs.get_node(target_id)?;

    if target.kind().is_directory() {
        let new_dir_id = dst_fs.create_dir_node(dst_dir_id, link_name).await?;
        mirror_directory_tree(src_fs, target_id, dst_fs, new_dir_id, options)
            .await
    } else {
        // The link resolves to a file (or special entry): stream its
        // content into a freshly created regular file. On failure, remove
        // the empty destination file so nothing dangles.
        let new_file_id =
            create_replaced_file(dst_fs, dst_root, rel, dst_dir_id, link_name)
                .await?;
        if let Err(e) = stream_file_content(
            src_fs,
            crate::FileId::new(*target_id.get()),
            target.path(),
            dst_fs,
            new_file_id,
            options.max_transfer_size,
        )
        .await
        {
            let _ = dst_fs.remove_node(new_file_id.as_node_id()).await;
            return Err(e);
        }
        Ok(())
    }
}

/// Copy a file or directory from source to destination.
///
/// `rel` is the entry path relative to both side roots; the destination
/// nesting is created on demand (see [`ensure_parent_dir`]).
///
/// Only reached for [`FsPair::Shared`] pairs: `copy_node` and the file
/// streaming path address one provider instance. Cross-boundary copies go
/// through [`copy_entry_cross`] instead.
async fn copy_entry<N>(
    src_fs: &N,
    src_root: &Path,
    rel: &str,
    is_dir: bool,
    dst_fs: &N,
    dst_root: &Path,
    options: &CopyOptions,
) -> Result<(), FsError>
where
    N: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Refuse a relative path that would address a location outside either
    // root before it is joined onto one.
    rel_components(rel, FsOperation::Copy)?;
    let src_path = src_root.join(rel);
    let dst_dir_id = ensure_parent_dir(dst_fs, dst_root, rel).await?;

    // Resolve the source node.
    let src_node_id = src_fs.resolve_path(&src_path).await?;
    let src_node = src_fs.get_node(src_node_id)?;

    if is_dir {
        // Copy directory; `copy_node` honors the preservation options for
        // the whole tree.
        src_fs.copy_node(src_node_id, dst_dir_id, options).await?;
    } else if let NodeKind::Symlink { target } = src_node.kind() {
        if options.preserve_links {
            // A symlink transfers as a link: recreate it on the
            // destination side with its raw target verbatim. Streaming
            // through the link would either duplicate the target's
            // content or (for a dangling or directory target) fail with
            // a confusing error. Targets read from a non-local provider
            // are untrusted input, though: only link targets that stay
            // inside the destination root are recreated.
            //
            // The streamed-file and symlink paths ignore `options`:
            // single files stream into a freshly created entry, and the
            // provider API has no metadata setter to apply modes or
            // timestamps afterwards.
            if !src_fs.is_local() {
                validate_symlink_target(rel, target.path())?;
            }
            dst_fs
                .create_symlink(dst_dir_id, src_node.name(), target.path())
                .await?;
        } else {
            // Links are not preserved: transfer the target's content
            // under the link's name (see `copy_symlink_dereferenced`).
            copy_symlink_dereferenced(
                src_fs,
                src_root,
                rel,
                src_node_id,
                src_node.name(),
                dst_fs,
                dst_dir_id,
                dst_root,
                options,
            )
            .await?;
        }
    } else {
        // Copy file: (re)create destination file, then stream content.
        let dst_name = src_node.name();
        let new_file_id =
            create_replaced_file(dst_fs, dst_root, rel, dst_dir_id, dst_name)
                .await?;

        // Stream content from source to destination. On a source read
        // failure, remove the freshly created (still empty) destination
        // file again so the failure does not leave a zero-byte entry
        // behind.
        if let Err(e) = stream_file_content(
            src_fs,
            crate::FileId::new(*src_node_id.get()),
            src_node.path(),
            dst_fs,
            new_file_id,
            options.max_transfer_size,
        )
        .await
        {
            let _ = dst_fs.remove_node(new_file_id.as_node_id()).await;
            return Err(e);
        }
    }

    Ok(())
}

/// Delete a file or directory addressed by `rel` under `root`.
async fn delete_entry<N>(
    fs: &N,
    root: &Path,
    rel: &str,
    _is_dir: bool,
) -> Result<(), FsError>
where
    N: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Refuse a relative path that would delete outside the root.
    rel_components(rel, FsOperation::Remove)?;
    let path = root.join(rel);
    let node_id = fs.resolve_path(&path).await?;
    fs.remove_all_node(node_id).await
}

/// Move a file or directory to a new location.
///
/// `rel` addresses the entry relative to both side roots; the destination
/// nesting is created on demand (see [`ensure_parent_dir`]).
async fn move_entry<N>(
    src_fs: &N,
    src_root: &Path,
    rel: &str,
    dst_fs: &N,
    dst_root: &Path,
) -> Result<(), FsError>
where
    N: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Refuse a relative path that would address a location outside either
    // root before it is joined onto one.
    rel_components(rel, FsOperation::Move)?;
    let src_path = src_root.join(rel);
    let src_node_id = src_fs.resolve_path(&src_path).await?;

    let dst_dir_id = ensure_parent_dir(dst_fs, dst_root, rel).await?;

    src_fs.move_node(src_node_id, dst_dir_id).await?;

    Ok(())
}

/// Copy a file or directory across two distinct provider instances.
///
/// `copy_node` executes *within* the provider it is called on, so the
/// destination entry is created on the destination side and the source
/// content is streamed (files) or mirrored recursively (directories)
/// across the boundary. A symlink addressed directly by `rel` follows
/// the `preserve_links` policy of [`CopyOptions`]: preserved links are
/// recreated verbatim (validated when the source is non-local), and
/// non-preserved links are dereferenced and transferred as their
/// target's content. Symlinks *nested* inside a transferred directory
/// are skipped by [`mirror_directory_tree`]: their targets are
/// provider-local and would dangle on the destination side.
async fn copy_entry_cross<S, D>(
    src_fs: &S,
    src_root: &Path,
    rel: &str,
    is_dir: bool,
    dst_fs: &D,
    dst_root: &Path,
    options: &CopyOptions,
) -> Result<(), FsError>
where
    S: crate::fs::WritableFileSystem<Nid = u64>,
    D: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Refuse a relative path that would address a location outside either
    // root before it is joined onto one.
    rel_components(rel, FsOperation::Copy)?;
    let dst_dir_id = ensure_parent_dir(dst_fs, dst_root, rel).await?;

    // Resolve the source node.
    let src_path = src_root.join(rel);
    let src_node_id = src_fs.resolve_path(&src_path).await?;
    let src_node = src_fs.get_node(src_node_id)?;

    if is_dir {
        // Create the top-level directory on the destination side, then
        // mirror its contents into it.
        let new_dir_id =
            dst_fs.create_dir_node(dst_dir_id, src_node.name()).await?;
        mirror_directory_tree(
            src_fs,
            src_node_id,
            dst_fs,
            new_dir_id,
            options,
        )
        .await?;
    } else if let NodeKind::Symlink { target } = src_node.kind() {
        if options.preserve_links {
            // Transfer the symlink as a link (see `copy_entry`).
            // Creating a destination file first would leave it empty
            // when reading a dangling or directory link target fails.
            // Targets from a non-local provider are validated so an
            // untrusted tree cannot plant a link that names a sensitive
            // destination-side path.
            if !src_fs.is_local() {
                validate_symlink_target(rel, target.path())?;
            }
            dst_fs
                .create_symlink(dst_dir_id, src_node.name(), target.path())
                .await?;
        } else {
            copy_symlink_dereferenced(
                src_fs,
                src_root,
                rel,
                src_node_id,
                src_node.name(),
                dst_fs,
                dst_dir_id,
                dst_root,
                options,
            )
            .await?;
        }
    } else {
        let new_file_id = create_replaced_file(
            dst_fs,
            dst_root,
            rel,
            dst_dir_id,
            src_node.name(),
        )
        .await?;
        if let Err(e) = stream_file_content(
            src_fs,
            crate::FileId::new(*src_node_id.get()),
            src_node.path(),
            dst_fs,
            new_file_id,
            options.max_transfer_size,
        )
        .await
        {
            // Do not leave the still-empty destination file behind when
            // the source read fails.
            let _ = dst_fs.remove_node(new_file_id.as_node_id()).await;
            return Err(e);
        }
    }

    Ok(())
}

/// Mirror the contents of a source directory into an already created
/// destination directory on another provider instance.
///
/// `options` is threaded through for symmetry with [`copy_entry`]; none of
/// the preservation options apply across a provider boundary: content is
/// streamed into freshly created destination entries, and the destination
/// provider API has no metadata setter to apply modes or timestamps
/// afterwards.
fn mirror_directory_tree<'a, S, D>(
    src_fs: &'a S,
    src_dir_id: crate::NodeId<u64>,
    dst_fs: &'a D,
    dst_dir_id: crate::DirId<u64>,
    options: &'a CopyOptions,
) -> BoxFuture<'a, Result<(), FsError>>
where
    S: crate::fs::WritableFileSystem<Nid = u64>,
    D: crate::fs::WritableFileSystem<Nid = u64>,
{
    Box::pin(async move {
        // Populate the source directory's children, then walk them.
        src_fs
            .read_dir_node(crate::DirId::new(*src_dir_id.get()))
            .await?;
        let src_dir = src_fs.get_node(src_dir_id)?;

        for child_name in src_dir.kind().children().into_iter().flatten() {
            let child_id = src_fs
                .resolve_path(&src_dir.path().join(child_name))
                .await?;
            let child = src_fs.get_node(child_id)?;

            if child.kind().is_directory() {
                let new_dir_id =
                    dst_fs.create_dir_node(dst_dir_id, child.name()).await?;
                mirror_directory_tree(
                    src_fs, child_id, dst_fs, new_dir_id, options,
                )
                .await?;
            } else if child.kind().is_file() {
                let new_file_id =
                    dst_fs.create_file(dst_dir_id, child.name()).await?;
                stream_file_content(
                    src_fs,
                    crate::FileId::new(*child_id.get()),
                    child.path(),
                    dst_fs,
                    new_file_id,
                    options.max_transfer_size,
                )
                .await?;
            }
            // Symlinks and other special entries are skipped: their
            // targets are provider-local and would dangle on the
            // destination side.
        }

        Ok(())
    })
}

/// Move a file or directory across two distinct provider instances.
///
/// Implemented as copy + delete: there is no atomic cross-provider move,
/// so if the copy succeeds but the delete fails, the entry exists on both
/// sides (no data loss, but a duplicate to clean up).
async fn move_entry_cross<S, D>(
    src_fs: &S,
    src_root: &Path,
    rel: &str,
    is_dir: bool,
    dst_fs: &D,
    dst_root: &Path,
) -> Result<(), FsError>
where
    S: crate::fs::WritableFileSystem<Nid = u64>,
    D: crate::fs::WritableFileSystem<Nid = u64>,
{
    // Moves are not `cp` operations, so the copy options do not apply to
    // their intermediate copy; the default mirrors the long-standing
    // move behavior.
    copy_entry_cross(
        src_fs,
        src_root,
        rel,
        is_dir,
        dst_fs,
        dst_root,
        &CopyOptions::default(),
    )
    .await?;
    delete_entry(src_fs, src_root, rel, is_dir).await
}

/// Resolve the destination directory that will hold the entry addressed by
/// `rel` under `root`, creating missing intermediate directories.
///
/// The last component of `rel` names the entry itself and is *not* created
/// here; the caller copies or moves the node into the returned directory,
/// keeping its name. A target side that does not know the nesting yet gets
/// the whole ancestor chain created (e.g. `def/ghi` for `def/ghi/b.txt`).
async fn ensure_parent_dir<N>(
    fs: &N,
    root: &Path,
    rel: &str,
) -> Result<crate::DirId<u64>, FsError>
where
    N: crate::fs::WritableFileSystem<Nid = u64>,
{
    let root_id = fs.resolve_path(root).await?;
    let root_node = fs.get_node(root_id)?;
    if !root_node.kind().is_directory() {
        return Err(FsError::WrongKind {
            expected: "directory",
            actual: "file",
        });
    }

    let mut path = root.to_path_buf();
    let mut parent = crate::DirId::new(*root_id.get());
    let comps = rel_components(rel, FsOperation::CreateDir)?;
    for name in &comps[..comps.len().saturating_sub(1)] {
        path.push(name);
        parent = match fs.resolve_path(&path).await {
            Ok(id) => {
                let node = fs.get_node(id)?;
                if !node.kind().is_directory() {
                    return Err(FsError::WrongKind {
                        expected: "directory",
                        actual: "file",
                    });
                }
                crate::DirId::new(*id.get())
            }
            // The target side does not know this nesting level yet.
            Err(FsError::NotFound { .. }) => {
                fs.create_dir_node(parent, std::ffi::OsStr::new(name))
                    .await?
            }
            Err(e) => return Err(e),
        };
    }

    Ok(parent)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{
        env, ffi::OsStr, ops::Range, path::PathBuf, pin::Pin, process,
        sync::Mutex,
    };

    use async_trait::async_trait;
    use bytes::Bytes;
    use futures::Stream;

    use super::*;
    use crate::{
        CompareConfig, DirEntry, DirEntryStatus, EntryInfo, LocalFs, MockFs,
        Provider, ZipFs,
        compare::compare_directories_node,
        error::Result,
        file::FsFile,
        fs::{NodeFileSystem, OpenMode, WritableFileSystem},
        hash::ContentCache,
        identity::{DirId, FileId, FileSystemId, NodeId},
        meta::Metadata,
        node::Node,
    };

    /// Read a file's content from a `MockFs` tree.
    async fn mock_content(fs: &MockFs, path: &str) -> Vec<u8> {
        fs.read_path(Path::new(path), None).await.unwrap().to_vec()
    }

    fn make_test_dirs() -> (PathBuf, PathBuf) {
        let base =
            env::temp_dir().join(format!("cocomo_transfer_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        // Left-only file.
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        fs_err::write(left.join("left_only.txt"), "only on left").unwrap();

        // Right-only file.
        fs_err::write(right.join("right_only.txt"), "only on right").unwrap();

        // Same file.
        fs_err::write(left.join("same.txt"), "identical").unwrap();
        fs_err::write(right.join("same.txt"), "identical").unwrap();

        (left, right)
    }

    fn make_nested_dirs() -> (PathBuf, PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_nested_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        fs_err::create_dir_all(left.join("subdir")).unwrap();
        fs_err::create_dir_all(right.join("subdir")).unwrap();
        fs_err::write(left.join("file.txt"), "content").unwrap();
        fs_err::write(left.join("subdir/nested.txt"), "nested").unwrap();

        (left, right)
    }

    #[test]
    fn transfer_action_labels() {
        // Labels name the data flow; the variant names the destination.
        assert_eq!(TransferAction::CopyLeft.label(), "copy right → left");
        assert_eq!(TransferAction::DeleteRight.label(), "delete right");
        assert_eq!(TransferAction::MoveLeft.label(), "move right → left");
    }

    #[test]
    fn transfer_action_applicable_statuses() {
        assert!(
            TransferAction::CopyLeft
                .applicable_statuses()
                .intersects(DirEntryStatus::RightOrphan)
        );
        assert!(
            TransferAction::CopyRight
                .applicable_statuses()
                .intersects(DirEntryStatus::LeftOrphan)
        );
        assert!(
            TransferAction::DeleteLeft
                .applicable_statuses()
                .intersects(DirEntryStatus::LeftOrphan)
        );
        assert!(
            TransferAction::DeleteRight
                .applicable_statuses()
                .intersects(DirEntryStatus::RightOrphan)
        );
        // An aggregated directory bitmap matches through any of its bits;
        // the collection walk expands such dirs into per-child items.
        assert!(
            TransferAction::CopyRight.applicable_statuses().intersects(
                DirEntryStatus::Equal | DirEntryStatus::LeftOrphan
            )
        );
        // Equal and newer-side bits never match a one-sided action.
        assert!(
            TransferAction::CopyRight
                .applicable_statuses()
                .intersection(
                    DirEntryStatus::EQUAL | DirEntryStatus::DIFFERENT
                )
                .is_empty()
        );
    }

    #[test]
    fn transfer_result_default() {
        let result = TransferResult::default();
        assert!(result.is_ok());
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.failed, 0);
    }

    #[test]
    fn transfer_result_merge() {
        let mut result = TransferResult {
            succeeded: 2,
            failed: 1,
            errors: vec![TransferFailure {
                action: TransferAction::CopyRight,
                path: "gone.txt".into(),
                error: FsError::StaleNode,
            }],
        };
        let other = TransferResult {
            succeeded: 3,
            failed: 0,
            errors: vec![],
        };
        result.merge(other);
        assert_eq!(result.succeeded, 5);
        assert_eq!(result.failed, 1);
        assert_eq!(result.errors.len(), 1);
    }

    #[test]
    fn plan_transfers_copy_left() {
        // Build a comparison with right-only entries.
        let comparison = DirComparison {
            entries: vec![
                DirEntry {
                    name: "right_file.txt".to_string(),
                    status: DirEntryStatus::RightOrphan,
                    left: None,
                    right: Some(EntryInfo {
                        name: "right_file.txt".to_string(),
                        path: "/right/right_file.txt".to_string(),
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

        let items = plan_transfers(&comparison, TransferAction::CopyLeft);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "right_file.txt");
        assert!(!items[0].is_dir);
    }

    #[test]
    fn plan_transfers_delete_left() {
        let comparison = DirComparison {
            entries: vec![DirEntry {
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
            }],
            ..Default::default()
        };

        let items = plan_transfers(&comparison, TransferAction::DeleteLeft);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "left_only.txt");
    }

    #[test]
    fn plan_transfers_skips_name_conflicts() {
        // Both halves of a file-vs-directory clash carry the flag, so no
        // action may collect them.
        let clash = |name: &str, is_left: bool, is_dir: bool| DirEntry {
            name: name.to_string(),
            status: if is_left {
                DirEntryStatus::LeftOrphan
            } else {
                DirEntryStatus::RightOrphan
            },
            left: is_left.then(|| EntryInfo {
                name: name.to_string(),
                path: format!("/left/{name}"),
                size: 10,
                modified: "2026-01-01T00:00:00Z".to_string(),
                is_dir,
                is_symlink: false,
                hash: None,
            }),
            right: (!is_left).then(|| EntryInfo {
                name: name.to_string(),
                path: format!("/right/{name}"),
                size: 10,
                modified: "2026-01-01T00:00:00Z".to_string(),
                is_dir,
                is_symlink: false,
                hash: None,
            }),
            center: None,
            sub_entries: None,
            name_conflict: true,
        };
        let comparison = DirComparison {
            entries: vec![
                clash("notes", true, false),
                clash("notes", false, true),
            ],
            ..Default::default()
        };

        for action in [
            TransferAction::CopyLeft,
            TransferAction::CopyRight,
            TransferAction::DeleteLeft,
            TransferAction::DeleteRight,
        ] {
            assert!(
                plan_transfers(&comparison, action).is_empty(),
                "{action:?} must not transfer a name conflict"
            );
        }
    }

    #[test]
    fn plan_transfers_recursive() {
        let sub_comparison = Arc::new(DirComparison {
            entries: vec![DirEntry {
                name: "nested.txt".to_string(),
                status: DirEntryStatus::LeftOrphan,
                left: Some(EntryInfo {
                    name: "nested.txt".to_string(),
                    path: "/left/sub/nested.txt".to_string(),
                    size: 5,
                    modified: "2026-01-01T00:00:00Z".to_string(),
                    is_dir: false,
                    is_symlink: false,
                    hash: None,
                }),
                right: None,
                center: None,
                sub_entries: None,
                name_conflict: false,
            }],
            ..Default::default()
        });

        let comparison = DirComparison {
            entries: vec![
                DirEntry {
                    name: "left.txt".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(EntryInfo {
                        name: "left.txt".to_string(),
                        path: "/left/left.txt".to_string(),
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
                    name: "sub".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(EntryInfo {
                        name: "sub".to_string(),
                        path: "/left/sub".to_string(),
                        size: 0,
                        modified: "2026-01-01T00:00:00Z".to_string(),
                        is_dir: true,
                        is_symlink: false,
                        hash: None,
                    }),
                    right: None,
                    center: None,
                    sub_entries: Some(sub_comparison),
                    name_conflict: false,
                },
            ],
            ..Default::default()
        };

        let items = plan_transfers(&comparison, TransferAction::DeleteLeft);
        // Should find the top-level entry and the nested entry.
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "left.txt");
        assert_eq!(items[1].name, "nested.txt");
    }

    #[tokio::test]
    async fn execute_copy_right() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");

        // left_only.txt exists only on left; CopyRight should copy it to
        // right.
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "left_only.txt".to_string(),
            false,
            "left_only.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // Verify the file was copied.
        assert!(right.join("left_only.txt").exists());

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_copy_right_nested_creates_target_dirs() {
        // The reported failure: a deeply nested selection whose target-side
        // directories do not exist yet.
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_deep_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("abc");
        let right = base.join("xyz");
        fs_err::create_dir_all(left.join("def/ghi")).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        fs_err::write(left.join("def/ghi/b.txt"), "nested payload").unwrap();

        let fs = LocalFs::new("test");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "b.txt".to_string(),
            false,
            "def/ghi/b.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // The full relative path was mirrored onto the target side.
        assert_eq!(
            fs_err::read_to_string(right.join("def/ghi/b.txt")).unwrap(),
            "nested payload"
        );
        // The source is untouched by a copy.
        assert!(left.join("def/ghi/b.txt").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn execute_move_right_nested_creates_target_dirs() {
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_deep_mv_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("abc");
        let right = base.join("xyz");
        fs_err::create_dir_all(left.join("def/ghi")).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        fs_err::write(left.join("def/ghi/b.txt"), "payload").unwrap();

        let fs = LocalFs::new("test");
        let items = vec![TransferItem::new(
            TransferAction::MoveRight,
            "b.txt".to_string(),
            false,
            "def/ghi/b.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        assert_eq!(
            fs_err::read_to_string(right.join("def/ghi/b.txt")).unwrap(),
            "payload"
        );
        assert!(!left.join("def/ghi/b.txt").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn execute_copy_right_nested_directory() {
        // A nested *directory* transfer creates the ancestors of the entry
        // itself but keeps the entry's own name as the leaf.
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_deepdir_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("abc");
        let right = base.join("xyz");
        fs_err::create_dir_all(left.join("def/ghi")).unwrap();
        fs_err::write(left.join("def/ghi/c.txt"), "charlie").unwrap();
        fs_err::create_dir_all(&right).unwrap();

        let fs = LocalFs::new("test");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "ghi".to_string(),
            true,
            "def/ghi".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        assert_eq!(
            fs_err::read_to_string(right.join("def/ghi/c.txt")).unwrap(),
            "charlie"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn execute_copy_right_beyond_one_chunk() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");

        // Content larger than the stream chunk size, so the copy streams
        // several chunks into the destination.
        let content = vec![0xA5u8; 100 * 1024];
        fs_err::write(left.join("big.bin"), &content).unwrap();

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "big.bin".to_string(),
            false,
            "big.bin".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // The destination must hold the full source content, not just the
        // last chunk.
        assert_eq!(fs_err::read(right.join("big.bin")).unwrap(), content);

        // The cached node metadata the comparison displays must show the
        // copied size, not the zero bytes of the freshly created file.
        let right_id = fs.resolve_path(&right.join("big.bin")).await.unwrap();
        assert_eq!(
            fs.node_metadata(right_id).unwrap().size,
            content.len() as u64
        );

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_delete_left() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");

        let items = vec![TransferItem::new(
            TransferAction::DeleteLeft,
            "left_only.txt".to_string(),
            false,
            "left_only.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // Verify the file was deleted.
        assert!(!left.join("left_only.txt").exists());

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_delete_left_nested() {
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_deepdel_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("left");
        fs_err::create_dir_all(left.join("def/ghi")).unwrap();
        fs_err::write(left.join("def/ghi/b.txt"), "payload").unwrap();

        let fs = LocalFs::new("test");
        let items = vec![TransferItem::new(
            TransferAction::DeleteLeft,
            "b.txt".to_string(),
            false,
            "def/ghi/b.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &left,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(result.is_ok(), "delete should succeed: {:?}", result.errors);
        assert!(!left.join("def/ghi/b.txt").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn execute_copy_directory() {
        let (left, right) = make_nested_dirs();
        let fs = LocalFs::new("test");

        // Copy subdir from left to right.
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "subdir".to_string(),
            true,
            "subdir".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // Verify the directory was copied.
        assert!(right.join("subdir").is_dir());
        assert!(right.join("subdir/nested.txt").exists());

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_transfer_nonexistent_fails() {
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_fail_{}", process::id()));
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");

        let items = vec![TransferItem::new(
            TransferAction::DeleteLeft,
            "nonexistent.txt".to_string(),
            false,
            "nonexistent.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &base,
            &base,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(!result.is_ok());
        assert_eq!(result.failed, 1);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn execute_rejects_parent_dir_relative_path() {
        // A relative entry path that climbs above the side root must be
        // refused before any join, so a crafted archive (or a malicious
        // plan) can never make a transfer escape its destination root.
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_escape_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();

        let fs = LocalFs::new("test");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "escape.txt".to_string(),
            false,
            "../escape.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;

        assert_eq!(result.failed, 1);
        assert!(matches!(
            result.errors[0].error,
            FsError::InvalidArgument { .. }
        ));
        // Nothing was written outside the destination root.
        assert!(!base.join("escape.txt").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn plan_and_execute_from_comparison() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");
        let cache = ContentCache::default_config();
        let config = CompareConfig::full();

        // Compare the directories.
        let comparison = compare_directories_node(
            &fs,
            &left,
            &right,
            &config,
            Some(&cache),
            None,
        )
        .await
        .unwrap();

        // Plan: copy all right-only files to left.
        let items = plan_transfers(&comparison, TransferAction::CopyLeft);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "right_only.txt");

        // Execute.
        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );

        // Verify: right_only.txt now exists on left.
        assert!(left.join("right_only.txt").exists());

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn copy_replaces_existing_destination_file() {
        let (left, right) = make_test_dirs();
        fs_err::write(left.join("differs.txt"), "left version").unwrap();
        fs_err::write(right.join("differs.txt"), "stale").unwrap();

        let fs = LocalFs::new("test");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "differs.txt".to_string(),
            false,
            String::new(),
        )];
        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(
            result.is_ok(),
            "copy onto an existing destination must replace it: {:?}",
            result.errors
        );
        assert_eq!(
            fs_err::read_to_string(right.join("differs.txt")).unwrap(),
            "left version"
        );

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_does_not_write_through_symlink_at_destination() {
        let (left, right) = make_test_dirs();
        fs_err::write(left.join("data.txt"), "new content").unwrap();
        // A symlink planted at the destination name pointing outside the
        // destination tree (the issue's attack scenario).
        let victim = left.parent().unwrap().join("victim.txt");
        fs_err::write(&victim, "do not touch").unwrap();
        std::os::unix::fs::symlink(&victim, right.join("data.txt")).unwrap();

        let fs = LocalFs::new("test");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "data.txt".to_string(),
            false,
            String::new(),
        )];
        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(
            result.is_ok(),
            "copy must not fail by following the link: {:?}",
            result.errors
        );
        // The link was unlinked and replaced by the copied file; the
        // target outside the destination tree is untouched.
        let dst = right.join("data.txt");
        assert!(
            !fs_err::symlink_metadata(&dst)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs_err::read_to_string(&dst).unwrap(), "new content");
        assert_eq!(fs_err::read_to_string(&victim).unwrap(), "do not touch");

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_separate_pair_copy_succeeds() {
        let (left, right) = make_test_dirs();
        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");

        // CopyRight reads from the left and writes to the right side;
        // across two distinct providers the content is streamed into a
        // freshly created destination file.
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "left_only.txt".to_string(),
            false,
            "left_only.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::Separate(&left_fs, &right_fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // The file was copied across the boundary with its content.
        assert!(right.join("left_only.txt").exists());
        assert_eq!(
            fs_err::read_to_string(right.join("left_only.txt")).unwrap(),
            "only on left"
        );

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_separate_pair_delete_succeeds() {
        let (left, right) = make_test_dirs();
        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");

        // DeleteLeft only ever touches the left side, so it runs
        // against the left provider even for a separate pair.
        let items = vec![TransferItem::new(
            TransferAction::DeleteLeft,
            "left_only.txt".to_string(),
            false,
            "left_only.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::Separate(&left_fs, &right_fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(result.is_ok(), "delete should succeed: {:?}", result.errors);
        assert!(!left.join("left_only.txt").exists());

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_separate_pair_copy_directory_cross() {
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_dir("/src/tree")
            .with_file("/src/tree/a.txt", "alpha")
            .with_dir("/src/tree/sub")
            .with_file("/src/tree/sub/b.txt", "bravo");
        let dst = MockFs::new("dst").with_dir("/dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "tree".to_string(),
            true,
            "tree".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // The directory tree was mirrored across the boundary.
        assert_eq!(mock_content(&dst, "/dst/tree/a.txt").await, b"alpha");
        assert_eq!(mock_content(&dst, "/dst/tree/sub/b.txt").await, b"bravo");
    }

    #[tokio::test]
    async fn execute_separate_pair_copy_nested_creates_target_dirs() {
        // Cross-boundary variant: the destination side lacks the whole
        // nesting of the transferred entry.
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/def/ghi/b.txt", "bravo");
        let dst = MockFs::new("dst").with_dir("/dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "b.txt".to_string(),
            false,
            "def/ghi/b.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        assert_eq!(mock_content(&dst, "/dst/def/ghi/b.txt").await, b"bravo");
    }

    #[tokio::test]
    async fn execute_separate_pair_move_cross() {
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/moved.txt", "payload");
        let dst = MockFs::new("dst").with_dir("/dst");

        let items = vec![TransferItem::new(
            TransferAction::MoveRight,
            "moved.txt".to_string(),
            false,
            "moved.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // The entry was copied across and removed from the source side.
        assert_eq!(mock_content(&dst, "/dst/moved.txt").await, b"payload");
        assert!(
            src.read_path(Path::new("/src/moved.txt"), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn execute_separate_pair_copy_stream_error() {
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/broken.txt", "payload")
            .with_stream_error(
                "/src/broken.txt",
                FsError::Io {
                    operation: FsOperation::Read,
                    path: "/src/broken.txt".into(),
                    message: "injected read failure".to_owned(),
                },
            );
        let dst = MockFs::new("dst").with_dir("/dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "broken.txt".to_string(),
            false,
            "broken.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        assert_eq!(result.failed, 1);
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.to_string().contains("stream error")),
            "expected a stream error: {:?}",
            result.errors
        );
    }

    #[tokio::test]
    async fn execute_separate_pair_copy_stream_error_leaves_no_empty_file() {
        // The destination file is created before the source is read; a
        // failing source read must remove it again instead of leaving a
        // zero-byte entry behind.
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/broken.txt", "payload")
            .with_stream_error(
                "/src/broken.txt",
                FsError::Io {
                    operation: FsOperation::Read,
                    path: "/src/broken.txt".into(),
                    message: "injected read failure".to_owned(),
                },
            );
        let dst = MockFs::new("dst").with_dir("/dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "broken.txt".to_string(),
            false,
            "broken.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        assert_eq!(result.failed, 1);
        assert!(
            dst.read_path(Path::new("/dst/broken.txt"), None)
                .await
                .is_err(),
            "a failed copy must not leave an empty destination file"
        );
    }

    /// A symlink transfers as a link (not as the target's content, and not
    /// as an empty file): the raw target is recreated verbatim on the
    /// destination side.
    #[cfg(unix)]
    #[tokio::test]
    async fn execute_separate_pair_copy_symlink_transfers_link() {
        let (left, right) = make_test_dirs();
        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");

        // A relative link to a sibling and a dangling link alike transfer
        // as links; streaming the target's content (or failing on a
        // dangling link) would be wrong for a cross-filesystem copy.
        std::os::unix::fs::symlink("same.txt", left.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere.txt", left.join("dangling"))
            .unwrap();

        let items = vec![
            TransferItem::new(
                TransferAction::CopyRight,
                "link".to_string(),
                false,
                "link".to_string(),
            ),
            TransferItem::new(
                TransferAction::CopyRight,
                "dangling".to_string(),
                false,
                "dangling".to_string(),
            ),
        ];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::Separate(&left_fs, &right_fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "symlink copy should succeed: {:?}",
            result.errors
        );
        assert!(
            fs_err::symlink_metadata(right.join("link"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "destination should be a symlink"
        );
        assert_eq!(
            fs_err::read_link(right.join("link")).unwrap(),
            PathBuf::from("same.txt")
        );
        assert_eq!(
            fs_err::read_link(right.join("dangling")).unwrap(),
            PathBuf::from("nowhere.txt")
        );

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn execute_separate_pair_copy_dir_walk_error() {
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_dir("/src/tree")
            .with_file("/src/tree/blocked.txt", "bravo")
            .with_error(
                "/src/tree/blocked.txt",
                FsError::permission_denied(
                    FsOperation::Read,
                    "/src/tree/blocked.txt",
                ),
            )
            .with_file("/src/tree/ok.txt", "alpha");
        let dst = MockFs::new("dst").with_dir("/dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "tree".to_string(),
            true,
            "tree".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        // The walk fails on the injected child, so the whole directory
        // copy is collected as one error.
        assert_eq!(result.failed, 1);
    }

    #[tokio::test]
    async fn execute_separate_pair_move_copy_failure_keeps_source() {
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/moved.txt", "payload");
        // The destination refuses the creation, so the copy fails before
        // the delete can run.
        let dst = MockFs::new("dst").with_dir("/dst").with_error(
            "/dst/moved.txt",
            FsError::permission_denied(
                FsOperation::CreateFile,
                "/dst/moved.txt",
            ),
        );

        let items = vec![TransferItem::new(
            TransferAction::MoveRight,
            "moved.txt".to_string(),
            false,
            "moved.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        assert_eq!(result.failed, 1);
        // The source entry must survive a failed cross-boundary move.
        assert_eq!(mock_content(&src, "/src/moved.txt").await, b"payload");
    }

    #[tokio::test]
    async fn execute_separate_pair_mockfs_to_localfs() {
        let base = env::temp_dir()
            .join(format!("cocomo_transfer_hetero_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let dst_root = base.join("dst");
        fs_err::create_dir_all(&dst_root).unwrap();

        // Heterogeneous pair: the source side is a `MockFs` tree, the
        // destination side a real `LocalFs`.
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/hetero.txt", "cross backend");
        let dst_fs = LocalFs::new("dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "hetero.txt".to_string(),
            false,
            "hetero.txt".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            &dst_root,
            FsPair::Separate(&src, &dst_fs),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        assert_eq!(
            fs_err::read_to_string(dst_root.join("hetero.txt")).unwrap(),
            "cross backend"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// Copying a directory with `preserve_mode` carries the mode bits
    /// into the mirrored tree, and the default `preserve_timestamps`
    /// restores the source mtime; turning `preserve_timestamps` off
    /// leaves the destination freshly timed.
    #[cfg(unix)]
    #[tokio::test]
    async fn execute_copy_dir_honors_copy_options() {
        use std::{
            os::unix::fs::PermissionsExt,
            time::{Duration, UNIX_EPOCH},
        };

        let base = env::temp_dir()
            .join(format!("cocomo_xfer_opts_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);

        // One left-only directory with one unusual-mode file: the copy
        // goes through `copy_node`, so the options apply to the tree.
        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(left.join("sub")).unwrap();
        fs_err::create_dir_all(&right).unwrap();

        let src_file = left.join("sub/f.txt");
        fs_err::write(&src_file, "content").unwrap();
        std::fs::set_permissions(
            &src_file,
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::open(&src_file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        let fs = LocalFs::new("xfer-opts");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "sub".to_string(),
            true,
            "sub".to_string(),
        )];

        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::shared(&fs),
            &CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            },
        )
        .await;
        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );

        let dst_meta = fs_err::metadata(right.join("sub/f.txt")).unwrap();
        assert_eq!(
            dst_meta.permissions().mode() & 0o777,
            0o640,
            "the source file mode is carried over"
        );
        assert_eq!(
            dst_meta.modified().unwrap(),
            old,
            "the default timestamp preservation carries the mtime over"
        );

        // Without timestamp preservation the copy is stamped with the
        // time of the transfer instead of the source's old time.
        let right2 = base.join("right2");
        fs_err::create_dir_all(&right2).unwrap();
        let result = execute_transfers(
            &items,
            &left,
            &right2,
            FsPair::shared(&fs),
            &CopyOptions {
                preserve_timestamps: false,
                ..CopyOptions::default()
            },
        )
        .await;
        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        assert_ne!(
            fs_err::metadata(right2.join("sub/f.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            old,
            "the destination is freshly timed when timestamps are not \
             preserved"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    // -----------------------------------------------------------------------
    // Symlink transfer policy tests
    // -----------------------------------------------------------------------

    /// A `MockFs` source rooted at `/src` with one planted symlink.
    /// `MockFs` is never local, so transfers from it treat link targets
    /// as untrusted input.
    async fn mockfs_src_with_link(name: &str, target: &Path) -> MockFs {
        let src = MockFs::new("src").with_dir("/src");
        let dir_id = src.resolve_path(Path::new("/src")).await.unwrap();
        src.create_symlink(
            DirId::new(*dir_id.get()),
            OsStr::new(name),
            target,
        )
        .await
        .unwrap();
        src
    }

    fn link_policy_dirs(key: &str) -> (PathBuf, PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_xfer_links_{key}_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        (left, right)
    }

    /// With `preserve_links: false` a symlink entry transfers as its
    /// target's content, not as a link.
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_preserve_links_false_transfers_target_content() {
        let (left, right) = link_policy_dirs("content");
        fs_err::write(left.join("target.txt"), "linked content").unwrap();
        std::os::unix::fs::symlink("target.txt", left.join("link.txt"))
            .unwrap();

        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "link.txt".to_string(),
            false,
            "link.txt".to_string(),
        )];
        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::Separate(&left_fs, &right_fs),
            &CopyOptions {
                preserve_links: false,
                ..CopyOptions::default()
            },
        )
        .await;
        assert!(
            result.is_ok(),
            "deref copy should succeed: {:?}",
            result.errors
        );

        let dst = right.join("link.txt");
        assert!(
            !fs_err::symlink_metadata(&dst)
                .unwrap()
                .file_type()
                .is_symlink(),
            "destination must be a regular file, not a recreated link"
        );
        assert_eq!(fs_err::read_to_string(&dst).unwrap(), "linked content");

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    /// With `preserve_links: false` a symlink to a directory transfers
    /// as a mirrored copy of the target tree, under the link's name.
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_preserve_links_false_mirrors_target_directory() {
        let (left, right) = link_policy_dirs("dirmirror");
        fs_err::create_dir(left.join("tree")).unwrap();
        fs_err::write(left.join("tree/a.txt"), "alpha").unwrap();
        std::os::unix::fs::symlink("tree", left.join("dirlink")).unwrap();

        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "dirlink".to_string(),
            false,
            "dirlink".to_string(),
        )];
        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::Separate(&left_fs, &right_fs),
            &CopyOptions {
                preserve_links: false,
                ..CopyOptions::default()
            },
        )
        .await;
        assert!(
            result.is_ok(),
            "deref dir copy should succeed: {:?}",
            result.errors
        );

        let dst = right.join("dirlink");
        assert!(
            !fs_err::symlink_metadata(&dst)
                .unwrap()
                .file_type()
                .is_symlink(),
            "destination must be a real directory, not a link"
        );
        assert!(
            !dst.join("a.txt").is_dir(),
            "a.txt must be a mirrored file, not a directory"
        );
        assert_eq!(
            fs_err::read_to_string(dst.join("a.txt")).unwrap(),
            "alpha"
        );

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    /// With `preserve_links: false` a dangling link cannot transfer:
    /// reporting an error beats silently writing an empty file.
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_preserve_links_false_dangling_link_fails() {
        let (left, right) = link_policy_dirs("dangling");
        std::os::unix::fs::symlink("nowhere.txt", left.join("dangling"))
            .unwrap();

        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "dangling".to_string(),
            false,
            "dangling".to_string(),
        )];
        let result = execute_transfers(
            &items,
            &left,
            &right,
            FsPair::Separate(&left_fs, &right_fs),
            &CopyOptions {
                preserve_links: false,
                ..CopyOptions::default()
            },
        )
        .await;
        assert_eq!(result.failed, 1, "the dangling link must fail");
        assert!(
            fs_err::symlink_metadata(right.join("dangling")).is_err(),
            "a failed deref must not leave an empty destination file"
        );

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    /// An absolute link target from a non-local source would dangle —
    /// or worse, name a sensitive path — on the destination side, so it
    /// is rejected and no link is created.
    #[tokio::test]
    async fn copy_non_local_absolute_link_target_is_rejected() {
        let src =
            mockfs_src_with_link("evil", Path::new("/outside/evil.txt")).await;
        let base = env::temp_dir()
            .join(format!("cocomo_xfer_links_abs_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let dst_fs = LocalFs::new("dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "evil".to_string(),
            false,
            "evil".to_string(),
        )];
        let result = execute_transfers(
            &items,
            Path::new("/src"),
            &base,
            FsPair::Separate(&src, &dst_fs),
            &CopyOptions::default(),
        )
        .await;
        assert_eq!(result.failed, 1, "the absolute target must be refused");
        assert!(matches!(
            result.errors[0].error,
            FsError::InvalidArgument { .. }
        ));
        assert!(
            fs_err::symlink_metadata(base.join("evil")).is_err(),
            "no link may be created for a refused target"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// A link target that lexically climbs above the destination root
    /// from a non-local source is rejected as well.
    #[tokio::test]
    async fn copy_non_local_escaping_link_target_is_rejected() {
        let src =
            mockfs_src_with_link("escape", Path::new("../../escape.txt"))
                .await;
        let base = env::temp_dir()
            .join(format!("cocomo_xfer_links_esc_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let dst_fs = LocalFs::new("dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "escape".to_string(),
            false,
            "escape".to_string(),
        )];
        let result = execute_transfers(
            &items,
            Path::new("/src"),
            &base,
            FsPair::Separate(&src, &dst_fs),
            &CopyOptions::default(),
        )
        .await;
        assert_eq!(
            result.failed, 1,
            "the escaping target must be refused: {:?}",
            result.errors
        );
        assert!(
            fs_err::symlink_metadata(base.join("escape")).is_err(),
            "no link may be created for a refused target"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// A safe relative link from a non-local source still transfers as
    /// a link when links are preserved.
    #[tokio::test]
    async fn copy_non_local_safe_relative_link_still_transfers_as_link() {
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/same.txt", "identical");
        let dir_id = src.resolve_path(Path::new("/src")).await.unwrap();
        src.create_symlink(
            DirId::new(*dir_id.get()),
            OsStr::new("link"),
            Path::new("same.txt"),
        )
        .await
        .unwrap();
        let base = env::temp_dir()
            .join(format!("cocomo_xfer_links_safe_{}", process::id()));
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let dst_fs = LocalFs::new("dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "link".to_string(),
            false,
            "link".to_string(),
        )];
        let result = execute_transfers(
            &items,
            Path::new("/src"),
            &base,
            FsPair::Separate(&src, &dst_fs),
            &CopyOptions::default(),
        )
        .await;
        assert!(
            result.is_ok(),
            "a safe relative target must transfer as a link: {:?}",
            result.errors
        );
        assert!(
            fs_err::symlink_metadata(base.join("link"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "destination should be a symlink"
        );
        assert_eq!(
            fs_err::read_link(base.join("link")).unwrap(),
            PathBuf::from("same.txt")
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// Dereferencing a link chain that cycles back onto a visited node
    /// terminates with an error instead of resolving forever.
    #[tokio::test]
    async fn copy_preserve_links_false_link_cycle_is_rejected() {
        let src = MockFs::new("src").with_dir("/src");
        let dir_id = src.resolve_path(Path::new("/src")).await.unwrap();
        // MockFs resolves link targets verbatim, so the chain uses
        // absolute in-tree paths.
        src.create_symlink(
            DirId::new(*dir_id.get()),
            OsStr::new("a"),
            Path::new("/src/b"),
        )
        .await
        .unwrap();
        src.create_symlink(
            DirId::new(*dir_id.get()),
            OsStr::new("b"),
            Path::new("/src/a"),
        )
        .await
        .unwrap();
        let dst = MockFs::new("dst").with_dir("/dst");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "a".to_string(),
            false,
            "a".to_string(),
        )];
        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions {
                preserve_links: false,
                ..CopyOptions::default()
            },
        )
        .await;
        assert_eq!(result.failed, 1, "the cycle must terminate the walk");
        assert!(matches!(
            result.errors[0].error,
            FsError::InvalidArgument { .. }
        ));
    }

    #[test]
    fn validate_symlink_target_accepts_contained_relative_targets() {
        // A plain sibling target at the root.
        validate_symlink_target("link", Path::new("same.txt")).unwrap();
        // `.` and interior `..` that stay below the root.
        validate_symlink_target("sub/link", Path::new("./next.txt")).unwrap();
        validate_symlink_target("sub/deep/link", Path::new("../sibling.txt"))
            .unwrap();
    }

    #[test]
    fn validate_symlink_target_rejects_escaping_targets() {
        // Absolute targets dangle or name sensitive paths on the
        // destination side.
        assert!(
            validate_symlink_target("link", Path::new("/etc/passwd")).is_err()
        );
        // Lexical climbs above the destination root.
        assert!(
            validate_symlink_target("link", Path::new("../out.txt")).is_err()
        );
        assert!(
            validate_symlink_target("sub/link", Path::new("../../out.txt"))
                .is_err()
        );
    }

    #[test]
    fn is_local_marks_provider_locality() {
        assert!(LocalFs::new("local").is_local());
        assert!(!MockFs::new("mock").is_local());
        assert!(Provider::Local(LocalFs::new("wrapped")).is_local());
    }

    // -----------------------------------------------------------------------
    // Streaming transfer tests
    // -----------------------------------------------------------------------

    /// A destination wrapper that records how file content reaches the
    /// writer, so a test can tell whether a transfer streamed its chunks
    /// one by one or concatenated the whole file in memory first.
    ///
    /// Every operation delegates to the wrapped [`MockFs`]; only
    /// [`WritableFileSystem::write_node`] and
    /// [`WritableFileSystem::write_stream_node`] observe the payload.
    struct RecordingDst {
        inner: MockFs,
        /// Lengths of the chunks that passed through
        /// `write_stream_node`, in arrival order.
        chunks: Arc<Mutex<Vec<usize>>>,
        /// Lengths of the whole-file payloads that arrived via
        /// `write_node`.
        whole_writes: Arc<Mutex<Vec<usize>>>,
    }

    impl RecordingDst {
        fn new(inner: MockFs) -> Self {
            Self {
                inner,
                chunks: Arc::new(Mutex::new(Vec::new())),
                whole_writes: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl NodeFileSystem for RecordingDst {
        type FsId = u64;
        type Nid = u64;

        fn id(&self) -> FileSystemId<Self::FsId> {
            self.inner.id()
        }

        fn label(&self) -> &str {
            self.inner.label()
        }

        fn is_local(&self) -> bool {
            self.inner.is_local()
        }

        async fn resolve_path(
            &self,
            path: &Path,
        ) -> Result<NodeId<Self::Nid>> {
            self.inner.resolve_path(path).await
        }

        async fn resolve_symlink(
            &self,
            id: NodeId<Self::Nid>,
        ) -> Result<NodeId<Self::Nid>> {
            self.inner.resolve_symlink(id).await
        }

        fn get_node(&self, id: NodeId<Self::Nid>) -> Result<Arc<Node>> {
            self.inner.get_node(id)
        }

        fn node_metadata(&self, id: NodeId<Self::Nid>) -> Result<Metadata> {
            self.inner.node_metadata(id)
        }

        fn set_node_hash(
            &self,
            id: NodeId<Self::Nid>,
            hash: String,
        ) -> Result<()> {
            self.inner.set_node_hash(id, hash)
        }

        async fn read_dir_node(&self, id: DirId<Self::Nid>) -> Result<()> {
            self.inner.read_dir_node(id).await
        }

        async fn open_node(
            &self,
            id: FileId<Self::Nid>,
            mode: OpenMode,
        ) -> Result<Box<dyn FsFile>> {
            self.inner.open_node(id, mode).await
        }

        async fn read_node(
            &self,
            id: FileId<Self::Nid>,
            range: Option<Range<u64>>,
        ) -> Result<Bytes> {
            self.inner.read_node(id, range).await
        }

        async fn read_stream_node(
            &self,
            id: FileId<Self::Nid>,
            range: Option<Range<u64>>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>>
        {
            self.inner.read_stream_node(id, range).await
        }
    }

    #[async_trait]
    impl WritableFileSystem for RecordingDst {
        async fn create_file(
            &self,
            parent: DirId<Self::Nid>,
            name: &OsStr,
        ) -> Result<FileId<Self::Nid>> {
            self.inner.create_file(parent, name).await
        }

        async fn create_dir_node(
            &self,
            parent: DirId<Self::Nid>,
            name: &OsStr,
        ) -> Result<DirId<Self::Nid>> {
            self.inner.create_dir_node(parent, name).await
        }

        async fn create_symlink(
            &self,
            parent: DirId<Self::Nid>,
            name: &OsStr,
            target: &Path,
        ) -> Result<NodeId<Self::Nid>> {
            self.inner.create_symlink(parent, name, target).await
        }

        async fn write_node(
            &self,
            id: FileId<Self::Nid>,
            data: Bytes,
        ) -> Result<()> {
            // A whole-file write here means the transfer buffered the
            // content before writing; record it so the test can assert
            // that a streaming transfer never takes this path.
            self.whole_writes.lock().unwrap().push(data.len());
            self.inner.write_node(id, data).await
        }

        async fn write_stream_node(
            &self,
            id: FileId<Self::Nid>,
            chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
        ) -> Result<()> {
            // Record each chunk as the inner writer pulls it through, so
            // the recorded lengths mirror what the destination actually
            // consumed, in arrival order.
            let chunks_seen = Arc::clone(&self.chunks);
            let recording = chunks.map(move |item| {
                let chunk = item?;
                chunks_seen.lock().unwrap().push(chunk.len());
                Ok::<Bytes, FsError>(chunk)
            });
            self.inner.write_stream_node(id, Box::pin(recording)).await
        }

        async fn flush_node(&self, id: FileId<Self::Nid>) -> Result<()> {
            self.inner.flush_node(id).await
        }

        async fn remove_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
            self.inner.remove_node(id).await
        }

        async fn remove_all_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
            self.inner.remove_all_node(id).await
        }

        async fn rename_node(
            &self,
            id: NodeId<Self::Nid>,
            new_name: &OsStr,
        ) -> Result<()> {
            self.inner.rename_node(id, new_name).await
        }

        async fn copy_node(
            &self,
            src: NodeId<Self::Nid>,
            dst: DirId<Self::Nid>,
            options: &CopyOptions,
        ) -> Result<NodeId<Self::Nid>> {
            self.inner.copy_node(src, dst, options).await
        }

        async fn move_node(
            &self,
            src: NodeId<Self::Nid>,
            dst: DirId<Self::Nid>,
        ) -> Result<NodeId<Self::Nid>> {
            self.inner.move_node(src, dst).await
        }
    }

    /// A multi-chunk copy must deliver its chunks to the destination
    /// writer as they arrive, not concatenate the whole file in memory
    /// first.
    ///
    /// Regression for issue #150: the old path collected every chunk into
    /// one buffer and handed the whole file to `write_node`, so the
    /// destination never observed the transfer progress chunk by chunk.
    #[tokio::test]
    async fn execute_copy_streams_chunks_incrementally() {
        // Larger than the mock's 8 KiB stream chunk size, so the source
        // yields several chunks.
        let content = vec![0x5Au8; 100 * 1024];
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/big.bin", &content);
        let dst = RecordingDst::new(MockFs::new("dst").with_dir("/dst"));

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "big.bin".to_string(),
            false,
            "big.bin".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "transfer should succeed: {:?}",
            result.errors
        );
        // The destination holds the full content...
        assert_eq!(
            mock_content(&dst.inner, "/dst/big.bin").await,
            content.as_slice()
        );
        // ...delivered as several chunks rather than as one
        // concatenated whole-file write.
        let chunks = dst.chunks.lock().unwrap();
        assert!(
            chunks.len() > 1,
            "expected several chunks, got {:?}",
            *chunks
        );
        assert_eq!(chunks.iter().sum::<usize>(), content.len());
        assert!(
            dst.whole_writes.lock().unwrap().is_empty(),
            "a streaming transfer must not buffer the whole file into \
             `write_node`"
        );
    }

    /// A transfer that grows past `max_transfer_size` fails with a clear
    /// error instead of writing an unbounded file, and the partially
    /// written destination file is removed again.
    #[tokio::test]
    async fn execute_separate_pair_copy_exceeding_max_size_fails() {
        let content = vec![0x33u8; 20 * 1024];
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/big.bin", &content);
        let dst = MockFs::new("dst").with_dir("/dst");

        let options = CopyOptions {
            max_transfer_size: 16 * 1024,
            ..CopyOptions::default()
        };
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "big.bin".to_string(),
            false,
            "big.bin".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &options,
        )
        .await;

        assert_eq!(result.failed, 1);
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.to_string().contains("maximum size")),
            "expected a size-limit error: {:?}",
            result.errors
        );
        assert!(
            dst.read_path(Path::new("/dst/big.bin"), None)
                .await
                .is_err(),
            "a failed transfer must not leave the oversized file behind"
        );
    }

    /// A 10 MiB source with a 1 KiB limit is cut off with a size-limit
    /// error: the guard fires early (via the bounded source read and the
    /// counting wrapper) instead of streaming the whole entry.
    #[tokio::test]
    async fn execute_separate_pair_copy_large_source_cut_at_max_size() {
        let content = vec![0x5au8; 10 * 1024 * 1024];
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/big.bin", &content);
        let dst = MockFs::new("dst").with_dir("/dst");

        let options = CopyOptions {
            max_transfer_size: 1024,
            ..CopyOptions::default()
        };
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "big.bin".to_string(),
            false,
            "big.bin".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &options,
        )
        .await;

        assert_eq!(result.failed, 1);
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.to_string().contains("maximum size of 1024 bytes")),
            "expected a size-limit error: {:?}",
            result.errors
        );
        assert!(
            dst.read_path(Path::new("/dst/big.bin"), None)
                .await
                .is_err(),
            "a failed transfer must not leave the oversized file behind"
        );
    }

    /// A transfer of exactly `max_transfer_size` bytes succeeds: the
    /// guard trips only past the limit, not at it.
    #[tokio::test]
    async fn execute_separate_pair_copy_at_max_size_succeeds() {
        let content = vec![0x77u8; 16 * 1024];
        let src = MockFs::new("src")
            .with_dir("/src")
            .with_file("/src/big.bin", &content);
        let dst = MockFs::new("dst").with_dir("/dst");

        let options = CopyOptions {
            max_transfer_size: 16 * 1024,
            ..CopyOptions::default()
        };
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "big.bin".to_string(),
            false,
            "big.bin".to_string(),
        )];

        let result = execute_transfers(
            &items,
            Path::new("/src"),
            Path::new("/dst"),
            FsPair::Separate(&src, &dst),
            &options,
        )
        .await;

        assert!(
            result.is_ok(),
            "a transfer at the limit should succeed: {:?}",
            result.errors
        );
        assert_eq!(
            mock_content(&dst, "/dst/big.bin").await,
            content.as_slice()
        );
    }

    /// Write a minimal ZIP archive with one file entry and return its path.
    fn write_test_zip(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
        use std::io::Write as _;

        let path = dir.join("archive.zip");
        let mut zw =
            ::zip::ZipWriter::new(fs_err::File::create(&path).unwrap());
        let opts = ::zip::write::SimpleFileOptions::default();
        zw.start_file(name, opts).unwrap();
        zw.write_all(content).unwrap();
        zw.finish().unwrap();
        path
    }

    fn assert_read_only_failure(result: &TransferResult, failed: usize) {
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.failed, failed);
        assert_eq!(result.errors.len(), 1);
        match &result.errors[0].error {
            FsError::Io {
                operation, message, ..
            } => {
                assert_eq!(*operation, FsOperation::Write);
                assert!(
                    message.contains("read-only"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected an Io read-only error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn copy_from_zip_to_local_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let archive = write_test_zip(dir.path(), "hello.txt", b"from zip");
        let zip = Provider::Zip(ZipFs::open(&archive).unwrap());
        let local_root = dir.path().join("local");
        fs_err::create_dir_all(&local_root).unwrap();
        let local = LocalFs::new("local");

        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "hello.txt".to_string(),
            false,
            "hello.txt".to_string(),
        )];
        let result = execute_transfers(
            &items,
            Path::new("/"),
            &local_root,
            FsPair::Separate(&zip, &local),
            &CopyOptions::default(),
        )
        .await;

        assert!(
            result.is_ok(),
            "copy from archive should succeed: {:?}",
            result.errors
        );
        assert_eq!(
            fs_err::read_to_string(local_root.join("hello.txt")).unwrap(),
            "from zip"
        );
    }

    #[tokio::test]
    async fn writes_into_zip_provider_are_rejected_at_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let archive = write_test_zip(dir.path(), "hello.txt", b"from zip");
        let zip = Provider::Zip(ZipFs::open(&archive).unwrap());
        let local_root = dir.path().join("local");
        fs_err::create_dir_all(&local_root).unwrap();
        fs_err::write(local_root.join("new.txt"), b"new").unwrap();
        let local = LocalFs::new("local");

        for (action, name) in [
            (TransferAction::CopyLeft, "new.txt"),
            (TransferAction::MoveLeft, "new.txt"),
            (TransferAction::DeleteLeft, "hello.txt"),
        ] {
            let items = vec![TransferItem::new(
                action,
                name.to_string(),
                false,
                name.to_string(),
            )];
            let result = execute_transfers(
                &items,
                Path::new("/"),
                &local_root,
                FsPair::Separate(&zip, &local),
                &CopyOptions::default(),
            )
            .await;
            assert_read_only_failure(&result, 1);
        }

        // The right side is checked with the same capability hook.
        let items = vec![TransferItem::new(
            TransferAction::CopyRight,
            "new.txt".to_string(),
            false,
            "new.txt".to_string(),
        )];
        let result = execute_transfers(
            &items,
            &local_root,
            Path::new("/"),
            FsPair::Separate(&local, &zip),
            &CopyOptions::default(),
        )
        .await;
        assert_read_only_failure(&result, 1);

        // A shared provider reaches the same boundary check.
        let items = vec![TransferItem::new(
            TransferAction::DeleteLeft,
            "hello.txt".to_string(),
            false,
            "hello.txt".to_string(),
        )];
        let result = execute_transfers(
            &items,
            Path::new("/"),
            Path::new("/"),
            FsPair::shared(&zip),
            &CopyOptions::default(),
        )
        .await;
        assert_read_only_failure(&result, 1);

        assert_eq!(
            fs_err::read_to_string(local_root.join("new.txt")).unwrap(),
            "new"
        );
    }

    #[tokio::test]
    async fn mixed_batch_with_read_only_side_performs_no_partial_writes() {
        let dir = tempfile::tempdir().unwrap();
        let archive = write_test_zip(dir.path(), "hello.txt", b"from zip");
        let zip = Provider::Zip(ZipFs::open(&archive).unwrap());
        let local_root = dir.path().join("local");
        fs_err::create_dir_all(&local_root).unwrap();
        fs_err::write(local_root.join("local.txt"), b"to zip").unwrap();
        let local = LocalFs::new("local");

        let items = vec![
            TransferItem::new(
                TransferAction::CopyRight,
                "hello.txt".to_string(),
                false,
                "hello.txt".to_string(),
            ),
            TransferItem::new(
                TransferAction::CopyLeft,
                "local.txt".to_string(),
                false,
                "local.txt".to_string(),
            ),
        ];
        let result = execute_transfers(
            &items,
            Path::new("/"),
            &local_root,
            FsPair::Separate(&zip, &local),
            &CopyOptions::default(),
        )
        .await;

        // The allowed copy must not have run before the read-only rejection.
        assert_read_only_failure(&result, 2);
        assert_eq!(result.errors[0].action, TransferAction::CopyLeft);
        assert_eq!(result.errors[0].path, "local.txt");
        assert!(
            !local_root.join("hello.txt").exists(),
            "the allowed copy must not be applied once the batch is rejected"
        );
    }
}
