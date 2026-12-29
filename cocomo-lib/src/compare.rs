// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Directory comparison logic.
//!
//! Merges two scanned directory trees into a unified [`DirComparison`]
//! result. Each entry carries a [`DirEntryStatus`] bitmap that classifies
//! how the sides relate: the identical node, equal content, which side is
//! newer, or which side is empty. Non-directory entries carry a single
//! status bit (or the combined [`DirEntryStatus::DIFFERENT`] when the
//! modification dates are equal); directory entries carry the recursive
//! union of their base bitmap and the bitmaps of their whole subtree.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use bitflags::bitflags;
use chrono::DateTime;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::{
    NodeFileSystem, Result,
    error::FsError,
    hash::{ContentCache, ContentId, hash_and_cache_node},
    identity::{FileId, NodeId},
    scan::{
        ScanConfig, ScanEntry, ScanWarning, resolve_final_target,
        scan_directory_node,
    },
};

bitflags! {
    /// The comparison status of a directory entry.
    ///
    /// Non-directory entries carry exactly one variant bit, except the
    /// "different content, equal modification dates" case, which is the
    /// combination [`DIFFERENT`](Self::DIFFERENT). Directory entries carry
    /// the recursive union of their base bitmap and the bitmaps of
    /// everything they contain.
    #[derive(
        Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialOrd, PartialEq,
    )]
    pub struct DirEntryStatus: u32 {
        /// Both sides represent the identical node, directly or as the
        /// final target of a link.
        const Same = 1 << 0;
        /// The sides have equal size and (when content is compared) equal
        /// content.
        const Equal = 1 << 1;
        /// The sides differ in size and/or content, the left side has the
        /// newer modification date.
        const LeftNewer = 1 << 2;
        /// The sides differ in size and/or content, the right side has the
        /// newer modification date.
        const RightNewer = 1 << 3;
        /// The right side is empty (the entry exists only on the left).
        const LeftOrphan = 1 << 4;
        /// The left side is empty (the entry exists only on the right).
        const RightOrphan = 1 << 5;
        /// The comparison requires the final target of a link and it
        /// cannot be resolved (broken link, cycle, or a chain longer
        /// than the resolution budget).
        const Unresolvable = 1 << 6;
    }
}

/// The mutually exclusive summary bucket of a status bitmap.
///
/// The summary counts (`same` / `different` / `orphans`) partition the
/// entries, so they add up to the total; a bitmap is classified once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryBucket {
    /// The sides are identical or equal.
    Same,
    /// The sides differ, directly or somewhere in the subtree.
    Different,
    /// The entry itself exists on only one side.
    Orphan,
}

impl DirEntryStatus {
    /// The sides are identical or equal.
    pub const EQUAL: Self = Self::Same.union(Self::Equal);
    /// The sides differ, direction unspecified.
    pub const DIFFERENT: Self = Self::LeftNewer.union(Self::RightNewer);
    /// One of the sides is empty.
    pub const ORPHAN: Self = Self::LeftOrphan.union(Self::RightOrphan);

    /// The status with the two sides exchanged: the newer and orphan
    /// directions flip, the symmetric bits stay. An involution, so
    /// applying it twice restores the original bitmap.
    pub fn swapped(self) -> Self {
        let mut out =
            self.intersection(Self::Same | Self::Equal | Self::Unresolvable);
        if self.contains(Self::LeftNewer) {
            out |= Self::RightNewer;
        }
        if self.contains(Self::RightNewer) {
            out |= Self::LeftNewer;
        }
        if self.contains(Self::LeftOrphan) {
            out |= Self::RightOrphan;
        }
        if self.contains(Self::RightOrphan) {
            out |= Self::LeftOrphan;
        }
        out
    }

    /// The summary bucket this bitmap falls into.
    ///
    /// A pure orphan (exactly one orphan bit, the status of an entry that
    /// is itself missing on one side) is an `Orphan`. Any other bitmap
    /// carrying a newer-side, orphan, or unresolvable bit — typically the
    /// aggregated status of a directory whose subtree differs — is
    /// `Different`.
    /// Everything else (`Same`, `Equal`, or a directory whose whole
    /// subtree is equal) is `Same`. The buckets are disjoint, so the
    /// summary counts add up to the total.
    pub fn summary_bucket(self) -> SummaryBucket {
        if self == Self::LeftOrphan || self == Self::RightOrphan {
            SummaryBucket::Orphan
        } else if self
            .intersects(Self::DIFFERENT | Self::ORPHAN | Self::Unresolvable)
        {
            SummaryBucket::Different
        } else {
            SummaryBucket::Same
        }
    }

    /// The display symbol and color role for this status bitmap.
    ///
    /// A single-bit status shows its variant's symbol; the exact
    /// [`DIFFERENT`](Self::DIFFERENT) combination (differing content with
    /// equal modification dates) shows `?`; an [`Unresolvable`](Self::
    /// Unresolvable) link shows `¿`; any other multi-bit bitmap (the
    /// aggregated status of a directory) shows `!`.
    pub fn symbol(&self) -> (&'static str, StatusColor) {
        if *self == Self::Same {
            ("≡", StatusColor::Equal)
        } else if *self == Self::Equal {
            ("=", StatusColor::Equal)
        } else if *self == Self::LeftNewer {
            ("▶", StatusColor::Different)
        } else if *self == Self::RightNewer {
            ("◀", StatusColor::Different)
        } else if *self == Self::LeftOrphan {
            ("▶", StatusColor::Orphan)
        } else if *self == Self::RightOrphan {
            ("◀", StatusColor::Orphan)
        } else if *self == Self::Unresolvable {
            ("¿", StatusColor::Different)
        } else if *self == Self::DIFFERENT {
            ("?", StatusColor::Different)
        } else {
            ("!", StatusColor::Different)
        }
    }

    /// snake_case variant name of a single-bit status.
    pub fn bit_name(&self) -> &'static str {
        if *self == Self::Same {
            "same"
        } else if *self == Self::Equal {
            "equal"
        } else if *self == Self::LeftNewer {
            "left_newer"
        } else if *self == Self::RightNewer {
            "right_newer"
        } else if *self == Self::LeftOrphan {
            "left_orphan"
        } else if *self == Self::RightOrphan {
            "right_orphan"
        } else if *self == Self::Unresolvable {
            "unresolvable"
        } else {
            "unknown"
        }
    }

    /// The single-bit status for a snake_case variant name, `None` for an
    /// unknown name.
    ///
    /// The inverse of [`Self::bit_name`]; together they let serialized
    /// settings round-trip through human-readable bit names.
    pub fn from_bit_name(name: &str) -> Option<Self> {
        match name {
            "same" => Some(Self::Same),
            "equal" => Some(Self::Equal),
            "left_newer" => Some(Self::LeftNewer),
            "right_newer" => Some(Self::RightNewer),
            "left_orphan" => Some(Self::LeftOrphan),
            "right_orphan" => Some(Self::RightOrphan),
            "unresolvable" => Some(Self::Unresolvable),
            _ => None,
        }
    }

    /// The bit names of every variant, in bit order.
    pub fn all_bit_names() -> [&'static str; 7] {
        [
            "same",
            "equal",
            "left_newer",
            "right_newer",
            "left_orphan",
            "right_orphan",
            "unresolvable",
        ]
    }
}

/// Comma-joined snake_case variant names in bit order, e.g.
/// `left_newer,right_newer`.
impl std::fmt::Display for DirEntryStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for bit in self.iter() {
            if first {
                first = false;
            } else {
                f.write_str(",")?;
            }
            f.write_str(bit.bit_name())?;
        }
        Ok(())
    }
}

/// The color role a frontend assigns to a status bitmap.
///
/// Defined once in the library so that all frontends express the same
/// semantics; each frontend maps the roles onto its own palette.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialOrd, PartialEq)]
pub enum StatusColor {
    /// The sides are identical or equal.
    Equal,
    /// The sides differ.
    Different,
    /// One of the sides is empty.
    Orphan,
}

/// Metadata captured for a single side of a comparison entry.
#[derive(Clone, Debug, Default)]
pub struct EntryInfo {
    /// Entry name.
    pub name: String,
    /// Full path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// Modification time.
    pub modified: String,
    /// Whether this entry is a directory.
    pub is_dir: bool,
    /// Whether this entry is a symbolic link.
    pub is_symlink: bool,
    /// Content hash (hex), present when content was compared.
    pub hash: Option<String>,
}

/// A single row in a directory comparison.
#[derive(Clone, Debug)]
pub struct DirEntry {
    /// Entry name (common to all sides).
    pub name: String,
    /// Classification of this entry across the compared sides. For
    /// directories this is the aggregated bitmap of the whole subtree.
    pub status: DirEntryStatus,
    /// Left-side metadata, `None` when absent on the left.
    pub left: Option<EntryInfo>,
    /// Right-side metadata, `None` when absent on the right.
    pub right: Option<EntryInfo>,
    /// Center-side metadata, present only in 3-way comparisons.
    pub center: Option<EntryInfo>,
    /// Sub-entries for directories (recursive comparison result).
    pub sub_entries: Option<Arc<DirComparison>>,
    /// Set on both orphan rows of a name clash where one side has a file
    /// and the other a directory under the same name. Transfer operations
    /// must not act on such entries.
    pub name_conflict: bool,
}

impl DirEntry {
    /// Exchange the entry's two sides: side metadata, status direction,
    /// and the sub-comparison of a directory. The ancestor (`center`)
    /// side is not a compared side and stays untouched.
    pub fn swap_sides(&mut self) {
        std::mem::swap(&mut self.left, &mut self.right);
        self.status = self.status.swapped();
        if let Some(sub) = self.sub_entries.take() {
            let mut sub = Arc::unwrap_or_clone(sub);
            sub.swap_sides();
            self.sub_entries = Some(Arc::new(sub));
        }
    }
}

/// Result of comparing two (or three) directory trees.
#[derive(Clone, Debug, Default)]
pub struct DirComparison {
    /// Comparison entries.
    pub entries: Vec<DirEntry>,
    /// Total counts by exact status bitmap for the status panel.
    pub counts: HashMap<DirEntryStatus, usize>,
    /// Errors encountered during comparison.
    pub errors: Vec<crate::FsError>,
    /// Non-fatal warnings reported by the providers during the scan, with
    /// duplicates across the two sides removed.
    pub warnings: Vec<ScanWarning>,
}

impl DirComparison {
    /// Return the total number of entries.
    pub fn total(&self) -> usize {
        self.entries.len()
    }

    /// Return the number of entries in `bucket`.
    fn count_in_bucket(&self, bucket: SummaryBucket) -> usize {
        self.counts
            .iter()
            .filter(|(status, _)| status.summary_bucket() == bucket)
            .map(|(_, count)| *count)
            .sum()
    }

    /// Return the number of entries whose sides are identical or equal.
    pub fn same_count(&self) -> usize {
        self.count_in_bucket(SummaryBucket::Same)
    }

    /// Return the number of entries whose sides differ, directly or
    /// somewhere in the subtree.
    pub fn different_count(&self) -> usize {
        self.count_in_bucket(SummaryBucket::Different)
    }

    /// Return the number of entries that exist on only one side.
    pub fn orphan_count(&self) -> usize {
        self.count_in_bucket(SummaryBucket::Orphan)
    }

    /// Exchange the two sides of the comparison in place: every entry's
    /// side metadata and status direction are mirrored and the count
    /// keys follow, so the result matches a fresh comparison of the
    /// swapped pair without touching the filesystem again.
    pub fn swap_sides(&mut self) {
        for entry in &mut self.entries {
            entry.swap_sides();
        }
        // Mirroring is a bijection on status bitmaps, so no count keys
        // collide.
        self.counts = self
            .counts
            .iter()
            .map(|(status, count)| (status.swapped(), *count))
            .collect();
    }
}

/// Configuration for a directory comparison.
#[derive(Clone, Debug)]
pub struct CompareConfig {
    /// Compare file contents, not just meta data.
    pub compare_content: bool,
    /// Compare node meta data (name, size, modification date).
    pub compare_meta_data: bool,
    /// Resolve links to their final target before comparing them,
    /// regardless of `preserve_links`: a pair is then typed by the
    /// final targets (a link to a directory pairs up with a
    /// directory), and a side whose chain cannot be resolved
    /// classifies as [`DirEntryStatus::Unresolvable`].
    pub follow_links: bool,
    /// Handle links as content of their own instead of comparing (and
    /// later transferring) the node they point at. Without
    /// `follow_links`, a pair of links is compared verbatim by the
    /// target path recorded in each link.
    pub preserve_links: bool,
}

impl Default for CompareConfig {
    /// The default is a meta-data-only comparison that preserves links,
    /// matching [`CopyOptions::default`](crate::fs::CopyOptions::default).
    fn default() -> Self {
        Self::meta_data_only()
    }
}

impl CompareConfig {
    /// Full comparison: meta data + content.
    pub fn full() -> Self {
        Self {
            compare_content: true,
            compare_meta_data: true,
            follow_links: false,
            preserve_links: true,
        }
    }

    /// Meta-data-only comparison (no content hashing).
    pub fn meta_data_only() -> Self {
        Self {
            compare_content: false,
            compare_meta_data: true,
            follow_links: false,
            preserve_links: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Directory comparison
// ---------------------------------------------------------------------------

/// Compare two directory trees that live on the same filesystem provider.
///
/// Thin wrapper around [`compare_directories_pair_node`] that addresses
/// both sides with the same provider instance. Only under this condition
/// can a pair be classified as the identical node
/// ([`DirEntryStatus::Same`]).
pub async fn compare_directories_node<N>(
    fs: &N,
    left_path: &Path,
    right_path: &Path,
    config: &CompareConfig,
    cache: Option<&ContentCache>,
    cancel: Option<&CancellationToken>,
) -> Result<DirComparison>
where
    N: NodeFileSystem<Nid = u64>,
{
    compare_directories_pair_node(
        fs, fs, left_path, right_path, config, cache, cancel,
    )
    .await
}

/// Compare two directory trees that may live on two different filesystem
/// providers.
///
/// Each side is scanned once on its own provider with
/// [`scan_directory_node`], then the two scanned trees are merged in a
/// single recursive walk over the `children` of each `ScanEntry`; no
/// subdirectory is ever re-scanned. The two providers are *positional*
/// (left and right), not source and destination: a file pair is hashed
/// with the left entry on `left_fs` and the right entry on `right_fs`
/// within one call, so neither parameter can be pinned as "the source".
/// When both parameters address the same provider instance the pipeline
/// behaves exactly like [`compare_directories_node`]; node identity
/// ([`DirEntryStatus::Same`]) is only evaluated in that case, cross-
/// provider pairs never classify as the same node.
///
/// When `compare_files` is enabled, content hashes are computed via
/// node-based reads and cached on the node of the side being hashed.
/// The optional `cache` is shared across the sides; its `(label, path)`
/// keys identify the provider instance through the label, which stays
/// correct while the labels of the two sides are unique per provider
/// instance (equal endpoint identities share one provider, different
/// ones resolve to different lookup keys, hence different labels).
///
/// When `cancel` is provided and triggered, the scan or the merge walk
/// aborts with [`FsError::Cancelled`]; partial results are never
/// returned as `Ok`.
#[allow(clippy::too_many_arguments)]
pub async fn compare_directories_pair_node<L, R>(
    left_fs: &L,
    right_fs: &R,
    left_path: &Path,
    right_path: &Path,
    config: &CompareConfig,
    cache: Option<&ContentCache>,
    cancel: Option<&CancellationToken>,
) -> Result<DirComparison>
where
    L: NodeFileSystem<Nid = u64>,
    R: NodeFileSystem<Nid = u64>,
{
    // Node identity can only be decided when both sides are addressed on
    // the same provider instance; two live objects never share an address,
    // so pointer equality is the instance check.
    let same_provider = std::ptr::from_ref(left_fs).cast::<()>()
        == std::ptr::from_ref(right_fs).cast::<()>();

    let scan_config = ScanConfig {
        // A link is only resolved when the caller follows links and does
        // not want them preserved as links of their own.
        resolve_links: config.follow_links || !config.preserve_links,
    };

    let left_result =
        scan_directory_node(left_fs, left_path, &scan_config, cancel).await?;
    let right_result =
        scan_directory_node(right_fs, right_path, &scan_config, cancel)
            .await?;

    let mut comparison = compare_children_node(
        left_fs,
        right_fs,
        same_provider,
        &left_result.entries,
        &right_result.entries,
        left_path,
        right_path,
        config,
        cache,
        cancel,
    )
    .await?;

    // Surface non-fatal scan errors instead of dropping them.
    comparison.errors.extend(left_result.errors);
    comparison.errors.extend(right_result.errors);

    // Collect provider warnings from both sides, deduplicating by
    // `(provider, entry)` so scanning the same archive on both sides reports
    // each rejected entry once.
    for warning in left_result
        .warnings
        .into_iter()
        .chain(right_result.warnings)
    {
        let duplicate = comparison.warnings.iter().any(|existing| {
            existing.provider == warning.provider
                && existing.entry == warning.entry
        });
        if !duplicate {
            comparison.warnings.push(warning);
        }
    }

    Ok(comparison)
}

/// Refine a metadata-only comparison with content hashes.
///
/// Second pass for the "metadata first, content in the background"
/// flow: takes an existing [`DirComparison`] (typically produced with
/// [`CompareConfig::meta_data_only`]) and re-checks every top-level file
/// pair that metadata alone classified as equal (`Equal` with equal
/// sizes) by comparing blake3 content hashes. Pairs whose hashes differ
/// are downgraded to the newer-side bits (`LeftNewer`, `RightNewer`, or
/// the combined `DIFFERENT` when the `modified` stamps are equal) and the
/// status counts are updated in place. Pairs classified as the identical
/// node (`Same`) are never refined.
///
/// Hashes are read through the same node API and optional
/// [`ContentCache`] as the main comparison, so hashes computed during
/// an earlier pass are reused instead of re-read. A side whose content
/// cannot be resolved or read is treated as unknown, which classifies
/// the pair as differing — unknown content is never assumed equal.
///
/// `on_progress` is invoked with `(done, total)` after each checked
/// file pair so callers can report progress. When `cancel` is
/// triggered the pass stops with [`FsError::Cancelled`]; the partially
/// refined comparison is dropped.
///
/// `resolve_links` must mirror the link policy of the comparison being
/// refined: a link side is hashed through its final target, and a pair
/// of links is only a candidate when links are resolved — with links
/// preserved, such a pair is already classified by its recorded target
/// and hashing the targets could wrongly downgrade it.
///
/// Only top-level entries are refined; subdirectory subtrees keep the
/// statuses from the metadata pass. Callers that display a subtree
/// re-compare it when the user navigates in.
#[allow(clippy::too_many_arguments)]
pub async fn compare_content_pair_node<L, R>(
    left_fs: &L,
    right_fs: &R,
    left_path: &Path,
    right_path: &Path,
    resolve_links: bool,
    mut comparison: DirComparison,
    cache: Option<&ContentCache>,
    cancel: Option<&CancellationToken>,
    on_progress: &(dyn Fn(usize, usize) + Send + Sync),
) -> Result<DirComparison>
where
    L: NodeFileSystem<Nid = u64>,
    R: NodeFileSystem<Nid = u64>,
{
    let candidates: Vec<usize> = comparison
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| is_content_candidate(e, resolve_links))
        .map(|(i, _)| i)
        .collect();
    let total = candidates.len();
    on_progress(0, total);

    for (done, &index) in candidates.iter().enumerate() {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(FsError::Cancelled);
        }
        // The side `path`s are relative to the comparison roots.
        let (left_file, right_file, left_mtime, right_mtime) = {
            let entry = &comparison.entries[index];
            let left_info =
                entry.left.as_ref().expect("candidate has a left side");
            let right_info =
                entry.right.as_ref().expect("candidate has a right side");
            (
                left_path.join(&left_info.path),
                right_path.join(&right_info.path),
                left_info.modified.clone(),
                right_info.modified.clone(),
            )
        };
        let left_hash = side_content_hash(left_fs, &left_file, cache).await;
        let right_hash = side_content_hash(right_fs, &right_file, cache).await;
        let differs = match (&left_hash, &right_hash) {
            (Ok(lh), Ok(rh)) => lh != rh,
            _ => true,
        };
        if differs {
            // Downgrade per the sides' modification dates; unparseable
            // stamps count as equal dates, yielding the combined
            // `DIFFERENT` bitmap.
            let new_status = match (
                DateTime::parse_from_rfc3339(&left_mtime),
                DateTime::parse_from_rfc3339(&right_mtime),
            ) {
                (Ok(left), Ok(right)) => newer_status(&left, &right),
                _ => DirEntryStatus::DIFFERENT,
            };
            let old = comparison.entries[index].status;
            comparison.entries[index].status = new_status;
            if let Some(count) = comparison.counts.get_mut(&old) {
                *count -= 1;
            }
            *comparison.counts.entry(new_status).or_insert(0) += 1;
        }
        on_progress(done + 1, total);
    }

    Ok(comparison)
}

/// Decide whether an entry is refined by the content pass: a paired row
/// of two non-directories that the metadata pass rated `Equal` and whose
/// sides have the same size.
///
/// `resolve_links` must mirror the link policy of the compared pair. A
/// pair of links is only a candidate when the links are resolved; with
/// links preserved the pair is already classified by the target recorded
/// in the links, whose link content is not file content.
fn is_content_candidate(entry: &DirEntry, resolve_links: bool) -> bool {
    if entry.status != DirEntryStatus::Equal {
        return false;
    }
    let (Some(left), Some(right)) =
        (entry.left.as_ref(), entry.right.as_ref())
    else {
        return false;
    };
    if left.is_dir || right.is_dir || left.size != right.size {
        return false;
    }
    resolve_links || !(left.is_symlink && right.is_symlink)
}

/// Compute the blake3 hash of one file, consulting the optional
/// [`ContentCache`] and the node's cached hash before reading content.
///
/// A link is hashed through its final target; a link whose chain cannot
/// be resolved yields an error, i.e. unknown content.
async fn side_content_hash<N>(
    fs: &N,
    path: &Path,
    cache: Option<&ContentCache>,
) -> Result<blake3::Hash>
where
    N: NodeFileSystem<Nid = u64>,
{
    let label = fs.label();
    if let Some(c) = cache
        && let Some(cid) = c.get(label, path)
        && let Ok(hash) = blake3::Hash::from_hex(&cid.hash)
    {
        return Ok(hash);
    }
    let mut id = fs.resolve_path(path).await?;
    let mut node = fs.get_node(id)?;
    if node.kind().is_symlink() {
        id = resolve_final_target(fs, id)
            .await
            .ok_or_else(|| FsError::not_found(path))?;
        node = fs.get_node(id)?;
    }
    let hash = match node
        .cached_hash()
        .and_then(|h| blake3::Hash::from_hex(h).ok())
    {
        Some(h) => h,
        None => {
            hash_and_cache_node(fs, id, FileId::new(*id.get()), &node).await?
        }
    };
    if let Some(c) = cache {
        c.insert(label, path, ContentId::from_blake3(node.metadata(), &hash));
    }
    Ok(hash)
}

/// Merge two lists of scanned sibling entries into a `DirComparison`.
///
/// For a pair of files the status is determined by
/// [`compare_file_status_node`]. For a pair of directories the children
/// already attached to the scan entries are merged recursively, so every
/// nesting level is compared exactly once. A directory that exists on only
/// one side is descended into as well, merging its children against an
/// empty list so that the entire orphan subtree appears in the comparison.
/// A directory's own bitmap (identical node, shared dir, or orphan) is OR-
/// ed with the aggregated bitmaps of its whole subtree, which is what the
/// symbol and status filtering of directory rows are based on.
///
/// A file is never compared against a directory: when one side has a file
/// and the other a directory under the same name, both halves are
/// reported as orphans of their own, and the directory half is walked like
/// any other orphan directory.
///
/// `left_fs` and `right_fs` address the left and right side of the
/// comparison; a file pair is hashed on the provider that owns it.
/// `same_provider` reports whether both sides share one provider
/// instance, which is the precondition for node-identity classification.
// The side parameters are positional by design (left and right, not
// source and destination), so threading them costs an argument.
#[allow(clippy::too_many_arguments)]
fn compare_children_node<'a, L, R>(
    left_fs: &'a L,
    right_fs: &'a R,
    same_provider: bool,
    left: &'a [ScanEntry],
    right: &'a [ScanEntry],
    left_root: &'a Path,
    right_root: &'a Path,
    config: &'a CompareConfig,
    cache: Option<&'a ContentCache>,
    cancel: Option<&'a CancellationToken>,
) -> BoxFuture<'a, Result<DirComparison>>
where
    L: NodeFileSystem<Nid = u64>,
    R: NodeFileSystem<Nid = u64>,
{
    Box::pin(async move {
        let mut comparison = DirComparison::default();

        let left_map: HashMap<&str, &ScanEntry> =
            left.iter().map(|e| (e.name.as_str(), e)).collect();
        let right_map: HashMap<&str, &ScanEntry> =
            right.iter().map(|e| (e.name.as_str(), e)).collect();

        let mut names: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for name in left_map.keys().chain(right_map.keys()) {
            if seen.insert(name) {
                names.push(name);
            }
        }
        names.sort();

        for &name in &names {
            // Abort the walk between entries when the caller cancelled
            // the comparison; a partial tree is never a valid result.
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(FsError::Cancelled);
            }
            let left_entry = left_map.get(name).copied();
            let right_entry = right_map.get(name).copied();

            let merged = match merge_entry_sync_node(
                left_fs,
                right_fs,
                same_provider,
                left_root,
                left_entry,
                right_root,
                right_entry,
                config,
                cache,
            )
            .await
            {
                Ok(entries) => entries,
                Err(e) => {
                    comparison.errors.push(e);
                    continue;
                }
            };

            // A name clash between a file and a directory yields two
            // orphan entries; every other merge yields exactly one.
            for mut entry in merged {
                // Recurse one level into the children that the scan already
                // attached to the entries. This covers a directory pair and
                // an orphan directory alike: for an orphan directory the
                // absent side contributes an empty child list, so the whole
                // subtree is compared and its entries stay orphaned on the
                // owning side. The decision is made from the merged entry's
                // own sides so that the directory half of a file-vs-
                // directory clash is descended into while the colliding
                // file is ignored.
                let left_is_dir =
                    entry.left.as_ref().is_some_and(|i| i.is_dir);
                let right_is_dir =
                    entry.right.as_ref().is_some_and(|i| i.is_dir);
                let descend = (left_is_dir || right_is_dir)
                    && entry.left.as_ref().is_none_or(|i| i.is_dir)
                    && entry.right.as_ref().is_none_or(|i| i.is_dir);

                if descend {
                    let lc = if left_is_dir {
                        left_entry.and_then(|e| e.children()).unwrap_or(&[])
                    } else {
                        &[]
                    };
                    let rc = if right_is_dir {
                        right_entry.and_then(|e| e.children()).unwrap_or(&[])
                    } else {
                        &[]
                    };

                    let sub = compare_children_node(
                        left_fs,
                        right_fs,
                        same_provider,
                        lc,
                        rc,
                        left_root,
                        right_root,
                        config,
                        cache,
                        cancel,
                    )
                    .await?;

                    // The directory's bitmap is the union of its base and
                    // the aggregated bitmaps of its subtree; every sub-entry
                    // already carries its own recursively aggregated bits.
                    let mut status = entry.status;
                    for sub_entry in &sub.entries {
                        status |= sub_entry.status;
                    }
                    entry.status = status;
                    entry.sub_entries = Some(Arc::new(sub));
                }

                *comparison.counts.entry(entry.status).or_insert(0) += 1;
                comparison.entries.push(entry);
            }
        }

        Ok(comparison)
    })
}

/// Merge a single pair of entries into one or more `DirEntry` rows. The
/// side parameters decide which provider a file pair is hashed on;
/// `same_provider` reports whether both sides share one provider
/// instance.
///
/// The merge follows copy semantics, decided by
/// [`CompareConfig::follow_links`] and [`CompareConfig::preserve_links`]:
///
/// * When links are resolved (`follow_links || !preserve_links`), a pair is
///   typed by the link's final target and a side whose chain cannot be
///   resolved yields a single [`Unresolvable`](DirEntryStatus::Unresolvable)
///   row.
/// * Otherwise a link keeps its own (non-directory) type, and a pair of links
///   is compared verbatim by the target paths recorded in the links: equal
///   paths are equal, different ones classify by the modification dates like a
///   differing file pair.
///
/// A file is never compared against a directory: when the sides share a
/// name but differ in their effective type, the result is two orphan
/// rows (`LeftOrphan` for the left half, `RightOrphan` for the right
/// half) instead of a paired row. Every other merge produces exactly
/// one row.
#[allow(clippy::too_many_arguments)]
async fn merge_entry_sync_node<L, R>(
    left_fs: &L,
    right_fs: &R,
    same_provider: bool,
    left_root: &Path,
    left: Option<&ScanEntry>,
    right_root: &Path,
    right: Option<&ScanEntry>,
    config: &CompareConfig,
    cache: Option<&ContentCache>,
) -> Result<Vec<DirEntry>>
where
    L: NodeFileSystem<Nid = u64>,
    R: NodeFileSystem<Nid = u64>,
{
    let name = left
        .map(|e| e.name.as_str())
        .or(right.map(|e| e.name.as_str()))
        .unwrap_or("")
        .to_string();

    let left_info = left.map(scan_entry_to_info);
    let right_info = right.map(scan_entry_to_info);

    // The policy that decides whether a link is compared as its final
    // target; the same derivation the scan used for
    // `ScanConfig::resolve_links`.
    let resolve_links = config.follow_links || !config.preserve_links;

    if let (Some(le), Some(re)) = (left, right) {
        // When the comparison resolves links, every link side needs a
        // final target; a chain that never settles on one leaves the
        // pair unclassifiable.
        if resolve_links && (le.link_unresolved || re.link_unresolved) {
            return Ok(vec![DirEntry {
                name,
                status: DirEntryStatus::Unresolvable,
                left: left_info,
                right: right_info,
                center: None,
                sub_entries: None,
                name_conflict: false,
            }]);
        }

        if le.meta.is_dir != re.meta.is_dir {
            // A file colliding with a directory is not a comparison
            // candidate: each side becomes an orphan entry of its own.
            // The scanned metadata already carries the effective
            // type: the adopted metadata of a link's final target when
            // links are resolved, the link itself otherwise (a link is
            // never a directory).
            return Ok(vec![
                DirEntry {
                    name: name.clone(),
                    status: DirEntryStatus::LeftOrphan,
                    left: left_info,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: true,
                },
                DirEntry {
                    name,
                    status: DirEntryStatus::RightOrphan,
                    left: None,
                    right: right_info,
                    center: None,
                    sub_entries: None,
                    name_conflict: true,
                },
            ]);
        }
    }

    let status = if let (Some(le), Some(re)) = (left, right) {
        // The type clash was handled above, so a pair is now either two
        // directories or two files (a link counts as a file).
        if !resolve_links && le.meta.is_symlink && re.meta.is_symlink {
            // With links preserved, a pair of links copies as links: the
            // target path recorded in each link is the content of the
            // copy. Equal recorded paths copy equally; different ones
            // classify by the modification dates like a differing file
            // pair. No target resolution happens, so a pair of links can
            // never clash by name with a directory on the other side.
            if le.link_target == re.link_target {
                DirEntryStatus::Equal
            } else {
                newer_status(&le.meta.modified, &re.meta.modified)
            }
        } else if le.meta.is_dir {
            // Base bitmap of a shared directory: the identical node (for
            // example two links to the same directory) classifies as
            // `Same`, every other shared directory (including a shared
            // empty one) as `Equal`. The caller ORs in the aggregated
            // bitmaps of the subtree.
            if same_provider
                && entries_are_same_node(
                    left_fs, left_root, le, right_fs, right_root, re,
                )
                .await
            {
                DirEntryStatus::Same
            } else {
                DirEntryStatus::Equal
            }
        } else {
            compare_file_status_node(
                left_fs,
                right_fs,
                same_provider,
                left_root,
                le,
                right_root,
                re,
                config,
                cache,
            )
            .await?
        }
    } else if left.is_some() {
        DirEntryStatus::LeftOrphan
    } else {
        DirEntryStatus::RightOrphan
    };

    Ok(vec![DirEntry {
        name,
        status,
        left: left_info,
        right: right_info,
        center: None,
        sub_entries: None,
        name_conflict: false,
    }])
}

/// Node-aware file comparison.
///
/// Classification order:
///
/// 1. Both sides address the identical node (only decidable when they share
///    one provider instance) → [`DirEntryStatus::Same`].
/// 2. Equal size and, when `compare_content` is set, equal content hash →
///    [`DirEntryStatus::Equal`]. With content comparison disabled, equal size
///    alone classifies as equal.
/// 3. Otherwise the sides differ and the modification dates decide: newer side
///    → `LeftNewer`/`RightNewer`, equal dates → the combined
///    [`DirEntryStatus::DIFFERENT`].
///
/// Unknown or unresolvable content is never assumed equal: a pair whose
/// hash cannot be computed on either side is classified like a differing
/// pair (step 3). Hashing uses node IDs on each side's own provider: the
/// left hash on `left_fs`, the right hash on `right_fs`.
#[allow(clippy::too_many_arguments)]
async fn compare_file_status_node<L, R>(
    left_fs: &L,
    right_fs: &R,
    same_provider: bool,
    left_root: &Path,
    left: &ScanEntry,
    right_root: &Path,
    right: &ScanEntry,
    config: &CompareConfig,
    cache: Option<&ContentCache>,
) -> Result<DirEntryStatus>
where
    L: NodeFileSystem<Nid = u64>,
    R: NodeFileSystem<Nid = u64>,
{
    // Step 1: identical node.
    if same_provider
        && entries_are_same_node(
            left_fs, left_root, left, right_fs, right_root, right,
        )
        .await
    {
        return Ok(DirEntryStatus::Same);
    }

    // Step 2: equal size and (when content is compared) equal content.
    // Unequal sizes skip hashing entirely: the content must differ.
    if left.meta.size == right.meta.size
        && content_equal_node(
            left_fs, right_fs, left_root, left, right_root, right, config,
            cache,
        )
        .await
    {
        return Ok(DirEntryStatus::Equal);
    }

    // Step 3: the sides differ; the newer modification date wins.
    Ok(newer_status(&left.meta.modified, &right.meta.modified))
}

/// Decide whether the pair's content can be established as equal.
///
/// With content comparison disabled, equal sizes are taken as equal
/// (the caller has already verified the sizes). Empty files are trivially
/// equal. A side whose node cannot be resolved or read stays without a
/// hash, which is reported as not equal — unknown content is never
/// assumed equal.
#[allow(clippy::too_many_arguments)]
async fn content_equal_node<L, R>(
    left_fs: &L,
    right_fs: &R,
    left_root: &Path,
    left: &ScanEntry,
    right_root: &Path,
    right: &ScanEntry,
    config: &CompareConfig,
    cache: Option<&ContentCache>,
) -> bool
where
    L: NodeFileSystem<Nid = u64>,
    R: NodeFileSystem<Nid = u64>,
{
    if !config.compare_content {
        return true;
    }

    // Empty files are always content-equal.
    if left.meta.size == 0 {
        return true;
    }

    // Equal sizes — resolve to node IDs and compare hashes, each side on
    // its own provider. A resolved link is hashed through its target.
    let left_path = left.content_path(left_root);
    let right_path = right.content_path(right_root);
    let left_label = left_fs.label();
    let right_label = right_fs.label();

    let left_id = left_fs.resolve_path(&left_path).await.ok();
    let right_id = right_fs.resolve_path(&right_path).await.ok();

    // Check the optional global cache first. Labels are taken per side,
    // but the cache itself is shared across the sides.
    if let Some(c) = cache {
        let left_cid = c.get(left_label, &left_path);
        let right_cid = c.get(right_label, &right_path);
        if matches!(
            (&left_cid, &right_cid),
            (Some(lc), Some(rc)) if lc.hash == rc.hash
        ) {
            return true;
        }
    }

    // Helper: get the hash for a file on its side's provider, checking
    // the node cache first, then computing and caching.
    async fn get_hash<N>(
        fs: &N,
        id: NodeId<u64>,
        node: &crate::node::Node,
    ) -> Option<blake3::Hash>
    where
        N: NodeFileSystem<Nid = u64>,
    {
        // Check if the node already has a cached hash.
        if let Some(cached) = node.cached_hash() {
            // Parse the hex string back to a blake3::Hash for comparison.
            return blake3::Hash::from_hex(cached).ok();
        }
        // Compute and cache on the provider.
        hash_and_cache_node(fs, id, FileId::new(*id.get()), node)
            .await
            .ok()
    }

    let left_hash = match left_id {
        Some(id) => match left_fs.get_node(id) {
            Ok(node) => get_hash(left_fs, id, &node).await,
            Err(_) => None,
        },
        None => None,
    };

    let right_hash = match right_id {
        Some(id) => match right_fs.get_node(id) {
            Ok(node) => get_hash(right_fs, id, &node).await,
            Err(_) => None,
        },
        None => None,
    };

    let (Some(lh), Some(rh)) = (left_hash, right_hash) else {
        return false;
    };

    // Store in the optional global cache.
    if let Some(c) = cache {
        let left_cid = ContentId::from_blake3(&left.meta, &lh);
        let right_cid = ContentId::from_blake3(&right.meta, &rh);
        c.insert(left_label, &left_path, left_cid);
        c.insert(right_label, &right_path, right_cid);
    }

    lh == rh
}

/// Return `true` when both scanned entries denote the identical node.
///
/// Identity is a matching `(device_id, inode)` pair; an unresolved
/// symbolic link is resolved to its final target first, so a link and
/// the node it points at are the same node. Callers must only consult
/// this when both sides are addressed on the same provider instance;
/// cross-provider pairs never classify as the same node.
async fn entries_are_same_node<L, R>(
    left_fs: &L,
    left_root: &Path,
    left: &ScanEntry,
    right_fs: &R,
    right_root: &Path,
    right: &ScanEntry,
) -> bool
where
    L: NodeFileSystem<Nid = u64>,
    R: NodeFileSystem<Nid = u64>,
{
    let Some(left_identity) =
        side_node_identity(left_fs, left_root, left).await
    else {
        return false;
    };
    let Some(right_identity) =
        side_node_identity(right_fs, right_root, right).await
    else {
        return false;
    };
    left_identity == right_identity
}

/// The `(device_id, inode)` identity of the node the side addresses,
/// following a symlink to its final target.
///
/// `None` when the provider exposes no identity metadata or the node
/// (chain) cannot be resolved. Regular entries are answered from the
/// scanned metadata without any additional I/O; so is a link whose
/// scan already resolved it, because the adopted metadata carries the
/// final target's identity.
async fn side_node_identity<N>(
    fs: &N,
    root: &Path,
    entry: &ScanEntry,
) -> Option<(u64, u64)>
where
    N: NodeFileSystem<Nid = u64>,
{
    let (device_id, inode) = match (entry.meta.device_id, entry.meta.inode) {
        (Some(device_id), Some(inode)) => (device_id, inode),
        // Providers without identity metadata never classify as the
        // identical node.
        _ => return None,
    };
    if !entry.meta.is_symlink || entry.resolved_path.is_some() {
        return Some((device_id, inode));
    }

    // An unresolved link is the identical node as its final target.
    let link_id = fs.resolve_path(&entry.content_path(root)).await.ok()?;
    let target_id = resolve_final_target(fs, link_id).await?;
    let target = fs.node_metadata(target_id).ok()?;
    match (target.device_id, target.inode) {
        (Some(device_id), Some(inode)) => Some((device_id, inode)),
        // Providers without identity metadata never classify as the
        // identical node.
        _ => None,
    }
}

/// Map two modification dates to the newer-side status bits.
///
/// Equal dates yield the combined [`DirEntryStatus::DIFFERENT`] bitmap,
/// which renders as `?` in the UIs.
fn newer_status<T: Ord>(left: &T, right: &T) -> DirEntryStatus {
    match left.cmp(right) {
        Ordering::Greater => DirEntryStatus::LeftNewer,
        Ordering::Less => DirEntryStatus::RightNewer,
        Ordering::Equal => DirEntryStatus::DIFFERENT,
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn scan_entry_to_info(entry: &ScanEntry) -> EntryInfo {
    EntryInfo {
        name: entry.name.clone(),
        path: entry.path.clone(),
        size: entry.meta.size,
        modified: entry.meta.modified.to_rfc3339(),
        is_dir: entry.meta.is_dir,
        is_symlink: entry.meta.is_symlink,
        hash: None,
    }
}

#[cfg(test)]
mod tests {
    use std::{env, path::Path};

    use chrono::{TimeZone, Utc};
    use tempfile::tempdir;

    use super::*;
    #[cfg(unix)]
    use crate::scan::MAX_SYMLINK_HOPS;
    use crate::{
        FsError, FsOperation, Provider, ZipFs, local::LocalFs, mockfs::MockFs,
    };

    #[test]
    fn summary_bucket_classifies_pure_orphans_and_aggregates() {
        assert_eq!(
            DirEntryStatus::LeftOrphan.summary_bucket(),
            SummaryBucket::Orphan
        );
        assert_eq!(
            DirEntryStatus::RightOrphan.summary_bucket(),
            SummaryBucket::Orphan
        );
        assert_eq!(DirEntryStatus::Same.summary_bucket(), SummaryBucket::Same);
        assert_eq!(
            DirEntryStatus::Equal.summary_bucket(),
            SummaryBucket::Same
        );
        assert_eq!(
            DirEntryStatus::DIFFERENT.summary_bucket(),
            SummaryBucket::Different
        );
        // A shared directory with an orphan in its subtree is not itself
        // an orphan; it counts as different.
        assert_eq!(
            (DirEntryStatus::Equal | DirEntryStatus::LeftOrphan)
                .summary_bucket(),
            SummaryBucket::Different
        );
    }

    #[test]
    fn summary_counts_partition_the_total() {
        // Aggregated directory bitmaps must be counted once, so the
        // buckets add up to the total.
        let counts = HashMap::from([
            (DirEntryStatus::Equal, 2),
            (DirEntryStatus::Same, 1),
            (DirEntryStatus::Equal | DirEntryStatus::LeftNewer, 1),
            (DirEntryStatus::Equal | DirEntryStatus::LeftOrphan, 1),
            (DirEntryStatus::LeftOrphan, 2),
            (DirEntryStatus::RightOrphan, 1),
        ]);
        let total: usize = counts.values().sum();
        let comparison = DirComparison {
            entries: vec![],
            counts,
            errors: vec![],
            warnings: Vec::new(),
        };
        assert_eq!(comparison.same_count(), 3);
        assert_eq!(comparison.different_count(), 2);
        assert_eq!(comparison.orphan_count(), 3);
        assert_eq!(
            comparison.same_count()
                + comparison.different_count()
                + comparison.orphan_count(),
            total
        );
    }

    #[test]
    fn status_swapped_flips_directions() {
        assert_eq!(
            DirEntryStatus::LeftNewer.swapped(),
            DirEntryStatus::RightNewer
        );
        assert_eq!(
            DirEntryStatus::RightNewer.swapped(),
            DirEntryStatus::LeftNewer
        );
        assert_eq!(
            DirEntryStatus::LeftOrphan.swapped(),
            DirEntryStatus::RightOrphan
        );
        assert_eq!(
            DirEntryStatus::RightOrphan.swapped(),
            DirEntryStatus::LeftOrphan
        );
        // Symmetric statuses stay as they are.
        assert_eq!(DirEntryStatus::Same.swapped(), DirEntryStatus::Same);
        assert_eq!(DirEntryStatus::Equal.swapped(), DirEntryStatus::Equal);
        assert_eq!(
            DirEntryStatus::DIFFERENT.swapped(),
            DirEntryStatus::DIFFERENT
        );
        // Aggregated bitmaps mirror bit by bit and the operation is an
        // involution.
        let agg = DirEntryStatus::Same
            | DirEntryStatus::LeftNewer
            | DirEntryStatus::RightOrphan;
        assert_eq!(
            agg.swapped(),
            DirEntryStatus::Same
                | DirEntryStatus::RightNewer
                | DirEntryStatus::LeftOrphan
        );
        assert_eq!(agg.swapped().swapped(), agg);
    }

    #[test]
    fn unresolvable_is_symmetric_and_buckets_as_different() {
        // Mirroring the sides cannot turn an unresolvable link into a
        // resolvable one; the bit stays put.
        assert_eq!(
            DirEntryStatus::Unresolvable.swapped(),
            DirEntryStatus::Unresolvable
        );
        assert_eq!(
            (DirEntryStatus::LeftOrphan | DirEntryStatus::Unresolvable)
                .swapped(),
            DirEntryStatus::RightOrphan | DirEntryStatus::Unresolvable
        );
        assert_eq!(
            DirEntryStatus::Unresolvable.summary_bucket(),
            SummaryBucket::Different
        );
        // A shared directory with an unresolvable link in its subtree is
        // not equal; it counts as different.
        assert_eq!(
            (DirEntryStatus::Equal | DirEntryStatus::Unresolvable)
                .summary_bucket(),
            SummaryBucket::Different
        );
    }

    #[test]
    fn every_single_bit_status_has_its_own_symbol() {
        assert_eq!(
            DirEntryStatus::Unresolvable.symbol(),
            ("¿", StatusColor::Different)
        );
        // Symbol and color role together identify the status, so no two
        // variants render indistinguishably.
        let mut symbols: Vec<(&str, StatusColor)> =
            DirEntryStatus::all_bit_names()
                .iter()
                .map(|name| {
                    DirEntryStatus::from_bit_name(name)
                        .unwrap_or_else(|| panic!("unknown bit name: {name}"))
                        .symbol()
                })
                .collect();
        let count = symbols.len();
        symbols.sort_unstable();
        symbols.dedup();
        assert_eq!(symbols.len(), count);
    }

    #[test]
    fn bit_names_round_trip() {
        let names = DirEntryStatus::all_bit_names();
        assert_eq!(names.len(), 7);
        for name in names {
            let status = DirEntryStatus::from_bit_name(name)
                .unwrap_or_else(|| panic!("unknown bit name: {name}"));
            assert_eq!(status.bit_name(), name);
        }
        assert_eq!(DirEntryStatus::from_bit_name("nope"), None);
    }

    fn side_info(path: &str, size: u64) -> EntryInfo {
        EntryInfo {
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            path: path.to_string(),
            size,
            modified: String::new(),
            is_dir: false,
            is_symlink: false,
            hash: None,
        }
    }

    #[test]
    fn comparison_swap_sides_mirrors_entries_counts_and_subtrees() {
        let sub = DirComparison {
            entries: vec![DirEntry {
                name: "inner.txt".to_string(),
                status: DirEntryStatus::LeftOrphan,
                left: Some(side_info("inner.txt", 7)),
                right: None,
                center: None,
                sub_entries: None,
                name_conflict: false,
            }],
            counts: HashMap::from([(DirEntryStatus::LeftOrphan, 1)]),
            errors: Vec::new(),
            warnings: Vec::new(),
        };
        let mut comparison = DirComparison {
            entries: vec![
                DirEntry {
                    name: "newer.txt".to_string(),
                    status: DirEntryStatus::RightNewer,
                    left: Some(side_info("newer.txt", 1)),
                    right: Some(side_info("newer.txt", 2)),
                    center: Some(side_info("ancestor/newer.txt", 1)),
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "dir".to_string(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(EntryInfo {
                        is_dir: true,
                        ..side_info("dir", 0)
                    }),
                    right: None,
                    center: None,
                    sub_entries: Some(Arc::new(sub)),
                    name_conflict: false,
                },
            ],
            counts: HashMap::from([
                (DirEntryStatus::RightNewer, 1),
                (DirEntryStatus::LeftOrphan, 1),
            ]),
            errors: Vec::new(),
            warnings: Vec::new(),
        };

        comparison.swap_sides();

        let newer = &comparison.entries[0];
        assert_eq!(newer.status, DirEntryStatus::LeftNewer);
        assert_eq!(newer.left.as_ref().unwrap().size, 2);
        assert_eq!(newer.right.as_ref().unwrap().size, 1);
        // The ancestor is not a compared side and stays untouched.
        assert_eq!(newer.center.as_ref().unwrap().path, "ancestor/newer.txt");

        let dir = &comparison.entries[1];
        assert_eq!(dir.status, DirEntryStatus::RightOrphan);
        assert!(dir.left.is_none());
        let swapped_sub = dir.sub_entries.as_ref().unwrap();
        let inner = &swapped_sub.entries[0];
        assert_eq!(inner.status, DirEntryStatus::RightOrphan);
        assert_eq!(inner.right.as_ref().unwrap().size, 7);
        assert_eq!(swapped_sub.counts[&DirEntryStatus::RightOrphan], 1);

        assert_eq!(comparison.counts[&DirEntryStatus::LeftNewer], 1);
        assert_eq!(comparison.counts[&DirEntryStatus::RightOrphan], 1);

        // Swapping a second time restores the original orientation.
        comparison.swap_sides();
        assert_eq!(comparison.entries[0].status, DirEntryStatus::RightNewer);
        assert_eq!(comparison.entries[0].left.as_ref().unwrap().size, 1);
    }

    fn make_test_dirs() -> (std::path::PathBuf, std::path::PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_compare_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        // Common file with same content.
        fs_err::create_dir_all(left.join("common")).unwrap();
        fs_err::create_dir_all(right.join("common")).unwrap();
        fs_err::write(left.join("same.txt"), "hello").unwrap();
        fs_err::write(right.join("same.txt"), "hello").unwrap();

        // Different content.
        fs_err::write(left.join("diff.txt"), "version 1").unwrap();
        fs_err::write(right.join("diff.txt"), "version 2").unwrap();

        // Left-only.
        fs_err::write(left.join("left_only.txt"), "only left").unwrap();

        // Right-only.
        fs_err::write(right.join("right_only.txt"), "only right").unwrap();

        // Common directory with files.
        fs_err::write(left.join("common/inner.txt"), "inner").unwrap();
        fs_err::write(right.join("common/inner.txt"), "inner").unwrap();

        (left, right)
    }

    #[test]
    fn status_symbols() {
        assert_eq!(DirEntryStatus::Same.symbol(), ("≡", StatusColor::Equal));
        assert_eq!(DirEntryStatus::Equal.symbol(), ("=", StatusColor::Equal));
        assert_eq!(
            DirEntryStatus::LeftNewer.symbol(),
            ("▶", StatusColor::Different)
        );
        assert_eq!(
            DirEntryStatus::RightNewer.symbol(),
            ("◀", StatusColor::Different)
        );
        assert_eq!(
            DirEntryStatus::LeftOrphan.symbol(),
            ("▶", StatusColor::Orphan)
        );
        assert_eq!(
            DirEntryStatus::RightOrphan.symbol(),
            ("◀", StatusColor::Orphan)
        );
        assert_eq!(
            DirEntryStatus::DIFFERENT.symbol(),
            ("?", StatusColor::Different)
        );
        // A multi-bit dir bitmap renders as the generic marker.
        assert_eq!(
            (DirEntryStatus::Equal | DirEntryStatus::LeftOrphan).symbol(),
            ("!", StatusColor::Different)
        );
    }

    #[test]
    fn status_display() {
        assert_eq!(DirEntryStatus::LeftOrphan.to_string(), "left_orphan");
        assert_eq!(
            DirEntryStatus::DIFFERENT.to_string(),
            "left_newer,right_newer"
        );
    }

    #[test]
    fn newer_status_maps_dates() {
        let older = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        let newer = Utc.timestamp_opt(1_700_000_001, 0).unwrap();
        assert_eq!(newer_status(&newer, &older), DirEntryStatus::LeftNewer);
        assert_eq!(newer_status(&older, &newer), DirEntryStatus::RightNewer);
        assert_eq!(newer_status(&older, &older), DirEntryStatus::DIFFERENT);
    }

    // -----------------------------------------------------------------------
    // Node-based compare tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn node_compare_detects_same_and_different() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");
        let cache = ContentCache::default_config();
        let config = CompareConfig::full();

        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &config,
            Some(&cache),
            None,
        )
        .await
        .unwrap();

        assert!(result.same_count() > 0);
        assert!(result.different_count() > 0);
        assert!(result.orphan_count() > 0);

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn node_compare_meta_data_only() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");
        let cache = ContentCache::default_config();
        let config = CompareConfig::meta_data_only();

        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &config,
            Some(&cache),
            None,
        )
        .await
        .unwrap();

        assert!(result.total() > 0);

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    // -----------------------------------------------------------------------
    // Node-identity tests
    // -----------------------------------------------------------------------

    #[cfg(unix)]
    #[tokio::test]
    async fn node_compare_classifies_hardlink_as_same() {
        let base = env::temp_dir()
            .join(format!("cocomo_hardlink_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        fs_err::write(left.join("twin.txt"), "identical").unwrap();
        fs_err::hard_link(left.join("twin.txt"), right.join("twin.txt"))
            .unwrap();

        let fs = LocalFs::new("hardlink");
        // Identity is decided before any content hashing, so even the
        // meta-data-only comparison classifies the hardlink pair.
        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &CompareConfig::meta_data_only(),
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(status_of(&result, "twin.txt"), Some(DirEntryStatus::Same));

        fs_err::remove_dir_all(&base).ok();
    }

    /// The same inode is only recognized as one node within a single
    /// provider instance; a cross-provider pair of hard links classifies
    /// as `Equal`, not `Same`.
    #[cfg(unix)]
    #[tokio::test]
    async fn pair_compare_cross_provider_hardlink_not_same() {
        let base = env::temp_dir()
            .join(format!("cocomo_xlink_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        fs_err::write(left.join("twin.txt"), "identical").unwrap();
        fs_err::hard_link(left.join("twin.txt"), right.join("twin.txt"))
            .unwrap();

        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");
        let result = compare_directories_pair_node(
            &left_fs,
            &right_fs,
            &left,
            &right,
            &CompareConfig::meta_data_only(),
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            status_of(&result, "twin.txt"),
            Some(DirEntryStatus::Equal)
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// With links preserved, a pair of links is compared by the target
    /// paths recorded in the links: equal recorded paths classify as
    /// equal, even though the links resolve to the identical final
    /// target.
    #[cfg(unix)]
    #[tokio::test]
    async fn preserved_links_with_equal_targets_classify_as_equal() {
        let base = env::temp_dir()
            .join(format!("cocomo_symid_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        fs_err::write(base.join("target.txt"), "target").unwrap();
        std::os::unix::fs::symlink("../target.txt", left.join("lnk")).unwrap();
        std::os::unix::fs::symlink("../target.txt", right.join("lnk"))
            .unwrap();

        let fs = LocalFs::new("symid");
        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &CompareConfig::meta_data_only(),
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(status_of(&result, "lnk"), Some(DirEntryStatus::Equal));

        fs_err::remove_dir_all(&base).ok();
    }

    /// Following links, two links that resolve to the same final
    /// target are the identical node.
    #[cfg(unix)]
    #[tokio::test]
    async fn followed_links_to_same_target_classify_as_same() {
        let base = env::temp_dir()
            .join(format!("cocomo_symid_follow_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        fs_err::write(base.join("target.txt"), "target").unwrap();
        std::os::unix::fs::symlink("../target.txt", left.join("lnk")).unwrap();
        std::os::unix::fs::symlink("../target.txt", right.join("lnk"))
            .unwrap();

        let fs = LocalFs::new("symid_follow");
        let config = CompareConfig {
            follow_links: true,
            ..CompareConfig::meta_data_only()
        };
        let result =
            compare_directories_node(&fs, &left, &right, &config, None, None)
                .await
                .unwrap();

        assert_eq!(status_of(&result, "lnk"), Some(DirEntryStatus::Same));

        fs_err::remove_dir_all(&base).ok();
    }

    // -----------------------------------------------------------------------
    // Copy-semantics link matrix tests
    //
    // They need real symlinks, so they only run on unix.
    // -----------------------------------------------------------------------

    /// A `meta_data_only` config with explicit link handling.
    #[cfg(unix)]
    fn link_config(follow_links: bool, preserve_links: bool) -> CompareConfig {
        CompareConfig {
            follow_links,
            preserve_links,
            ..CompareConfig::meta_data_only()
        }
    }

    #[cfg(unix)]
    fn sym(target: &str, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// Fresh `base/left` and `base/right` directories under a uniquely
    /// named temp base; returns `(base, left, right)`.
    #[cfg(unix)]
    fn make_link_fixture(
        tag: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_l{tag}_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);
        let left = base.join("left");
        let right = base.join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        (base, left, right)
    }

    /// With links preserved, a pair of links is typed by the links
    /// themselves and classified by the target paths recorded in them:
    /// different recorded paths classify by the modification dates, and
    /// even a link whose target is a directory never clashes by name.
    #[cfg(unix)]
    #[tokio::test]
    async fn preserved_links_with_different_targets_classify_by_dates() {
        let (base, left, right) = make_link_fixture("ldates");
        // Broken on both sides: classification must not resolve.
        sym("a.txt", &left.join("lnk"));
        sym("b.txt", &right.join("lnk"));
        // The left target is a directory, the right one a file; the
        // recorded strings still decide, so no name conflict arises.
        fs_err::create_dir(base.join("d")).unwrap();
        fs_err::write(base.join("f.txt"), "file").unwrap();
        sym("../d", &left.join("mixed"));
        sym("../f.txt", &right.join("mixed"));

        let fs = LocalFs::new("ldates");
        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &link_config(false, true),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        for name in ["lnk", "mixed"] {
            let rows = entries_named(&result, name);
            assert_eq!(
                rows.len(),
                1,
                "a pair of links must never split into a name conflict"
            );
            assert!(
                !rows[0].name_conflict,
                "`{name}` must not be flagged as a conflict"
            );
            assert!(
                rows[0].status.intersects(DirEntryStatus::DIFFERENT)
                    && !rows[0].status.intersects(DirEntryStatus::EQUAL),
                "different recorded targets must classify by the dates: {:?}",
                rows[0].status
            );
            assert!(
                !rows[0].status.intersects(DirEntryStatus::Unresolvable),
                "preserved links are never resolved: {:?}",
                rows[0].status
            );
        }

        fs_err::remove_dir_all(&base).ok();
    }

    /// When links are resolved, a pair is compared by its final target
    /// nodes: links to the same target are the identical node, distinct
    /// nodes with equal content are `Equal`, and a mixed pair of a link
    /// and a regular file follows the same file logic.
    #[cfg(unix)]
    #[tokio::test]
    async fn resolved_file_links_compare_their_final_targets() {
        let (base, left, right) = make_link_fixture("ltarget");
        // Two links to one and the same final target.
        fs_err::write(base.join("t1.txt"), "hello").unwrap();
        sym("../t1.txt", &left.join("twin"));
        sym("../t1.txt", &right.join("twin"));
        // Distinct final targets with equal content (both 5 bytes).
        fs_err::write(base.join("t2.txt"), "hello").unwrap();
        fs_err::write(base.join("t3.txt"), "hello").unwrap();
        sym("../t2.txt", &right.join("pair"));
        sym("../t3.txt", &left.join("pair"));
        // Mixed pair: a link on the left, a regular file on the right.
        sym("../t1.txt", &left.join("mixed"));
        fs_err::write(right.join("mixed"), "hello").unwrap();
        // Equal-size targets with different content.
        fs_err::write(base.join("u1.txt"), "aaaa").unwrap();
        fs_err::write(base.join("u2.txt"), "bbbb").unwrap();
        sym("../u1.txt", &left.join("content"));
        sym("../u2.txt", &right.join("content"));

        let fs = LocalFs::new("ltarget");
        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &link_config(false, false),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        assert_eq!(
            status_of(&result, "twin"),
            Some(DirEntryStatus::Same),
            "links to one final target are the identical node"
        );
        let pair = status_of(&result, "pair").expect("`pair` missing");
        assert!(
            pair.intersects(DirEntryStatus::Equal)
                && !pair.intersects(DirEntryStatus::Same),
            "distinct final targets must be equal, not the same: {pair:?}"
        );
        let mixed = status_of(&result, "mixed").expect("`mixed` missing");
        assert!(
            mixed.intersects(DirEntryStatus::Equal)
                && !mixed.intersects(DirEntryStatus::Same),
            "a link facing a regular file compares as a file pair: {mixed:?}"
        );
        assert_eq!(entries_named(&result, "mixed").len(), 1);
        // Metadata alone cannot see through to the differing content.
        assert_eq!(status_of(&result, "content"), Some(DirEntryStatus::Equal));

        // With content comparison, the hashes of the final targets
        // downgrade the pair.
        let config = CompareConfig {
            preserve_links: false,
            ..CompareConfig::full()
        };
        let result =
            compare_directories_node(&fs, &left, &right, &config, None, None)
                .await
                .unwrap();
        let content =
            status_of(&result, "content").expect("`content` missing");
        assert!(
            content.intersects(DirEntryStatus::DIFFERENT)
                && !content.intersects(DirEntryStatus::EQUAL),
            "differing final targets must classify as differing: {content:?}"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// When links are resolved, links to directories pair up as
    /// directories: two links to the identical directory are the
    /// identical node, and links to different directories are compared
    /// by the children of their targets.
    #[cfg(unix)]
    #[tokio::test]
    async fn resolved_dir_links_compare_by_children_and_identity() {
        let (base, left, right) = make_link_fixture("ldir");
        // `shared` is reached by both sides through their links; `subL`
        // has one child more than `subR`.
        fs_err::create_dir_all(base.join("shared")).unwrap();
        fs_err::write(base.join("shared/inner.txt"), "deep").unwrap();
        sym("../shared", &left.join("dlink"));
        sym("../shared", &right.join("dlink"));
        fs_err::create_dir_all(base.join("subL")).unwrap();
        fs_err::write(base.join("subL/one.txt"), "one").unwrap();
        fs_err::write(base.join("subL/extra.txt"), "x").unwrap();
        fs_err::create_dir_all(base.join("subR")).unwrap();
        fs_err::write(base.join("subR/one.txt"), "one").unwrap();
        sym("../subL", &left.join("d2"));
        sym("../subR", &right.join("d2"));

        let fs = LocalFs::new("ldir");
        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &link_config(true, true),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        // Both links resolve to one and the same directory node.
        let dlink = status_of(&result, "dlink").expect("`dlink` missing");
        assert!(
            dlink.intersects(DirEntryStatus::Same),
            "links to the identical directory are the identical node: \
             {dlink:?}"
        );
        assert_eq!(
            status_of(&result, "dlink/inner.txt"),
            Some(DirEntryStatus::Same),
            "the walked target's child is the identical node"
        );
        // Links to different directories compare by their children.
        let d2 = status_of(&result, "d2").expect("`d2` missing");
        assert!(
            !d2.intersects(DirEntryStatus::Same)
                && d2.intersects(
                    DirEntryStatus::Equal | DirEntryStatus::LeftOrphan
                ),
            "distinct target directories aggregate their children: {d2:?}"
        );
        assert_eq!(
            status_of(&result, "d2/one.txt"),
            Some(DirEntryStatus::Equal)
        );
        assert_eq!(
            status_of(&result, "d2/extra.txt"),
            Some(DirEntryStatus::LeftOrphan)
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// A resolved pair whose final targets are one and the same inode
    /// still classifies as `Equal`, not `Same`, when the sides come from
    /// different providers.
    #[cfg(unix)]
    #[tokio::test]
    async fn resolved_links_from_different_providers_are_never_same() {
        let (base, left, right) = make_link_fixture("lprov");
        // One inode, reached from both sides through a link.
        fs_err::write(left.join("target.txt"), "identical").unwrap();
        fs_err::hard_link(left.join("target.txt"), base.join("twin.txt"))
            .unwrap();
        sym("target.txt", &left.join("lnk.txt"));
        sym("../twin.txt", &right.join("lnk.txt"));

        // Two `LocalFs` instances are distinct providers, so the shared
        // inode may not produce a `Same` classification.
        let left_fs = LocalFs::new("lprov-left");
        let right_fs = LocalFs::new("lprov-right");
        let config = CompareConfig {
            follow_links: true,
            preserve_links: false,
            ..CompareConfig::full()
        };
        let result = compare_directories_pair_node(
            &left_fs, &right_fs, &left, &right, &config, None, None,
        )
        .await
        .unwrap();
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        let status = status_of(&result, "lnk.txt").expect("`lnk.txt` missing");
        assert!(
            status.intersects(DirEntryStatus::EQUAL),
            "the shared inode must be content-equal: {status:?}"
        );
        assert!(
            !status.contains(DirEntryStatus::Same),
            "identity is never established across providers: {status:?}"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    // -----------------------------------------------------------------------
    // Unresolvable link tests
    // -----------------------------------------------------------------------

    /// A link side whose chain never settles on a final target leaves the
    /// pair unclassifiable: one `Unresolvable` row carrying both sides.
    #[cfg(unix)]
    async fn assert_unresolvable_pairs(
        follow_links: bool,
        preserve_links: bool,
    ) {
        let (base, left, right) = make_link_fixture("lunres");
        // A pair of broken links.
        sym("../gone.txt", &left.join("broken"));
        sym("../gone.txt", &right.join("broken"));
        // A cycle on both sides.
        for side in [&left, &right] {
            sym("cycle-b", &side.join("cycle-a"));
            sym("cycle-a", &side.join("cycle-b"));
        }
        // Chains one hop longer than the resolution budget.
        fs_err::write(base.join("target.txt"), "target").unwrap();
        let long_chain = format!("chain{}", MAX_SYMLINK_HOPS + 1);
        for side in [&left, &right] {
            let mut prev = "../target.txt".to_string();
            for hop in 1..=MAX_SYMLINK_HOPS + 1 {
                let name = format!("chain{hop}");
                sym(&prev, &side.join(&name));
                prev = name;
            }
        }
        // A broken link without a counterpart on the other side.
        sym("../gone.txt", &left.join("alone"));

        let fs = LocalFs::new("lunres");
        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &link_config(follow_links, preserve_links),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        for name in ["broken", "cycle-a", "cycle-b", long_chain.as_str()] {
            let rows = entries_named(&result, name);
            assert_eq!(
                rows.len(),
                1,
                "`{name}` must be a single unclassifiable row"
            );
            assert_eq!(
                rows[0].status,
                DirEntryStatus::Unresolvable,
                "`{name}` must be unresolvable"
            );
            assert!(
                rows[0].left.is_some() && rows[0].right.is_some(),
                "both sides must be reported: {:?}",
                rows[0]
            );
            assert!(
                !rows[0].name_conflict,
                "an unresolvable pair is not a name conflict"
            );
        }
        assert_eq!(
            status_of(&result, "chain1"),
            Some(DirEntryStatus::Same),
            "a chain within the resolution budget still resolves"
        );
        assert_eq!(
            status_of(&result, "alone"),
            Some(DirEntryStatus::LeftOrphan),
            "a broken link without a counterpart stays an orphan"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// Every config that resolves links (follow links, or links not
    /// preserved) treats an unresolved chain the same way.
    #[cfg(unix)]
    #[tokio::test]
    async fn unresolvable_links_classify_as_unresolvable() {
        assert_unresolvable_pairs(true, false).await;
        assert_unresolvable_pairs(true, true).await;
        assert_unresolvable_pairs(false, false).await;
    }

    // -----------------------------------------------------------------------
    // Content-pass link policy tests
    // -----------------------------------------------------------------------

    /// The background content pass must run under the same link policy as
    /// the comparison it refines: a pair of links compared as links keeps
    /// its verdict, a pair compared through its final targets gets its
    /// target content hashed.
    #[cfg(unix)]
    #[tokio::test]
    async fn content_pass_mirrors_the_link_policy() {
        let (base, left, right) = make_link_fixture("lpass");
        // Equal-size files with different content.
        fs_err::write(left.join("t.txt"), "aaaa").unwrap();
        fs_err::write(right.join("t.txt"), "bbbb").unwrap();
        sym("t.txt", &left.join("lnk"));
        sym("t.txt", &right.join("lnk"));

        let fs = LocalFs::new("lpass");
        let progress = |_done, _total| {};

        // Preserved links: the pair of links is equal through its
        // recorded target, and the content pass leaves it alone.
        let preserved = compare_directories_node(
            &fs,
            &left,
            &right,
            &link_config(false, true),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(status_of(&preserved, "lnk"), Some(DirEntryStatus::Equal));
        let refined = compare_content_pair_node(
            &fs, &fs, &left, &right, false, preserved, None, None, &progress,
        )
        .await
        .unwrap();
        assert_eq!(
            status_of(&refined, "lnk"),
            Some(DirEntryStatus::Equal),
            "link content is the recorded target, not the target's content"
        );
        let file = status_of(&refined, "t.txt").expect("`t.txt` missing");
        assert!(
            file.intersects(DirEntryStatus::DIFFERENT)
                && !file.intersects(DirEntryStatus::EQUAL),
            "the regular file pair must still be refined: {file:?}"
        );

        // Resolved links: the pair is compared through its final targets,
        // so the content pass hashes those and finds a difference.
        let resolved = compare_directories_node(
            &fs,
            &left,
            &right,
            &link_config(false, false),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            status_of(&resolved, "lnk"),
            Some(DirEntryStatus::Equal),
            "meta data alone cannot tell the targets apart"
        );
        let refined = compare_content_pair_node(
            &fs, &fs, &left, &right, true, resolved, None, None, &progress,
        )
        .await
        .unwrap();
        let link = status_of(&refined, "lnk").expect("`lnk` missing");
        assert!(
            link.intersects(DirEntryStatus::DIFFERENT)
                && !link.intersects(DirEntryStatus::EQUAL),
            "resolved links must be hashed through their targets: {link:?}"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    // -----------------------------------------------------------------------
    // Link vs. directory clash tests
    // -----------------------------------------------------------------------

    /// A link and a directory that share a name clash whenever their
    /// effective types differ: both halves appear as orphan rows flagged
    /// as a name conflict, and the link half is never descended into.
    #[cfg(unix)]
    async fn assert_clashing_link_rows(follow: bool, preserve: bool) {
        let (base, left, right) = make_link_fixture("lclash");
        // A link to a file on the left, a real directory on the right.
        fs_err::write(base.join("file.txt"), "file content").unwrap();
        sym("../file.txt", &left.join("sub"));
        fs_err::create_dir(right.join("sub")).unwrap();
        fs_err::write(right.join("sub/x.txt"), "x").unwrap();

        let fs = LocalFs::new("lclash");
        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &link_config(follow, preserve),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        let rows = entries_named(&result, "sub");
        assert_eq!(rows.len(), 2, "both clash halves must be reported");
        assert_eq!(rows[0].status, DirEntryStatus::LeftOrphan);
        assert_eq!(rows[1].status, DirEntryStatus::RightOrphan);
        for row in &rows {
            assert!(
                row.name_conflict,
                "a link and a directory under one name clash: {row:?}"
            );
        }
        assert!(
            rows[0].sub_entries.is_none(),
            "the link half must not be descended into"
        );
        assert!(
            rows[1].sub_entries.is_some(),
            "the directory half is walked like any orphan directory"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// With links preserved the link is typed by itself (never a
    /// directory), so it clashes with the directory of the same name.
    #[cfg(unix)]
    #[tokio::test]
    async fn preserved_link_vs_dir_clashes() {
        assert_clashing_link_rows(false, true).await;
    }

    /// With links resolved the effective type of the final target decides:
    /// a link to a file still clashes with the directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn resolved_link_vs_dir_clash_uses_the_target_type() {
        assert_clashing_link_rows(true, false).await;
    }

    // -----------------------------------------------------------------------
    // Nested-tree tests
    // -----------------------------------------------------------------------

    /// Create `x/y/deep.txt` on both sides with identical-size,
    /// different-content payloads.
    fn make_nested_dirs() -> (std::path::PathBuf, std::path::PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_nested_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        fs_err::create_dir_all(left.join("x/y")).unwrap();
        fs_err::create_dir_all(right.join("x/y")).unwrap();
        fs_err::write(left.join("x/y/deep.txt"), "aaaaaaaaaa").unwrap();
        fs_err::write(right.join("x/y/deep.txt"), "bbbbbbbbbb").unwrap();

        (left, right)
    }

    /// Look up an entry by name in a comparison.
    fn find_entry<'a>(
        comp: &'a DirComparison,
        name: &str,
    ) -> Option<&'a DirEntry> {
        comp.entries.iter().find(|e| e.name == name)
    }

    /// Verify that the differing leaf and both enclosing directories carry
    /// the difference bits and that sub-comparisons are attached at every
    /// nesting level.
    fn check_nested_differences(comp: &DirComparison) {
        let x = find_entry(comp, "x").expect("top-level dir `x` missing");
        assert!(
            x.status.intersects(DirEntryStatus::DIFFERENT),
            "`x` should carry the subtree difference: {:?}",
            x.status
        );
        let sub_x = x
            .sub_entries
            .as_ref()
            .expect("sub comparison for `x` missing");
        let y = find_entry(sub_x, "y").expect("nested dir `x/y` missing");
        assert!(
            y.status.intersects(DirEntryStatus::DIFFERENT),
            "`x/y` should carry the subtree difference: {:?}",
            y.status
        );
        let sub_y = y
            .sub_entries
            .as_ref()
            .expect("sub comparison for `x/y` missing");
        let deep = find_entry(sub_y, "deep.txt")
            .expect("file `x/y/deep.txt` missing");
        assert!(
            deep.status.intersects(DirEntryStatus::DIFFERENT),
            "`x/y/deep.txt` should be a difference: {:?}",
            deep.status
        );
        assert!(!deep.status.intersects(DirEntryStatus::EQUAL));
    }

    #[tokio::test]
    async fn node_compare_detects_nested_differences() {
        let (left, right) = make_nested_dirs();
        let fs = LocalFs::new("test");
        let cache = ContentCache::default_config();
        let config = CompareConfig::full();

        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &config,
            Some(&cache),
            None,
        )
        .await
        .unwrap();

        check_nested_differences(&result);

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    // -----------------------------------------------------------------------
    // Orphan subtree tests
    // -----------------------------------------------------------------------

    /// Create a fixture where orphan directories nest further entries:
    /// a shared dir containing a left-only subdir, a multi-level left-only
    /// dir, a right-only dir, and a dir-vs-file name clash.
    fn make_orphan_dirs() -> (std::path::PathBuf, std::path::PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_orphan_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        // Shared dir containing a left-only sub-dir with a nested file.
        fs_err::create_dir_all(left.join("shared/lo-sub/deeper")).unwrap();
        fs_err::create_dir_all(right.join("shared")).unwrap();
        fs_err::write(left.join("shared/lo-sub/deeper/f.txt"), "f").unwrap();

        // Multi-level orphan dir at the root.
        fs_err::create_dir_all(left.join("lo-dir/inner")).unwrap();
        fs_err::write(left.join("lo-dir/inner/g.txt"), "g").unwrap();

        // Right-only dir with a nested file.
        fs_err::create_dir_all(right.join("ro-dir")).unwrap();
        fs_err::write(right.join("ro-dir/h.txt"), "h").unwrap();

        (left, right)
    }

    /// Verify that the whole subtree of an orphan directory is compared and
    /// classified as orphan on the owning side.
    fn check_orphan_subtrees(comp: &DirComparison) {
        for path in [
            "lo-dir",
            "lo-dir/inner",
            "lo-dir/inner/g.txt",
            "shared/lo-sub",
            "shared/lo-sub/deeper",
            "shared/lo-sub/deeper/f.txt",
        ] {
            assert_eq!(
                status_of(comp, path),
                Some(DirEntryStatus::LeftOrphan),
                "`{path}` should be left-only"
            );
        }
        for path in ["ro-dir", "ro-dir/h.txt"] {
            assert_eq!(
                status_of(comp, path),
                Some(DirEntryStatus::RightOrphan),
                "`{path}` should be right-only"
            );
        }

        // The orphan directory itself keeps its single orphan bit even
        // though its subtree is now compared.
        let lo = find_entry(comp, "lo-dir").expect("`lo-dir` missing");
        assert_eq!(lo.status, DirEntryStatus::LeftOrphan);
        assert!(
            lo.sub_entries.is_some(),
            "orphan subtree should be attached"
        );
    }

    #[tokio::test]
    async fn node_compare_walks_into_orphan_dirs() {
        let (left, right) = make_orphan_dirs();
        let fs = LocalFs::new("test");
        let cache = ContentCache::default_config();
        let config = CompareConfig::full();

        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &config,
            Some(&cache),
            None,
        )
        .await
        .unwrap();

        check_orphan_subtrees(&result);

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    /// A paired directory aggregates the orphan bits of its subtree into
    /// its own bitmap, the aggregation propagates through every parent
    /// level, and a fully identical directory pair stays `Equal`.
    #[tokio::test]
    async fn node_compare_flags_dirs_containing_orphans() {
        let base = env::temp_dir()
            .join(format!("cocomo_orphan_flag_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        // Paired dir whose only difference is a new left-only file.
        fs_err::create_dir_all(left.join("shared")).unwrap();
        fs_err::create_dir_all(right.join("shared")).unwrap();
        fs_err::write(left.join("shared/same.txt"), "same").unwrap();
        fs_err::write(right.join("shared/same.txt"), "same").unwrap();
        fs_err::write(left.join("shared/new.txt"), "new").unwrap();

        // Orphan three levels down: every parent must carry the bit.
        fs_err::create_dir_all(left.join("nest/a/b")).unwrap();
        fs_err::create_dir_all(right.join("nest/a/b")).unwrap();
        fs_err::write(left.join("nest/a/b/deep-new.txt"), "d").unwrap();

        // Fully identical paired dir stays `Equal`.
        fs_err::create_dir_all(left.join("equal")).unwrap();
        fs_err::create_dir_all(right.join("equal")).unwrap();
        fs_err::write(left.join("equal/e.txt"), "e").unwrap();
        fs_err::write(right.join("equal/e.txt"), "e").unwrap();

        // A shared empty dir is `Equal` as well.
        fs_err::create_dir_all(left.join("empty")).unwrap();
        fs_err::create_dir_all(right.join("empty")).unwrap();

        let fs = LocalFs::new("test");
        let config = CompareConfig::full();

        let result =
            compare_directories_node(&fs, &left, &right, &config, None, None)
                .await
                .unwrap();

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        let shared_orphan = DirEntryStatus::Equal | DirEntryStatus::LeftOrphan;
        assert_eq!(
            status_of(&result, "shared"),
            Some(shared_orphan),
            "dir with an orphan-only change should aggregate the bit"
        );
        assert_eq!(
            status_of(&result, "shared").unwrap().symbol(),
            ("!", StatusColor::Different),
            "a multi-bit dir bitmap renders as the generic marker"
        );
        assert_eq!(
            status_of(&result, "shared/same.txt"),
            Some(DirEntryStatus::Equal)
        );
        assert_eq!(
            status_of(&result, "shared/new.txt"),
            Some(DirEntryStatus::LeftOrphan)
        );
        for path in ["nest", "nest/a", "nest/a/b"] {
            assert_eq!(
                status_of(&result, path),
                Some(shared_orphan),
                "`{path}` should carry the orphan aggregation"
            );
        }
        assert_eq!(
            status_of(&result, "equal"),
            Some(DirEntryStatus::Equal),
            "untouched dir must stay equal"
        );
        assert_eq!(
            status_of(&result, "equal/e.txt"),
            Some(DirEntryStatus::Equal)
        );
        assert_eq!(
            status_of(&result, "empty"),
            Some(DirEntryStatus::Equal),
            "a shared empty dir is equal"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    // -----------------------------------------------------------------------
    // File-vs-directory clash tests
    // -----------------------------------------------------------------------

    /// Look up all top-level entries with the given name.
    fn entries_named<'a>(
        comp: &'a DirComparison,
        name: &str,
    ) -> Vec<&'a DirEntry> {
        comp.entries.iter().filter(|e| e.name == name).collect()
    }

    /// A file and a directory that share a name are never compared
    /// against each other: both halves appear as orphan rows, the file
    /// half is not descended into, and the directory half is walked like
    /// any other orphan directory.
    #[tokio::test]
    async fn node_compare_reports_file_dir_clash_as_orphans() {
        let base = env::temp_dir()
            .join(format!("cocomo_clash_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        // Left: file `clash`, directory `dir-clash` with a nested file.
        fs_err::create_dir_all(left.join("dir-clash/inner")).unwrap();
        fs_err::write(left.join("clash"), "i am a file").unwrap();
        fs_err::write(left.join("dir-clash/inner/n.txt"), "n").unwrap();

        // Right: directory `clash` with a nested file, file `dir-clash`.
        fs_err::create_dir_all(right.join("clash")).unwrap();
        fs_err::write(right.join("clash/m.txt"), "m").unwrap();
        fs_err::write(right.join("dir-clash"), "i am a file").unwrap();

        let fs = LocalFs::new("test");
        let config = CompareConfig::meta_data_only();

        let result =
            compare_directories_node(&fs, &left, &right, &config, None, None)
                .await
                .unwrap();

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

        // `clash`: a left-only file row and a right-only directory row.
        let clash = entries_named(&result, "clash");
        assert_eq!(clash.len(), 2, "both clash halves must be reported");
        assert_eq!(clash[0].status, DirEntryStatus::LeftOrphan);
        assert!(
            clash[0].left.as_ref().is_some_and(|i| !i.is_dir),
            "left half should be a file"
        );
        assert!(clash[0].right.is_none(), "left half must not pair up");
        assert!(
            clash[0].sub_entries.is_none(),
            "the colliding file must not be descended into"
        );
        assert_eq!(clash[1].status, DirEntryStatus::RightOrphan);
        assert!(
            clash[1].right.as_ref().is_some_and(|i| i.is_dir),
            "right half should be a directory"
        );
        assert!(clash[1].left.is_none(), "right half must not pair up");

        // The directory half is walked like any other orphan directory.
        let sub_clash = clash[1]
            .sub_entries
            .as_ref()
            .expect("subtree of the orphan directory half missing");
        assert_eq!(
            status_of(sub_clash, "m.txt"),
            Some(DirEntryStatus::RightOrphan)
        );

        // The mirrored clash (`dir-clash`) behaves the same on the other
        // side: left-only directory with subtree, right-only file.
        let dir_clash = entries_named(&result, "dir-clash");
        assert_eq!(dir_clash.len(), 2);
        assert_eq!(dir_clash[0].status, DirEntryStatus::LeftOrphan);
        let sub_dir = dir_clash[0]
            .sub_entries
            .as_ref()
            .expect("subtree of the orphan directory half missing");
        assert_eq!(
            status_of(sub_dir, "inner/n.txt"),
            Some(DirEntryStatus::LeftOrphan)
        );
        assert_eq!(dir_clash[1].status, DirEntryStatus::RightOrphan);
        assert!(dir_clash[1].sub_entries.is_none());

        // All four clash rows count as orphans; none as differences.
        assert_eq!(
            result.orphan_count(),
            4,
            "both clash halves must count as orphans"
        );
        assert_eq!(result.different_count(), 0);

        fs_err::remove_dir_all(&base).ok();
    }

    // -----------------------------------------------------------------------
    // Pair (two-provider) compare tests
    // -----------------------------------------------------------------------

    /// Recursively collect `(path, status)` pairs, joining entry names
    /// with `/`.
    fn flat_statuses(
        comp: &DirComparison,
        prefix: &str,
        out: &mut Vec<(String, DirEntryStatus)>,
    ) {
        for entry in &comp.entries {
            let path = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{prefix}/{}", entry.name)
            };
            out.push((path.clone(), entry.status));
            if let Some(sub) = &entry.sub_entries {
                flat_statuses(sub, &path, out);
            }
        }
    }

    /// Look up the status of an entry by its `/`-separated relative path.
    fn status_of(comp: &DirComparison, path: &str) -> Option<DirEntryStatus> {
        let parts: Vec<&str> = path.split('/').collect();
        let mut comp = comp;
        for (i, part) in parts.iter().enumerate() {
            let entry = comp.entries.iter().find(|e| e.name == *part)?;
            if i + 1 == parts.len() {
                return Some(entry.status);
            }
            comp = &**entry.sub_entries.as_ref()?;
        }
        None
    }

    /// Build a fixture pair `(left, right)` under a fresh temp dir: an
    /// equal file, a same-size different-content file, a size-differing
    /// pair, one orphan per side, and a nested directory pair whose child
    /// differs.
    fn make_pair_fixture() -> (std::path::PathBuf, std::path::PathBuf) {
        let base = env::temp_dir()
            .join(format!("cocomo_pair_parity_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("left");
        let right = base.join("right");

        fs_err::create_dir_all(left.join("common")).unwrap();
        fs_err::create_dir_all(right.join("common")).unwrap();
        fs_err::write(left.join("same.txt"), "hello").unwrap();
        fs_err::write(right.join("same.txt"), "hello").unwrap();
        fs_err::write(left.join("diff.txt"), "version 1").unwrap();
        fs_err::write(right.join("diff.txt"), "version 2").unwrap();
        fs_err::write(left.join("tol.txt"), [b'x'; 10]).unwrap();
        fs_err::write(right.join("tol.txt"), [b'x'; 11]).unwrap();
        fs_err::write(left.join("l-only.txt"), "only left").unwrap();
        fs_err::write(right.join("r-only.txt"), "only right").unwrap();
        fs_err::write(left.join("common/inner.txt"), "aaaaaaaaaa").unwrap();
        fs_err::write(right.join("common/inner.txt"), "bbbbbbbbbb").unwrap();

        (left, right)
    }

    /// A compare across two provider instances must yield exactly the
    /// same (path, status) pairs as the same compare on one shared
    /// provider, including entries nested in subdirectories.
    #[tokio::test]
    async fn pair_compare_matches_single_fs_compare() {
        let (left, right) = make_pair_fixture();
        let config = CompareConfig::full();

        let single_fs = LocalFs::new("single");
        let single_cache = ContentCache::default_config();
        let single = compare_directories_node(
            &single_fs,
            &left,
            &right,
            &config,
            Some(&single_cache),
            None,
        )
        .await
        .unwrap();

        let left_fs = LocalFs::new("left");
        let right_fs = LocalFs::new("right");
        let pair_cache = ContentCache::default_config();
        let pair = compare_directories_pair_node(
            &left_fs,
            &right_fs,
            &left,
            &right,
            &config,
            Some(&pair_cache),
            None,
        )
        .await
        .unwrap();

        let mut single_flat = Vec::new();
        flat_statuses(&single, "", &mut single_flat);
        let mut pair_flat = Vec::new();
        flat_statuses(&pair, "", &mut pair_flat);
        assert_eq!(single_flat, pair_flat);

        assert!(pair.errors.is_empty(), "errors: {:?}", pair.errors);
        assert!(pair.same_count() > 0);
        assert!(pair.different_count() > 0);
        assert!(pair.orphan_count() > 0);

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    /// A pair compare with the right side on a `MockFs` tree must
    /// classify every pair on its own provider, and an injected stream
    /// error on the right side must degrade to a difference instead of
    /// panicking.
    #[tokio::test]
    async fn pair_compare_cross_provider_mockfs_vs_localfs() {
        let base = env::temp_dir()
            .join(format!("cocomo_pair_cross_{}", std::process::id()));
        let _ = fs_err::remove_dir_all(&base);

        let left = base.join("local");
        fs_err::create_dir_all(left.join("d")).unwrap();
        fs_err::write(left.join("same.txt"), "hello").unwrap();
        fs_err::write(left.join("diff.txt"), "version 1").unwrap();
        fs_err::write(left.join("tol.txt"), [b'x'; 10]).unwrap();
        fs_err::write(left.join("l-only.txt"), "only left").unwrap();
        fs_err::write(left.join("d/inner.txt"), "aaaaaaaaaa").unwrap();

        let mirror = MockFs::new("mirror")
            .with_dir("/mirror")
            .with_file("/mirror/same.txt", "hello")
            .with_file("/mirror/diff.txt", "version 2")
            .with_file("/mirror/tol.txt", [b'x'; 11])
            .with_file("/mirror/r-only.txt", "only right")
            .with_dir("/mirror/d")
            .with_file("/mirror/d/inner.txt", "bbbbbbbbbb");

        let left_fs = LocalFs::new("local");
        let config = CompareConfig::full();

        let result = compare_directories_pair_node(
            &left_fs,
            &mirror,
            &left,
            Path::new("/mirror"),
            &config,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
        assert_eq!(
            status_of(&result, "same.txt"),
            Some(DirEntryStatus::Equal)
        );
        let diff = status_of(&result, "diff.txt").expect("`diff.txt` missing");
        assert!(
            diff.intersects(DirEntryStatus::DIFFERENT),
            "same-size differing content should carry newer-side bits: \
             {diff:?}"
        );
        assert!(!diff.intersects(DirEntryStatus::EQUAL));
        let tol = status_of(&result, "tol.txt").expect("`tol.txt` missing");
        assert!(tol.intersects(DirEntryStatus::DIFFERENT));
        assert!(!tol.intersects(DirEntryStatus::EQUAL));
        assert_eq!(
            status_of(&result, "l-only.txt"),
            Some(DirEntryStatus::LeftOrphan)
        );
        assert_eq!(
            status_of(&result, "r-only.txt"),
            Some(DirEntryStatus::RightOrphan)
        );
        let inner =
            status_of(&result, "d/inner.txt").expect("`d/inner.txt` missing");
        assert!(inner.intersects(DirEntryStatus::DIFFERENT));

        // The same tree, but with a stream error injected on the equal
        // file: its hash cannot be computed on the right provider, so the
        // pair must degrade to a difference instead of panicking.
        let mirror_err = MockFs::new("mirror-err")
            .with_dir("/mirror")
            .with_file("/mirror/same.txt", "hello")
            .with_file("/mirror/diff.txt", "version 2")
            .with_file("/mirror/tol.txt", [b'x'; 11])
            .with_file("/mirror/r-only.txt", "only right")
            .with_dir("/mirror/d")
            .with_file("/mirror/d/inner.txt", "bbbbbbbbbb")
            .with_stream_error(
                "/mirror/same.txt",
                FsError::Io {
                    operation: FsOperation::Read,
                    path: "/mirror/same.txt".into(),
                    message: "injected read failure".to_owned(),
                },
            );

        let result2 = compare_directories_pair_node(
            &left_fs,
            &mirror_err,
            &left,
            Path::new("/mirror"),
            &config,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(result2.errors.is_empty(), "errors: {:?}", result2.errors);
        let degraded =
            status_of(&result2, "same.txt").expect("`same.txt` missing");
        assert!(
            degraded.intersects(DirEntryStatus::DIFFERENT),
            "unknown content must not be assumed equal: {degraded:?}"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    // -----------------------------------------------------------------------
    // Cancellation tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn cancelled_token_aborts_comparison() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");
        let token = CancellationToken::new();
        token.cancel();

        let result = compare_directories_node(
            &fs,
            &left,
            &right,
            &CompareConfig::meta_data_only(),
            None,
            Some(&token),
        )
        .await;

        assert!(matches!(result, Err(FsError::Cancelled)));
        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    // -----------------------------------------------------------------------
    // Background content pass tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn content_pass_refines_equal_size_pairs() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");

        // Metadata alone cannot tell `diff.txt` apart: same size, so it
        // is marked `Equal` by the first pass.
        let comparison = compare_directories_node(
            &fs,
            &left,
            &right,
            &CompareConfig::meta_data_only(),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            status_of(&comparison, "diff.txt"),
            Some(DirEntryStatus::Equal)
        );

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = events.clone();
        let refined = compare_content_pair_node(
            &fs,
            &fs,
            &left,
            &right,
            // The fixture's comparison runs with the default link
            // handling (links preserved, not resolved).
            false,
            comparison,
            None,
            None,
            &move |done, total| sink.lock().unwrap().push((done, total)),
        )
        .await
        .unwrap();

        // The same-size pair with different content is downgraded; the
        // genuinely equal file keeps its status.
        let downgraded =
            status_of(&refined, "diff.txt").expect("`diff.txt` missing");
        assert!(
            downgraded.intersects(DirEntryStatus::DIFFERENT),
            "differing content should downgrade to the newer-side bits: \
             {downgraded:?}"
        );
        assert!(!downgraded.intersects(DirEntryStatus::EQUAL));
        assert_eq!(
            status_of(&refined, "same.txt"),
            Some(DirEntryStatus::Equal)
        );
        // The status counts follow the refinement (`common` is a shared
        // directory that stays `Equal`).
        assert_eq!(refined.counts.get(&DirEntryStatus::Equal), Some(&2));
        assert_eq!(refined.different_count(), 1);

        // Progress starts at zero and ends at the candidate total (the
        // two shared files; the orphan pair is not a candidate).
        let events = events.lock().unwrap();
        assert_eq!(events.first(), Some(&(0, 2)));
        assert_eq!(events.last(), Some(&(2, 2)));

        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn content_pass_honours_cancellation() {
        let (left, right) = make_test_dirs();
        let fs = LocalFs::new("test");
        let comparison = compare_directories_node(
            &fs,
            &left,
            &right,
            &CompareConfig::meta_data_only(),
            None,
            None,
        )
        .await
        .unwrap();

        let token = CancellationToken::new();
        token.cancel();
        let result = compare_content_pair_node(
            &fs,
            &fs,
            &left,
            &right,
            false,
            comparison,
            None,
            Some(&token),
            &|_done, _total| {},
        )
        .await;

        assert!(matches!(result, Err(FsError::Cancelled)));
        fs_err::remove_dir_all(left.parent().unwrap()).ok();
    }

    fn traversal_zip(dir: &Path) -> std::path::PathBuf {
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
    async fn comparison_surfaces_and_deduplicates_zip_warnings() {
        let dir = tempdir().unwrap();
        let provider =
            Provider::Zip(ZipFs::open(traversal_zip(dir.path())).unwrap());

        let result = compare_directories_node(
            &provider,
            Path::new("/"),
            Path::new("/"),
            &CompareConfig::default(),
            None,
            None,
        )
        .await
        .unwrap();

        // Both sides scan the same archive, so each rejected entry is
        // reported once rather than twice.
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
        for warning in &result.warnings {
            assert_eq!(warning.provider, provider.label());
        }
    }
}
