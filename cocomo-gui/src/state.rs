// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Application state for the GUI.
//!
//! The [`AppState`] entity holds the left and right comparison endpoints
//! and the results of the comparison. It provides methods to load and
//! compare directories asynchronously, and the UI observes this entity
//! for updates.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

use cocomo_lib::{
    CancellationToken, CompareConfig, ContentCache, CopyOptions,
    DirComparison, DirEntry, DirEntryStatus, Endpoint, FsPair, NodeFileSystem,
    ScanWarning, SessionConfig, SessionSettings, SessionType,
    TransferAction, TransferItem, compare_content_pair_node,
    compare_defaults, compare_directories_node,
    compare_directories_pair_node, copy_defaults, execute_transfers,
    filter::{FilterSet, compile_name_filters},
    resolve_copy_options, resolve_final_target, resolve_follow_links,
    sanitize_name,
};
use gpui::{App, Context, FocusHandle, SharedString};
use serde::{Deserialize, Serialize};

use crate::{
    color::Side,
    log::{self, LogLevel},
};

// ---------------------------------------------------------------------------
// Sorting
// ---------------------------------------------------------------------------

/// Column a table sort is keyed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    /// Comparison status (groups identical, different, and orphan entries).
    ///
    /// Not offered by the pane headers (which sort by name, size, and
    /// date), but kept for callers that order by comparison outcome.
    #[allow(dead_code)]
    Status,
    /// Entry name, case-insensitive.
    Name,
    /// Left-side size; entries missing on the left are ordered by their
    /// right-side size.
    SizeLeft,
    /// Right-side size; entries missing on the right are ordered by their
    /// left-side size.
    SizeRight,
    /// Left-side modification time; entries missing on the left are
    /// ordered by their right-side time.
    DateLeft,
    /// Right-side modification time; entries missing on the right are
    /// ordered by their left-side time.
    DateRight,
}

// ---------------------------------------------------------------------------
// Display filters
// ---------------------------------------------------------------------------

/// Coarse category an entry belongs to for display filtering.
///
/// The three categories cover every [`DirEntryStatus`] bitmap; because an
/// aggregated directory bitmap can match more than one mask, the category
/// is resolved by precedence (see [`status_category`]) so the filter
/// toggles and the status-bar summary counts always agree on where an
/// entry is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusCategory {
    /// Entry matches on both sides.
    Same,
    /// Entry exists on both sides but differs in content or state.
    Different,
    /// Entry exists on only one side.
    Orphan,
}

/// Map an entry status to its display-filter category.
///
/// A status bitmap can intersect several masks (an aggregated directory
/// carries, e.g., `Equal | LeftOrphan`), so the most informative category
/// wins with precedence Different > Orphan > Same: a state the user can
/// act on outranks one-sided content, which in turn outranks equality.
pub fn status_category(status: &DirEntryStatus) -> StatusCategory {
    if status
        .intersects(DirEntryStatus::DIFFERENT | DirEntryStatus::Unresolvable)
    {
        StatusCategory::Different
    } else if status.intersects(DirEntryStatus::ORPHAN) {
        StatusCategory::Orphan
    } else {
        StatusCategory::Same
    }
}

/// A status group whose visibility the View menu toggles.
///
/// Mirrors the TUI's filter rows: an umbrella target (identical,
/// different, orphan) covers both of its side-specific sub-bits, a sub
/// target covers one side. Umbrella state is derived from the show-mask
/// (checked with `contains`, never stored), so a partial umbrella — one
/// sub-bit shown, its sibling hidden — reads as filtered out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusFilter {
    /// Entries that are identical or equal (umbrella over both equal
    /// bits).
    Equal,
    /// Entries that differ, either side newer (umbrella over both
    /// direction bits).
    Different,
    /// The left side has the newer modification date.
    LeftNewer,
    /// The right side has the newer modification date.
    RightNewer,
    /// Entries that exist on only one side (umbrella over both orphan
    /// bits).
    Orphans,
    /// Entries that exist only on the left side.
    LeftOnly,
    /// Entries that exist only on the right side.
    RightOnly,
}

impl StatusFilter {
    /// The show-mask bits this toggle controls.
    pub fn mask(self) -> DirEntryStatus {
        match self {
            Self::Equal => DirEntryStatus::EQUAL,
            // An unresolvable link is a difference like any other, so
            // the "different" umbrella covers its bit too.
            Self::Different => {
                DirEntryStatus::DIFFERENT | DirEntryStatus::Unresolvable
            }
            Self::LeftNewer => DirEntryStatus::LeftNewer,
            Self::RightNewer => DirEntryStatus::RightNewer,
            Self::Orphans => DirEntryStatus::ORPHAN,
            Self::LeftOnly => DirEntryStatus::LeftOrphan,
            Self::RightOnly => DirEntryStatus::RightOrphan,
        }
    }

    /// Whether the given show-mask currently displays this status group.
    pub fn is_shown(self, show_statuses: DirEntryStatus) -> bool {
        show_statuses.contains(self.mask())
    }

    /// The show-mask after toggling this group: an umbrella sets or
    /// clears both sub-bits together, a sub target flips its one bit.
    pub fn toggle(self, show_statuses: DirEntryStatus) -> DirEntryStatus {
        if self.is_shown(show_statuses) {
            show_statuses.difference(self.mask())
        } else {
            show_statuses.union(self.mask())
        }
    }
}

/// A named display-filter combination offered by the toolbar's preset
/// picker.
///
/// Each preset maps to exactly one [`DisplayFilters`] value and to a
/// glyph in `resources/icons` that previews the combination: two columns
/// of dots (left and right side) colored by entry state — red newer,
/// gray older, blue orphan, hollow identical.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterPreset {
    /// Every category is visible.
    All,
    /// Same and different entries, no orphans.
    NoOrphans,
    /// Different and orphan entries, no identical ones.
    NoSame,
    /// Only entries that exist on both sides and differ.
    DiffNoOrphans,
    /// Only entries that match on both sides.
    SameOnly,
    /// Only entries that exist on one side.
    OrphansOnly,
    /// Only entries whose left side is the newer one.
    LeftNewer,
    /// Only entries whose right side is the newer one.
    RightNewer,
    /// Only entries that exist on the left side only.
    LeftOrphans,
    /// Only entries that exist on the right side only.
    RightOrphans,
    /// Left-newer entries plus left-only orphans.
    LeftNewerAndOrphans,
    /// Right-newer entries plus right-only orphans.
    RightNewerAndOrphans,
}

impl FilterPreset {
    /// Every preset in menu order.
    pub const ALL: [Self; 12] = [
        Self::All,
        Self::NoOrphans,
        Self::NoSame,
        Self::DiffNoOrphans,
        Self::SameOnly,
        Self::OrphansOnly,
        Self::LeftNewer,
        Self::RightNewer,
        Self::LeftOrphans,
        Self::RightOrphans,
        Self::LeftNewerAndOrphans,
        Self::RightNewerAndOrphans,
    ];

    /// Label shown in the preset menu and on the toolbar trigger.
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All entries",
            Self::NoOrphans => "No orphans",
            Self::NoSame => "No identical",
            Self::DiffNoOrphans => "Differences only",
            Self::SameOnly => "Identical only",
            Self::OrphansOnly => "Orphans only",
            Self::LeftNewer => "Left newer",
            Self::RightNewer => "Right newer",
            Self::LeftOrphans => "Left orphans",
            Self::RightOrphans => "Right orphans",
            Self::LeftNewerAndOrphans => "Left newer and orphans",
            Self::RightNewerAndOrphans => "Right newer and orphans",
        }
    }

    /// Asset paths of the preset's two-column glyph, one SVG per color
    /// layer, in bottom-to-top stacking order (`older`, `newer`,
    /// `orphan`, `same`).
    ///
    /// Multi-color glyphs are shipped as one layer file per color, all
    /// sharing the composite's viewBox, so stacking them reproduces the
    /// full icon (see `resources/icons/README.md`). Single-color glyphs
    /// are a single layer. [`Self::All`] has no custom glyph and yields
    /// an empty slice.
    pub fn icon_layers(self) -> &'static [&'static str] {
        match self {
            Self::All => &[],
            Self::NoOrphans => &[
                "icons/no-orphans/older.svg",
                "icons/no-orphans/newer.svg",
                "icons/no-orphans/same.svg",
            ],
            Self::NoSame => &[
                "icons/no-same/older.svg",
                "icons/no-same/newer.svg",
                "icons/no-same/orphan.svg",
            ],
            Self::DiffNoOrphans => &[
                "icons/diff-no-orphans/older.svg",
                "icons/diff-no-orphans/newer.svg",
            ],
            Self::SameOnly => &["icons/same-only.svg"],
            Self::OrphansOnly => &["icons/orphans-only.svg"],
            Self::LeftNewer => {
                &["icons/left-newer/older.svg", "icons/left-newer/newer.svg"]
            }
            Self::RightNewer => {
                &["icons/right-newer/older.svg", "icons/right-newer/newer.svg"]
            }
            Self::LeftOrphans => &["icons/left-orphans.svg"],
            Self::RightOrphans => &["icons/right-orphans.svg"],
            Self::LeftNewerAndOrphans => &[
                "icons/left-newer-and-orphans/older.svg",
                "icons/left-newer-and-orphans/newer.svg",
                "icons/left-newer-and-orphans/orphan.svg",
            ],
            Self::RightNewerAndOrphans => &[
                "icons/right-newer-and-orphans/older.svg",
                "icons/right-newer-and-orphans/newer.svg",
                "icons/right-newer-and-orphans/orphan.svg",
            ],
        }
    }

    /// The display filters this preset selects.
    pub fn filters(self) -> DisplayFilters {
        let show_statuses = match self {
            Self::All => DirEntryStatus::all(),
            Self::NoOrphans => DirEntryStatus::all() ^ DirEntryStatus::ORPHAN,
            Self::NoSame => DirEntryStatus::all() ^ DirEntryStatus::EQUAL,
            Self::DiffNoOrphans => {
                DirEntryStatus::DIFFERENT | DirEntryStatus::Unresolvable
            }
            Self::SameOnly => DirEntryStatus::EQUAL,
            Self::OrphansOnly => DirEntryStatus::ORPHAN,
            Self::LeftNewer => DirEntryStatus::LeftNewer,
            Self::RightNewer => DirEntryStatus::RightNewer,
            Self::LeftOrphans => DirEntryStatus::LeftOrphan,
            Self::RightOrphans => DirEntryStatus::RightOrphan,
            Self::LeftNewerAndOrphans => {
                DirEntryStatus::LeftNewer | DirEntryStatus::LeftOrphan
            }
            Self::RightNewerAndOrphans => {
                DirEntryStatus::RightNewer | DirEntryStatus::RightOrphan
            }
        };
        DisplayFilters {
            show_statuses,
            show_hidden: true,
        }
    }

    /// The preset whose status mask equals `filters`, or `None` when the
    /// current combination is one the picker cannot express. Hidden
    /// display is not part of a preset, so it does not affect matching.
    pub fn matching(filters: &DisplayFilters) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| {
            preset.filters().show_statuses == filters.show_statuses
        })
    }
}

/// Which entry statuses the table displays.
///
/// The mask is the set of status bits to show; an entry is visible when
/// its status bitmap intersects the mask. Filters are display-only: the
/// underlying comparison and the summary counts of hidden categories stay
/// intact, so toggling a filter is always reversible without
/// re-comparing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayFilters {
    /// The set of status bits to show.
    pub show_statuses: DirEntryStatus,
    /// Whether dot-prefixed entries appear in the table.
    pub show_hidden: bool,
}

impl Default for DisplayFilters {
    fn default() -> Self {
        Self {
            show_statuses: DirEntryStatus::all(),
            show_hidden: true,
        }
    }
}

impl DisplayFilters {
    /// Whether `entry` appears in the table under these filters.
    ///
    /// For directory entries this reads the aggregated bitmap, so a dir
    /// survives a "differences only" filter exactly when its subtree
    /// carries a shown status bit. Dot-prefixed entries drop out when
    /// hidden items are off.
    pub fn shows_entry(&self, entry: &DirEntry) -> bool {
        if !self.show_hidden && entry.name.starts_with('.') {
            return false;
        }
        !entry.status.intersection(self.show_statuses).is_empty()
    }
}

// ---------------------------------------------------------------------------
// Sorting
// ---------------------------------------------------------------------------

/// Compute the display order (indices into `entries`) for one tree level.
///
/// Entries hidden by `filters` or rejected by `name_filter` are excluded
/// outright. Directories always pass the name filter so the tree stays
/// navigable; the pattern applies to files. Directories precede the files
/// of their level in both directions: the sort key reorders within the
/// directory and file groups but never scatters a branch through the file
/// list, so sorting cannot destroy the tree structure. For the size and
/// date keys an entry missing the sorted side falls back to the other
/// side's value, so orphans are ordered by the size and date they
/// actually have; only an entry missing on both sides sorts last. Ties
/// break on name, which keeps the order stable and predictable across
/// re-sorts.
fn compute_display_order(
    entries: &[DirEntry],
    key: SortKey,
    descending: bool,
    filters: &DisplayFilters,
    name_filter: Option<&FilterSet>,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len())
        .filter(|&i| entry_visible(&entries[i], filters, name_filter))
        .collect();
    order.sort_by(|&a, &b| {
        let (ea, eb) = (&entries[a], &entries[b]);
        // Dirs-first is a structural grouping, not a sort: it is not
        // affected by `descending`, so even a descending sort cannot
        // interleave the files into the directory run.
        let group = entry_is_dir(eb).cmp(&entry_is_dir(ea));
        let ord = match key {
            SortKey::Status => {
                apply_direction(ea.status.cmp(&eb.status), descending)
            }
            SortKey::Name => {
                apply_direction(name_cmp(&ea.name, &eb.name), descending)
            }
            SortKey::SizeLeft => option_cmp(
                sort_size(ea, true),
                sort_size(eb, true),
                descending,
            ),
            SortKey::SizeRight => option_cmp(
                sort_size(ea, false),
                sort_size(eb, false),
                descending,
            ),
            SortKey::DateLeft => option_cmp(
                sort_modified(ea, true),
                sort_modified(eb, true),
                descending,
            ),
            SortKey::DateRight => option_cmp(
                sort_modified(ea, false),
                sort_modified(eb, false),
                descending,
            ),
        };
        group.then(ord).then_with(|| name_cmp(&ea.name, &eb.name))
    });
    order
}

/// Whether `entry` appears in the table under the status and name filters.
fn entry_visible(
    entry: &DirEntry,
    filters: &DisplayFilters,
    name_filter: Option<&FilterSet>,
) -> bool {
    if !filters.shows_entry(entry) {
        return false;
    }
    match name_filter {
        // The wildcard pattern matches file names only; hiding a
        // directory would cut its (possibly matching) children out of
        // the tree.
        Some(filter) if !entry_is_dir(entry) => {
            filter.passes(&entry.name, &entry.status)
        }
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Tree rows
// ---------------------------------------------------------------------------

/// One visible row of the mirrored tree panes.
///
/// The folder view renders the *current subtree*: rows of the root
/// comparison plus, below every expanded directory, the rows of its
/// `sub_entries` comparison. Both panes render the same row list, so
/// mirrored rows align by construction.
#[derive(Clone, Debug)]
pub(crate) struct TreeRow {
    /// Comparison owning the entry; `None` is the root comparison.
    parent: Option<Arc<DirComparison>>,
    /// Index of the entry within its owning comparison.
    entry_index: usize,
    /// Tree depth (0 for rows of the current comparison root).
    depth: usize,
    /// Path of the entry relative to the comparison root.
    path: String,
}

impl TreeRow {
    /// Tree depth of this row (0 at the comparison root).
    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    /// Path of the entry relative to the comparison root, used as the
    /// expansion key.
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// A root-level row pointing at `entry_index`, for tests.
    #[cfg(test)]
    pub(crate) fn new_for_test(entry_index: usize, path: &str) -> Self {
        Self {
            parent: None,
            entry_index,
            depth: 0,
            path: path.to_string(),
        }
    }
}

/// Whether either side of the entry is a directory.
fn entry_is_dir(entry: &DirEntry) -> bool {
    entry.left.as_ref().is_some_and(|l| l.is_dir)
        || entry.right.as_ref().is_some_and(|r| r.is_dir)
}

/// The expansion key of an entry: its side path relative to the
/// comparison root, preferring the left side.
fn entry_tree_path(entry: &DirEntry) -> String {
    entry
        .left
        .as_ref()
        .map(|l| l.path.clone())
        .or_else(|| entry.right.as_ref().map(|r| r.path.clone()))
        .unwrap_or_else(|| entry.name.clone())
}

/// Sort, filter, and expansion settings shared by every tree level.
struct TreeWalk<'a> {
    key: SortKey,
    descending: bool,
    filters: &'a DisplayFilters,
    name_filter: Option<&'a FilterSet>,
    expanded: &'a HashSet<String>,
}

/// Flatten the expanded subtree into display rows, depth-first.
///
/// Each level is filtered and sorted on its own, so a filter hides
/// matching rows at every depth and an expanded directory's children
/// follow the same order rules as their parent level.
fn compute_tree_rows(
    comparison: &DirComparison,
    key: SortKey,
    descending: bool,
    filters: &DisplayFilters,
    name_filter: Option<&FilterSet>,
    expanded: &HashSet<String>,
) -> Vec<TreeRow> {
    let walk = TreeWalk {
        key,
        descending,
        filters,
        name_filter,
        expanded,
    };
    let mut rows = Vec::new();
    collect_tree_rows(None, &comparison.entries, 0, &walk, &mut rows);
    rows
}

fn collect_tree_rows(
    parent: Option<&Arc<DirComparison>>,
    entries: &[DirEntry],
    depth: usize,
    walk: &TreeWalk<'_>,
    rows: &mut Vec<TreeRow>,
) {
    for entry_index in compute_display_order(
        entries,
        walk.key,
        walk.descending,
        walk.filters,
        walk.name_filter,
    ) {
        let entry = &entries[entry_index];
        let path = entry_tree_path(entry);
        rows.push(TreeRow {
            parent: parent.cloned(),
            entry_index,
            depth,
            path: path.clone(),
        });
        if entry_is_dir(entry)
            && walk.expanded.contains(&path)
            && let Some(sub) = &entry.sub_entries
        {
            collect_tree_rows(Some(sub), &sub.entries, depth + 1, walk, rows);
        }
    }
}

/// Insert the tree paths of every directory in `comparison`, recursing
/// through the preloaded subtrees. `depth` bounds the recursion (`0`
/// unlimited); directories at level `depth` are still expanded.
fn collect_dir_paths(
    comparison: &DirComparison,
    depth: usize,
    out: &mut HashSet<String>,
) {
    for entry in &comparison.entries {
        if entry_is_dir(entry) {
            out.insert(entry_tree_path(entry));
            if depth > 1
                && let Some(sub) = &entry.sub_entries
            {
                collect_dir_paths(sub, depth - 1, out);
            }
        }
    }
}

/// Reverse `ord` when sorting descending.
fn apply_direction(ord: Ordering, descending: bool) -> Ordering {
    if descending { ord.reverse() } else { ord }
}

/// Case-insensitive name ordering.
fn name_cmp(a: &str, b: &str) -> Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
}

/// Compare optional side values; a missing side always sorts last.
fn option_cmp<T: Ord>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => apply_direction(x.cmp(&y), descending),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn side_size(entry: &DirEntry, left: bool) -> Option<u64> {
    let side = if left { &entry.left } else { &entry.right };
    side.as_ref().map(|s| s.size)
}

/// The size to order by: the requested side's, falling back to the other
/// side so an orphan is ordered by the size it has instead of being
/// pinned to the end of its level.
fn sort_size(entry: &DirEntry, left: bool) -> Option<u64> {
    side_size(entry, left).or_else(|| side_size(entry, !left))
}

fn side_modified(entry: &DirEntry, left: bool) -> Option<&str> {
    let side = if left { &entry.left } else { &entry.right };
    side.as_ref().map(|s| s.modified.as_str())
}

/// The modified time to order by; like [`sort_size`], an orphan falls
/// back to the side that exists.
fn sort_modified(entry: &DirEntry, left: bool) -> Option<&str> {
    side_modified(entry, left).or_else(|| side_modified(entry, !left))
}

/// Absolute endpoints for an entry's two sides.
///
/// An entry's side `path` is relative to the comparison root, so it is
/// joined onto the root to obtain the absolute endpoint; a side missing
/// the entry falls back to the entry name.
pub(crate) fn entry_endpoints(
    entry: &DirEntry,
    left_root: &Endpoint,
    right_root: &Endpoint,
) -> (Endpoint, Endpoint) {
    let left = left_root.join(
        entry
            .left
            .as_ref()
            .map_or(entry.name.as_str(), |l| l.path.as_str()),
    );
    let right = right_root.join(
        entry
            .right
            .as_ref()
            .map_or(entry.name.as_str(), |r| r.path.as_str()),
    );
    (left, right)
}

/// Resolve one endpoint that addresses a symbolic link to its final
/// target.
///
/// Returns the endpoint located at the final target and whether that
/// node is a directory, or `None` when the endpoint addresses something
/// other than a link or its chain never settles on a final target
/// (broken link, cycle, or a chain longer than the resolution budget).
async fn resolve_link_endpoint(
    endpoint: &Endpoint,
) -> Option<(Endpoint, bool)> {
    let fs = endpoint.fs();
    let id = fs.resolve_path(endpoint.path()).await.ok()?;
    let node = fs.get_node(id).ok()?;
    if !node.kind().is_symlink() {
        return None;
    }
    let target_id = resolve_final_target(fs, id).await?;
    let target = fs.get_node(target_id).ok()?;
    let is_dir = target.metadata().is_dir;
    Some((endpoint.with_path(target.path().to_path_buf()), is_dir))
}

/// Resolve an endpoint pair for opening a new comparison view on it.
///
/// When both sides address links they are replaced by their final
/// targets — also when both resolve to the same node — so the new view
/// shows the nodes a copy operation would produce. If either side is
/// not a link or cannot be resolved, the pair is returned unchanged
/// (and `both_dirs` is `false`), so callers always have a usable pair.
pub(crate) async fn resolve_open_pair(
    left: Endpoint,
    right: Endpoint,
) -> (Endpoint, Endpoint, bool) {
    let Some((left_target, left_dir)) = resolve_link_endpoint(&left).await
    else {
        return (left, right, false);
    };
    let Some((right_target, right_dir)) = resolve_link_endpoint(&right).await
    else {
        return (left, right, false);
    };
    (left_target, right_target, left_dir && right_dir)
}

/// One entered directory of the paired navigation, with the per-side
/// relative path segments.
///
/// A side's `path` is relative to the current comparison root and the two
/// sides may address the same entry through different paths, so each step
/// records both segments. The label is the entry name shown in the
/// breadcrumb.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavStep {
    /// Entry name, used as the breadcrumb label.
    pub label: SharedString,
    /// Left-side relative path segment.
    pub left: String,
    /// Right-side relative path segment.
    pub right: String,
}

/// The compared endpoints at a given navigation depth.
///
/// Pure helper over the session roots and the entered steps, so endpoint
/// recomputation is testable without triggering a comparison load.
fn endpoints_at_depth(
    root_left: &Endpoint,
    root_right: &Endpoint,
    steps: &[NavStep],
) -> (Endpoint, Endpoint) {
    let mut left = root_left.clone();
    let mut right = root_right.clone();
    for step in steps {
        left = left.join(&step.left);
        right = right.join(&step.right);
    }
    (left, right)
}

/// Build the navigation step recorded for entering `entry`.
fn nav_step_for(entry: &DirEntry) -> NavStep {
    NavStep {
        label: entry.name.as_str().into(),
        left: entry
            .left
            .as_ref()
            .map_or(entry.name.as_str(), |l| l.path.as_str())
            .to_string(),
        right: entry
            .right
            .as_ref()
            .map_or(entry.name.as_str(), |r| r.path.as_str())
            .to_string(),
    }
}

/// A restorable navigation position in the session's back/forward
/// history: the compared base-folder pair and the directories entered
/// below it.
#[derive(Clone, Debug)]
struct HistoryEntry {
    root_left: Endpoint,
    root_right: Endpoint,
    nav_steps: Vec<NavStep>,
}

/// Which side(s) a "set as base folder" command re-roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseSide {
    /// Re-root the left side only.
    Left,
    /// Re-root the right side only.
    Right,
    /// Re-root both sides at the selected entry.
    Both,
}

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
fn collect_sync_items(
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

// ---------------------------------------------------------------------------
// Folder merge
// ---------------------------------------------------------------------------

/// How one path relates across the three sides of a folder merge.
///
/// Derived from two ancestor comparisons (ancestor↔left and
/// ancestor↔right): a path only one side changed can be taken from that
/// side; a path both sides changed differently is a conflict.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MergeRowStatus {
    /// All three sides agree, or neither side changed it.
    Unchanged,
    /// Only the left differs from the ancestor: safe to take left.
    TakeLeft,
    /// Only the right differs from the ancestor: safe to take right.
    TakeRight,
    /// Both sides changed the path and they disagree: a conflict.
    Conflict,
}

/// Whether an ancestor-comparison status means "this side changed the
/// path": a difference or an orphan (added/removed) both count.
fn side_changed(status: Option<DirEntryStatus>) -> bool {
    status.is_some_and(|s| !s.intersects(DirEntryStatus::EQUAL))
}

/// Derive per-path merge statuses from the two ancestor comparisons.
///
/// `left_changes` and `right_changes` map a path to its status in the
/// ancestor↔side comparison (absent means the side matches the ancestor).
/// `both_changed` reports whether the direct left↔right comparison also
/// finds the two sides disagreeing on the path, which turns a
/// both-changed path into a conflict rather than a coincidental match.
pub(crate) fn derive_merge_status(
    left_changes: &HashMap<String, DirEntryStatus>,
    right_changes: &HashMap<String, DirEntryStatus>,
    both_changed: &mut impl FnMut(&str) -> bool,
) -> HashMap<String, MergeRowStatus> {
    let mut out = HashMap::new();
    let paths: HashSet<&String> =
        left_changes.keys().chain(right_changes.keys()).collect();
    for path in paths {
        let left = side_changed(left_changes.get(path).copied());
        let right = side_changed(right_changes.get(path).copied());
        let status = match (left, right) {
            (false, false) => MergeRowStatus::Unchanged,
            (true, false) => MergeRowStatus::TakeLeft,
            (false, true) => MergeRowStatus::TakeRight,
            (true, true) => {
                if both_changed(path) {
                    MergeRowStatus::Conflict
                } else {
                    // Both sides changed the path the same way; there is
                    // nothing to reconcile.
                    MergeRowStatus::Unchanged
                }
            }
        };
        out.insert(path.clone(), status);
    }
    out
}

/// Collect the paths whose status is not plain equality from a
/// comparison, keyed by the entry's tree path (already root-relative).
fn collect_changes(
    comparison: &DirComparison,
    out: &mut HashMap<String, DirEntryStatus>,
) {
    for entry in &comparison.entries {
        if !entry.status.intersects(DirEntryStatus::EQUAL) {
            out.insert(entry_tree_path(entry), entry.status);
        }
        if let Some(sub) = &entry.sub_entries {
            collect_changes(sub, out);
        }
    }
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

/// Application state that holds the comparison results.
pub struct AppState {
    /// Focus handle for keyboard navigation.
    focus_handle: FocusHandle,
    /// Window title.
    title: SharedString,
    /// Left-side endpoint (directory).
    left: Endpoint,
    /// Right-side endpoint (directory).
    right: Endpoint,
    /// Comparison result, or `None` if not yet loaded.
    comparison: Option<DirComparison>,
    /// Active column sort key.
    sort_key: SortKey,
    /// Whether the active sort is descending.
    sort_descending: bool,
    /// Visible tree rows (root entries plus the expanded subtrees).
    ///
    /// All row access and selection goes through this list so sorting,
    /// filtering, and expansion never reorder the underlying comparison
    /// data.
    tree_rows: Vec<TreeRow>,
    /// Root-relative paths of the directories expanded in place.
    expanded: HashSet<String>,
    /// Which entry categories the table displays.
    filters: DisplayFilters,
    /// Selected row index in display order (the cursor).
    selected_index: usize,
    /// Paths of additionally selected rows (multi-select, e.g. Select
    /// all entries). The cursor row is highlighted through
    /// `selected_index`, not this set.
    selected_paths: HashSet<String>,
    /// Whether a comparison or transfer is currently in progress.
    loading: bool,
    /// Label for the in-flight operation, shown while `loading`.
    busy_label: Option<SharedString>,
    /// Outcome of the last completed transfer, shown until the next
    /// navigation or operation.
    notice: Option<SharedString>,
    /// Error message, if any.
    error: Option<String>,
    /// Session root of the left side; the breadcrumb starts here.
    root_left: Endpoint,
    /// Session root of the right side.
    root_right: Endpoint,
    /// Directories entered since the session roots, oldest first.
    nav_steps: Vec<NavStep>,
    /// Per-session comparison settings.
    settings: SessionSettings,
    /// Current name-filter pattern shown in the toolbar's Filters combo.
    ///
    /// Kept apart from the settings history so an empty (cleared) filter
    /// does not pollute the history list.
    filter_current: Option<String>,
    /// Compiled form of `filter_current`, applied to file rows during
    /// display-order computation.
    name_filter: Option<FilterSet>,
    /// Session type.
    session_type: SessionType,
    /// Ancestor endpoint of a folder merge session (`DirMerge`).
    center: Option<Endpoint>,
    /// Per-path merge status derived from the ancestor comparisons of a
    /// folder merge; empty until both ancestor scans complete.
    merge_status: HashMap<String, MergeRowStatus>,
    /// Monotonic counter that invalidates results of stopped or
    /// superseded comparison loads.
    load_revision: u64,
    /// Cancellation token of the in-flight comparison, if any.
    cancel_token: Option<CancellationToken>,
    /// Hash cache shared by the metadata scan, the background content
    /// pass, and later reloads of this session.
    content_cache: Arc<ContentCache>,
    /// Back/forward history of compared base-folder pairs, oldest first.
    history: Vec<HistoryEntry>,
    /// Position of the current state within `history`.
    history_pos: usize,
}

/// Format one scan warning for logs and status notices, escaping control
/// characters in the provider label and rejected entry name.
fn format_scan_warning(warning: &ScanWarning) -> String {
    format!(
        "provider `{}` skipped rejected entry `{}`",
        sanitize_name(&warning.provider),
        sanitize_name(&warning.entry),
    )
}

/// The history entry recorded for a freshly opened session root pair.
fn initial_history(left: &Endpoint, right: &Endpoint) -> Vec<HistoryEntry> {
    vec![HistoryEntry {
        root_left: left.clone(),
        root_right: right.clone(),
        nav_steps: Vec::new(),
    }]
}

// TODO: remove this
#[allow(dead_code)]
impl AppState {
    /// Create a new application state for the given endpoints.
    pub fn new(
        left: Endpoint,
        right: Endpoint,
        title: SharedString,
        cx: &mut Context<Self>,
    ) -> Self {
        let history = initial_history(&left, &right);
        Self {
            focus_handle: cx.focus_handle(),
            title,
            left: left.clone(),
            right: right.clone(),
            comparison: None,
            sort_key: SortKey::Name,
            sort_descending: false,
            tree_rows: Vec::new(),
            expanded: HashSet::new(),
            filters: DisplayFilters::default(),
            selected_index: 0,
            selected_paths: HashSet::new(),
            loading: false,
            busy_label: None,
            notice: None,
            error: None,
            root_left: left,
            root_right: right,
            nav_steps: Vec::new(),
            settings: SessionSettings::default(),
            filter_current: None,
            name_filter: None,
            session_type: SessionType::DirCompare,
            center: None,
            merge_status: HashMap::new(),
            load_revision: 0,
            cancel_token: None,
            content_cache: Arc::new(ContentCache::default_config()),
            history,
            history_pos: 0,
        }
    }

    /// Create a new application state from a session config whose
    /// endpoints were rebuilt from the config's provider refs.
    pub fn from_config(
        config: &SessionConfig,
        left: Endpoint,
        right: Endpoint,
        center: Option<Endpoint>,
        title: SharedString,
        cx: &mut Context<Self>,
    ) -> Self {
        let history = initial_history(&left, &right);
        let filter_current = config.settings.name_filter.last().cloned();
        let name_filter = compile_name_filters(
            filter_current.as_deref().unwrap_or(""),
            &config.settings.filter_rules,
        );
        // A sync session only ever acts on rows that differ, so the
        // same-content categories start (and stay) hidden.
        let filters = if config.session_type == SessionType::DirSync {
            DisplayFilters {
                show_statuses: DirEntryStatus::all()
                    .difference(DirEntryStatus::EQUAL),
                ..DisplayFilters::default()
            }
        } else {
            DisplayFilters::default()
        };
        Self {
            focus_handle: cx.focus_handle(),
            title,
            left: left.clone(),
            right: right.clone(),
            comparison: None,
            sort_key: SortKey::Name,
            sort_descending: false,
            tree_rows: Vec::new(),
            expanded: HashSet::new(),
            filters,
            selected_index: 0,
            selected_paths: HashSet::new(),
            loading: false,
            busy_label: None,
            notice: None,
            error: None,
            root_left: left,
            root_right: right,
            nav_steps: Vec::new(),
            settings: config.settings.clone(),
            filter_current,
            name_filter,
            session_type: config.session_type,
            center,
            merge_status: HashMap::new(),
            load_revision: 0,
            cancel_token: None,
            content_cache: Arc::new(ContentCache::default_config()),
            history,
            history_pos: 0,
        }
    }

    // -----------------------------------------------------------------------
    // Public accessors
    // -----------------------------------------------------------------------

    /// Return the focus handle for keyboard navigation.
    pub fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// Return the window title.
    pub fn title(&self) -> &SharedString {
        &self.title
    }

    /// Return the left-side endpoint.
    pub fn left(&self) -> &Endpoint {
        &self.left
    }

    /// Return the right-side endpoint.
    pub fn right(&self) -> &Endpoint {
        &self.right
    }

    /// Return the comparison result, if loaded.
    pub fn comparison(&self) -> Option<&DirComparison> {
        self.comparison.as_ref()
    }

    /// Return the selected row index in display order.
    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Return the active column sort key.
    pub fn sort_key(&self) -> SortKey {
        self.sort_key
    }

    /// Whether the active sort is descending.
    pub fn is_sort_descending(&self) -> bool {
        self.sort_descending
    }

    /// Return the active display filters.
    pub fn filters(&self) -> DisplayFilters {
        self.filters
    }

    /// Whether dot-prefixed entries appear in the table.
    pub fn show_hidden(&self) -> bool {
        self.filters.show_hidden
    }

    /// Whether the selected entry is a directory on either side, for the
    /// View menu's tree-command enabled state.
    pub fn selected_is_dir(&self) -> bool {
        self.selected_entry().is_some_and(|e| {
            e.left.as_ref().is_some_and(|l| l.is_dir)
                || e.right.as_ref().is_some_and(|r| r.is_dir)
        })
    }

    /// Return the directories entered since the session roots.
    pub fn nav_steps(&self) -> &[NavStep] {
        &self.nav_steps
    }

    /// Return the left session root (the breadcrumb's first crumb).
    pub fn root_left(&self) -> &Endpoint {
        &self.root_left
    }

    /// Return the right session root.
    pub fn root_right(&self) -> &Endpoint {
        &self.root_right
    }

    /// Return the label for the in-flight operation, if any.
    pub fn busy_label(&self) -> Option<&str> {
        self.busy_label.as_deref()
    }

    /// Return the outcome of the last completed transfer, if any.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Whether a comparison is currently in progress.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Return the error message, if any.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Return the entry at a display-order position, if any.
    pub fn entry_at(&self, display_index: usize) -> Option<&DirEntry> {
        let row = self.tree_rows.get(display_index)?;
        let entries = match &row.parent {
            Some(sub) => &sub.entries,
            None => &self.comparison.as_ref()?.entries,
        };
        entries.get(row.entry_index)
    }

    /// Return the tree row at a display-order position, if any.
    pub(crate) fn row_at(&self, display_index: usize) -> Option<&TreeRow> {
        self.tree_rows.get(display_index)
    }

    /// Whether the directory with this root-relative path is expanded.
    pub fn is_expanded(&self, path: &str) -> bool {
        self.expanded.contains(path)
    }

    /// Return the currently selected entry, if any.
    pub fn selected_entry(&self) -> Option<&DirEntry> {
        self.entry_at(self.selected_index)
    }

    /// Whether the selected entry exists on the left, so its left path
    /// can be copied to the clipboard.
    pub fn can_copy_path_left(&self) -> bool {
        self.selected_entry()
            .is_some_and(|entry| entry.left.is_some())
    }

    /// Whether the selected entry exists on the right, so its right path
    /// can be copied to the clipboard.
    pub fn can_copy_path_right(&self) -> bool {
        self.selected_entry()
            .is_some_and(|entry| entry.right.is_some())
    }

    /// Display path of the selected entry's left side, for the clipboard.
    /// `None` when the entry is an orphan missing on the left.
    pub fn selected_left_path(&self) -> Option<String> {
        if !self.can_copy_path_left() {
            return None;
        }
        let entry = self.selected_entry()?;
        let (left, _) = entry_endpoints(entry, &self.left, &self.right);
        Some(left.display())
    }

    /// Display path of the selected entry's right side, for the clipboard.
    /// `None` when the entry is an orphan missing on the right.
    pub fn selected_right_path(&self) -> Option<String> {
        if !self.can_copy_path_right() {
            return None;
        }
        let entry = self.selected_entry()?;
        let (_, right) = entry_endpoints(entry, &self.left, &self.right);
        Some(right.display())
    }

    /// Return the number of visible tree rows.
    pub fn entry_count(&self) -> usize {
        self.tree_rows.len()
    }

    /// Summary counts over the visible (filtered) rows, so the status
    /// bar describes what the panes actually show.
    pub fn visible_summary(&self) -> StatusSummary {
        StatusSummary::from_entries(
            (0..self.tree_rows.len()).filter_map(|i| self.entry_at(i)),
        )
    }

    /// Return the session type.
    #[allow(dead_code)]
    pub fn session_type(&self) -> SessionType {
        self.session_type
    }

    /// The ancestor endpoint of a folder merge session, if any.
    pub fn center(&self) -> Option<&Endpoint> {
        self.center.as_ref()
    }

    /// Whether this session is a folder sync: only actionable rows are
    /// shown and the same-content filter stays off.
    pub fn is_sync_mode(&self) -> bool {
        self.session_type == SessionType::DirSync
    }

    /// Whether this session is a three-folder merge.
    pub fn is_merge_mode(&self) -> bool {
        self.session_type == SessionType::DirMerge
    }

    /// The merge status of the tree row at `path`, once the ancestor
    /// scans have completed. `None` outside merge mode or for paths the
    /// scans do not cover.
    pub fn merge_row_status(&self, path: &str) -> Option<MergeRowStatus> {
        self.merge_status.get(path).copied()
    }

    /// Number of merge rows that both sides changed differently.
    pub fn merge_conflict_count(&self) -> usize {
        self.merge_status
            .values()
            .filter(|s| **s == MergeRowStatus::Conflict)
            .count()
    }

    /// Return the session settings.
    pub fn settings(&self) -> &SessionSettings {
        &self.settings
    }

    /// The effective copy options for this session: the per-session
    /// overrides in the settings resolved against the global defaults in
    /// the shared `config.toml`.
    ///
    /// An unreadable config (first run, restrictive permissions) falls
    /// back to the built-in defaults rather than failing the transfer.
    pub(crate) fn resolved_copy_options(&self) -> CopyOptions {
        let global = copy_defaults().unwrap_or_default();
        resolve_copy_options(&self.settings, &global)
    }

    /// The effective "Follow links" comparison option for this
    /// session: the per-session override in the settings resolved
    /// against the global default in the shared `config.toml`.
    ///
    /// Like [`Self::resolved_copy_options`], an unreadable config falls
    /// back to the built-in default rather than failing the comparison.
    pub(crate) fn resolved_follow_links(&self) -> bool {
        let global = compare_defaults().unwrap_or_default();
        resolve_follow_links(&self.settings, global)
    }

    /// Whether the entry name is marked ignored in the session settings.
    pub fn is_ignored(&self, name: &str) -> bool {
        self.settings.ignored.iter().any(|n| n == name)
    }

    /// Convert the current state to a serializable session config.
    pub fn to_config(&self, name: String) -> SessionConfig {
        SessionConfig {
            name,
            session_type: self.session_type,
            left: self.left.to_provider_ref(),
            right: self.right.to_provider_ref(),
            center: self.center.as_ref().map(Endpoint::to_provider_ref),
            settings: self.settings.clone(),
        }
    }

    // -----------------------------------------------------------------------
    // Mutating operations (called via entity.update())
    // -----------------------------------------------------------------------

    /// Load the comparison asynchronously.
    ///
    /// The load runs in two passes when content comparison is enabled:
    /// a fast metadata scan whose result is displayed immediately, then
    /// a background content pass that refines equal-size file pairs by
    /// hashing. Results of a stopped or superseded load are dropped via
    /// the revision guard, so the previously displayed comparison stays
    /// visible until fresh results arrive.
    pub fn load_comparison(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        // A side without a path (a session started from a single CLI
        // path) has nothing to compare against; the view stays empty
        // until both path bars carry a path.
        if self.left.path().as_os_str().is_empty()
            || self.right.path().as_os_str().is_empty()
        {
            return;
        }

        self.loading = true;
        self.busy_label = Some("scanning…".into());
        self.error = None;
        self.merge_status.clear();
        self.load_revision += 1;
        let revision = self.load_revision;
        let token = CancellationToken::new();
        self.cancel_token = Some(token.clone());
        cx.notify();

        let left = self.left.clone();
        let right = self.right.clone();
        let left_display = left.display();
        let right_display = right.display();
        let compare_files = self.settings.compare_files;
        let cache = self.content_cache.clone();
        let weak = cx.entity().downgrade();

        log::push(
            LogLevel::Info,
            format!("Load comparison: {left_display} ↔ {right_display}"),
            cx,
        );

        // The metadata pass always runs metadata-only; content hashing
        // is the second pass below. Spawned on the tokio runtime because
        // the providers use tokio::fs internally and require a tokio
        // reactor. Both sides on the same provider instance compare
        // through the single-filesystem path; a mixed pair compares
        // across providers.
        let scan_token = token.clone();
        let follow_links = self.resolved_follow_links();
        let preserve_links = self.resolved_copy_options().preserve_links;
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let config = CompareConfig {
                follow_links,
                preserve_links,
                ..CompareConfig::meta_data_only()
            };
            let comparison = if left.same_provider(&right) {
                compare_directories_node(
                    left.fs(),
                    left.path(),
                    right.path(),
                    &config,
                    Some(&cache),
                    Some(&scan_token),
                )
                .await
            } else {
                compare_directories_pair_node(
                    left.fs(),
                    right.fs(),
                    left.path(),
                    right.path(),
                    &config,
                    Some(&cache),
                    Some(&scan_token),
                )
                .await
            };
            comparison.map_err(|e| anyhow::anyhow!("{e}"))
        });

        // Await the JoinHandle inside a gpui Task. Awaiting a JoinHandle
        // does not require a tokio reactor — it just polls the task running
        // on tokio's executor.
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    let Some(state) = weak.upgrade() else { return };
                    state.update(cx, |state, cx| {
                        // Drop results of a load that was stopped or
                        // superseded; the stop path already logged.
                        if revision != state.load_revision {
                            return;
                        }
                        match result {
                            Ok(comparison) => {
                                let count = comparison.entries.len();
                                let warnings = comparison.warnings.clone();
                                state.comparison = Some(comparison);
                                state.recompute_display_order();
                                state.selected_index = 0;
                                state.start_merge_scan(cx);
                                state.surface_comparison_warnings(
                                    &warnings, cx,
                                );
                                log::push(
                                    LogLevel::Info,
                                    format!(
                                        "Comparison completed: {count} \
                                         entries"
                                    ),
                                    cx,
                                );
                                if compare_files {
                                    // The content pass takes over the
                                    // cancellation token and the loading
                                    // flag.
                                    state.start_content_pass(revision, cx);
                                } else {
                                    state.cancel_token = None;
                                    state.loading = false;
                                    state.busy_label = None;
                                    cx.notify();
                                }
                            }
                            Err(e) => {
                                state.cancel_token = None;
                                state.loading = false;
                                state.busy_label = None;
                                state.error =
                                    Some(format!("Comparison failed: {e}"));
                                log::push(
                                    LogLevel::Error,
                                    format!("Comparison failed: {e}"),
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                    });
                });
            }
        })
        .detach();
    }

    /// Scan the ancestor against both sides and derive per-path merge
    /// statuses.
    ///
    /// Runs only in merge mode with an ancestor endpoint; the ancestor
    /// follows the left side's navigation so the three trees stay aligned
    /// after entering a subfolder. Results land in `merge_status` when
    /// both scans finish for the current load revision.
    fn start_merge_scan(&mut self, cx: &mut Context<Self>) {
        if !self.is_merge_mode() {
            return;
        }
        let Some(center_root) = self.center.clone() else {
            return;
        };
        let mut center = center_root;
        for step in &self.nav_steps {
            center = center.join(&step.left);
        }
        let left = self.left.clone();
        let right = self.right.clone();
        let revision = self.load_revision;
        let weak = cx.entity().downgrade();

        let follow_links = self.resolved_follow_links();
        let preserve_links = self.resolved_copy_options().preserve_links;
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let config = CompareConfig {
                follow_links,
                preserve_links,
                ..CompareConfig::meta_data_only()
            };
            async fn scan_pair(
                config: &CompareConfig,
                a: Endpoint,
                b: Endpoint,
            ) -> std::result::Result<DirComparison, anyhow::Error>
            {
                if a.same_provider(&b) {
                    compare_directories_node(
                        a.fs(),
                        a.path(),
                        b.path(),
                        config,
                        None,
                        None,
                    )
                    .await
                } else {
                    compare_directories_pair_node(
                        a.fs(),
                        b.fs(),
                        a.path(),
                        b.path(),
                        config,
                        None,
                        None,
                    )
                    .await
                }
                .map_err(|e| anyhow::anyhow!("{e}"))
            }
            let left_scan = scan_pair(&config, center.clone(), left).await?;
            let right_scan = scan_pair(&config, center, right).await?;
            Ok::<_, anyhow::Error>((left_scan, right_scan))
        });

        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    let Some(entity) = weak.upgrade() else { return };
                    entity.update(cx, |state, cx| {
                        // A newer load owns the row model; drop this
                        // scan's results.
                        if revision != state.load_revision {
                            return;
                        }
                        match result {
                            Ok((left_scan, right_scan)) => {
                                let mut left_changes = HashMap::new();
                                let mut right_changes = HashMap::new();
                                collect_changes(&left_scan, &mut left_changes);
                                collect_changes(
                                    &right_scan,
                                    &mut right_changes,
                                );
                                let mut main_changes = HashMap::new();
                                if let Some(main) = &state.comparison {
                                    collect_changes(main, &mut main_changes);
                                }
                                state.merge_status = derive_merge_status(
                                    &left_changes,
                                    &right_changes,
                                    &mut |path| {
                                        main_changes.contains_key(path)
                                    },
                                );
                                let conflicts = state.merge_conflict_count();
                                log::push(
                                    LogLevel::Info,
                                    format!(
                                        "Merge scan completed: {conflicts} \
                                         conflict(s)"
                                    ),
                                    cx,
                                );
                                cx.notify();
                            }
                            Err(e) => {
                                state.error =
                                    Some(format!("Merge scan failed: {e}"));
                                log::push(
                                    LogLevel::Error,
                                    format!("Merge scan failed: {e}"),
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                    });
                });
            }
        })
        .detach();
    }

    /// Surface non-fatal provider warnings from a comparison.
    ///
    /// Each warning is logged at [`LogLevel::Warning`] and the status bar
    /// shows a summary notice; the error field stays untouched so warnings
    /// never read as a failed comparison.
    fn surface_comparison_warnings(
        &mut self,
        warnings: &[ScanWarning],
        cx: &mut Context<Self>,
    ) {
        if warnings.is_empty() {
            return;
        }
        for warning in warnings {
            log::push(
                LogLevel::Warning,
                format!("Comparison warning: {}", format_scan_warning(warning)),
                cx,
            );
        }
        let first = format_scan_warning(&warnings[0]);
        let notice = if warnings.len() == 1 {
            format!("Warning: {first}")
        } else {
            format!("{} comparison warnings: {first}", warnings.len())
        };
        self.notice = Some(notice.into());
    }

    /// Refine the displayed comparison with content hashes in the background.
    /// background.
    ///
    /// Runs [`compare_content_pair_node`] on the tokio runtime over the
    /// currently displayed comparison, reporting `comparing content
    /// N/M` progress into [`Self::busy_label`] until the pass finishes.
    /// The refined comparison replaces the displayed one with the row
    /// selection following the same entry by name.
    fn start_content_pass(&mut self, revision: u64, cx: &mut Context<Self>) {
        let (Some(comparison), Some(token)) =
            (self.comparison.clone(), self.cancel_token.clone())
        else {
            self.cancel_token = None;
            self.loading = false;
            self.busy_label = None;
            cx.notify();
            return;
        };
        // Keep `loading` set: the status bar shows the progress label
        // and transfers wait for the pass to finish.
        self.busy_label = Some("comparing content…".into());
        cx.notify();

        log::push(LogLevel::Info, "Background content comparison started", cx);
        let started = Instant::now();

        let left = self.left.clone();
        let right = self.right.clone();
        let cache = self.content_cache.clone();
        // The same link policy the metadata pass above was run with:
        // a link is only resolved when the comparison follows links and
        // does not preserve them.
        let resolve_links = self.resolved_follow_links()
            || !self.resolved_copy_options().preserve_links;
        let weak = cx.entity().downgrade();

        // Progress flows back on an unbounded channel; the sending side
        // throttles so a large tree does not flood the main thread.
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<(usize, usize)>();
        let last_emit = Arc::new(std::sync::Mutex::new(Instant::now()));

        let content_token = token.clone();
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let on_progress = move |done: usize, total: usize| {
                let emit = done == total || {
                    let mut last = last_emit.lock().unwrap();
                    if last.elapsed().as_millis() >= 100 {
                        *last = Instant::now();
                        true
                    } else {
                        false
                    }
                };
                if emit {
                    let _ = tx.send((done, total));
                }
            };
            // The pair function handles a shared provider instance
            // exactly like the single-fs wrapper, so one call covers
            // both endpoint shapes.
            let result = compare_content_pair_node(
                left.fs(),
                right.fs(),
                left.path(),
                right.path(),
                // The content pass must mirror the link policy of the
                // comparison it refines.
                resolve_links,
                comparison,
                Some(&cache),
                Some(&content_token),
                &on_progress,
            )
            .await;
            result.map_err(|e| anyhow::anyhow!("{e}"))
        });

        // Drain progress events until the task finishes and the channel
        // closes. Awaiting `recv` needs no tokio reactor; it is a plain
        // waker future.
        let progress_weak = weak.clone();
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                while let Some((done, total)) = rx.recv().await {
                    async_app.update(|cx| {
                        let Some(state) = progress_weak.upgrade() else {
                            return;
                        };
                        state.update(cx, |state, cx| {
                            // Ignore late events after stop or reload.
                            if revision != state.load_revision
                                || !state.loading
                            {
                                return;
                            }
                            state.busy_label = Some(
                                format!("comparing content {done}/{total}")
                                    .into(),
                            );
                            cx.notify();
                        });
                    });
                }
            }
        })
        .detach();

        let content_weak = weak.clone();
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    let Some(state) = content_weak.upgrade() else {
                        return;
                    };
                    state.update(cx, |state, cx| {
                        // A stopped or superseded pass leaves the
                        // displayed comparison as it is.
                        if revision != state.load_revision {
                            return;
                        }
                        state.loading = false;
                        state.busy_label = None;
                        state.cancel_token = None;
                        match result {
                            Ok(comparison) => {
                                // Selection follows the same entry by
                                // name across the in-place refinement.
                                let selected_name = state
                                    .selected_entry()
                                    .map(|e| e.name.clone());
                                state.comparison = Some(comparison);
                                state.recompute_display_order();
                                state.selected_index = selected_name
                                    .as_deref()
                                    .and_then(|name| {
                                        state.display_index_of_name(name)
                                    })
                                    .unwrap_or(0);
                                log::push(
                                    LogLevel::Info,
                                    format!(
                                        "Background content comparison \
                                         completed in {:.1} s",
                                        started.elapsed().as_secs_f64()
                                    ),
                                    cx,
                                );
                            }
                            Err(e) => {
                                state.notice = Some(
                                    format!(
                                        "Content comparison failed, showing \
                                         metadata only: {e}"
                                    )
                                    .into(),
                                );
                                log::push(
                                    LogLevel::Error,
                                    format!("Content comparison failed: {e}"),
                                    cx,
                                );
                            }
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    /// Abort the in-flight comparison, keeping the currently displayed
    /// results visible.
    ///
    /// The cancellation token stops the scan or content pass on the
    /// tokio side; the revision guard drops whatever result the task
    /// still delivers.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.loading {
            return;
        }
        self.load_revision += 1;
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
        }
        self.loading = false;
        self.busy_label = None;
        log::push(LogLevel::Info, "Comparison aborted", cx);
        cx.notify();
    }

    /// Whether a comparison result is currently displayed.
    pub fn has_comparison(&self) -> bool {
        self.comparison.is_some()
    }

    /// Select a row by display-order index, dropping any multi-selection.
    pub fn select_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.tree_rows.len() {
            self.move_cursor(index, cx);
        }
    }

    /// Move the cursor to `index`, clearing the multi-selection set so
    /// the single-row selection model stays coherent.
    fn move_cursor(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected_index = index;
        self.selected_paths.clear();
        cx.notify();
    }

    /// Whether the row is the cursor row or part of the multi-selection.
    pub fn is_row_selected(&self, row_ix: usize) -> bool {
        if self.selected_index == row_ix {
            return true;
        }
        self.tree_rows
            .get(row_ix)
            .is_some_and(|row| self.selected_paths.contains(row.path()))
    }

    /// Select every visible entry (the Edit ▸ Select all entries
    /// command). The cursor stays put; the other visible rows join the
    /// highlight set until the next cursor move or recompute.
    pub fn select_all_entries(&mut self, cx: &mut Context<Self>) {
        self.selected_paths = self
            .tree_rows
            .iter()
            .map(|row| row.path().to_string())
            .collect();
        cx.notify();
    }

    /// Navigate down by one row.
    pub fn select_next(&mut self, cx: &mut Context<Self>) {
        if self.selected_index + 1 < self.tree_rows.len() {
            let index = self.selected_index + 1;
            self.move_cursor(index, cx);
        }
    }

    /// Navigate up by one row.
    pub fn select_previous(&mut self, cx: &mut Context<Self>) {
        if self.selected_index > 0 {
            let index = self.selected_index - 1;
            self.move_cursor(index, cx);
        }
    }

    /// Jump to the next entry that is not identical on both sides.
    ///
    /// Walks the visible display order (so filters apply) and wraps at
    /// the end. A no-op when the list holds no differences.
    pub fn select_next_difference(&mut self, cx: &mut Context<Self>) {
        self.select_difference(1, cx);
    }

    /// Jump to the previous entry that is not identical on both sides.
    pub fn select_previous_difference(&mut self, cx: &mut Context<Self>) {
        self.select_difference(-1, cx);
    }

    /// Move the selection `direction` rows to the next non-`Same` entry,
    /// wrapping around the visible list.
    fn select_difference(&mut self, direction: isize, cx: &mut Context<Self>) {
        let len = self.tree_rows.len() as isize;
        if len == 0 {
            return;
        }
        let start = self.selected_index as isize;
        // A full turn covers every visible row, including wrapping back
        // to the start; landing on the current row is a deliberate no-op.
        for offset in 1..=len {
            let index = (start + direction * offset).rem_euclid(len) as usize;
            let Some(status) = self.entry_at(index).map(|e| e.status) else {
                continue;
            };
            if status_category(&status) != StatusCategory::Same {
                if index != self.selected_index {
                    self.move_cursor(index, cx);
                }
                return;
            }
        }
    }

    /// Navigate into a subdirectory if the selected entry is a directory.
    ///
    /// A pair of links enters the subtree of the finally targeted nodes
    /// rather than of the links themselves (see [`resolve_open_pair`]);
    /// the resolution runs on the tokio runtime and the step is applied
    /// when it finishes, unless the pair has moved on in the meantime.
    pub fn navigate_into_subdir(&mut self, cx: &mut Context<Self>) {
        let entry = match self.selected_entry() {
            Some(e) => e,
            None => return,
        };

        // Only navigate into directories.
        if !(entry.left.as_ref().is_some_and(|l| l.is_dir)
            || entry.right.as_ref().is_some_and(|r| r.is_dir))
        {
            return;
        }

        // Determine sub-endpoints for both sides. An entry's `path` is
        // relative to the current comparison root, so it must be joined onto
        // the endpoint path rather than used as the endpoint path directly
        // (which would drop the root and resolve to a non-existent location).
        let step = nav_step_for(entry);
        let left_sub = self.left.join(&step.left);
        let right_sub = self.right.join(&step.right);

        let both_links = entry.left.as_ref().is_some_and(|l| l.is_symlink)
            && entry.right.as_ref().is_some_and(|r| r.is_symlink);
        if !both_links {
            self.enter_subdir(step, left_sub, right_sub, None, cx);
            return;
        }

        let depth = self.nav_steps.len();
        let base_left = self.left.clone();
        let base_right = self.right.clone();
        let weak = cx.entity().downgrade();
        let join_handle = crate::runtime::spawn_on_tokio({
            // Clone into the resolution future; the originals stay for
            // the fallback pair below.
            let (resolve_left, resolve_right) =
                (left_sub.clone(), right_sub.clone());
            async move {
                anyhow::Ok(
                    resolve_open_pair(resolve_left, resolve_right).await,
                )
            }
        });
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let resolved = join_handle.await.ok().and_then(|r| r.ok());
                async_app.update(|cx| {
                    let Some(state) = weak.upgrade() else { return };
                    state.update(cx, |state, cx| {
                        // A navigation that happened while the links
                        // were being resolved owns the pair; drop this
                        // stale step instead of stacking it onto it.
                        if state.nav_steps.len() != depth
                            || state.left != base_left
                            || state.right != base_right
                        {
                            return;
                        }
                        state.enter_subdir(
                            step, left_sub, right_sub, resolved, cx,
                        );
                    });
                });
            }
        })
        .detach();
    }

    /// Apply an entered directory step and reload the comparison.
    ///
    /// `resolved` carries the final targets of a pair of links (see
    /// [`resolve_open_pair`], whose third element reports whether both
    /// are directories); entered endpoints are the resolved targets
    /// when they are, and the link paths otherwise — a link that could
    /// not be resolved still navigates through the link, which the
    /// providers follow when listing it.
    fn enter_subdir(
        &mut self,
        step: NavStep,
        left_sub: Endpoint,
        right_sub: Endpoint,
        resolved: Option<(Endpoint, Endpoint, bool)>,
        cx: &mut Context<Self>,
    ) {
        let (left, right) = match resolved {
            Some((left, right, true)) => (left, right),
            _ => (left_sub, right_sub),
        };
        self.nav_steps.push(step);
        self.left = left;
        self.right = right;
        self.notice = None;
        self.expanded.clear();
        self.record_history();
        self.load_comparison(cx);
    }

    /// Navigate to parent directories.
    ///
    /// Inside the session this pops one breadcrumb step; at the session
    /// root it moves both sides one level up and re-roots the session,
    /// mirroring how a compare tool follows the user out of the pair.
    pub fn navigate_up(&mut self, cx: &mut Context<Self>) {
        if self.nav_steps.pop().is_some() {
            let (left, right) = endpoints_at_depth(
                &self.root_left,
                &self.root_right,
                &self.nav_steps,
            );
            self.left = left;
            self.right = right;
        } else if let (Some(lp), Some(rp)) =
            (self.left.parent(), self.right.parent())
        {
            self.left = lp;
            self.right = rp;
            self.root_left = self.left.clone();
            self.root_right = self.right.clone();
        } else {
            return;
        }
        self.notice = None;
        self.expanded.clear();
        self.record_history();
        self.load_comparison(cx);
    }

    /// Navigate the pair to breadcrumb `depth` (0 is the session root).
    ///
    /// Clicks on the breadcrumb's current (last) crumb are ignored; the
    /// pair is already there.
    pub fn navigate_to_depth(&mut self, depth: usize, cx: &mut Context<Self>) {
        if depth >= self.nav_steps.len() {
            return;
        }
        self.nav_steps.truncate(depth);
        let (left, right) = endpoints_at_depth(
            &self.root_left,
            &self.root_right,
            &self.nav_steps,
        );
        self.left = left;
        self.right = right;
        self.notice = None;
        self.expanded.clear();
        self.record_history();
        self.load_comparison(cx);
    }

    /// Swap the two sides of the comparison, keeping the navigation
    /// position: the entered steps stay, with their side segments
    /// exchanged.
    ///
    /// The displayed comparison is mirrored in place (side metadata,
    /// status directions, count keys, and merge statuses), so no reload
    /// is needed; recomputing the display order re-applies the current
    /// sort and filters to the mirrored statuses. An in-flight
    /// comparison computes the old orientation, so it is aborted rather
    /// than kept running.
    pub fn swap_sides(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            self.stop(cx);
        }
        self.swap_sides_in_place();
        if let Some(comparison) = &mut self.comparison {
            comparison.swap_sides();
        }
        for status in self.merge_status.values_mut() {
            *status = match *status {
                MergeRowStatus::TakeLeft => MergeRowStatus::TakeRight,
                MergeRowStatus::TakeRight => MergeRowStatus::TakeLeft,
                other => other,
            };
        }
        self.notice = None;
        self.record_history();
        log::push(
            LogLevel::Info,
            format!(
                "Sides swapped: {} ↔ {}",
                self.left.display(),
                self.right.display()
            ),
            cx,
        );
        // The cursor follows the same entry by name across the
        // recomputation, as for filter and expansion changes.
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Exchange the sides' endpoints, roots, and step segments without
    /// triggering a reload.
    fn swap_sides_in_place(&mut self) {
        std::mem::swap(&mut self.left, &mut self.right);
        std::mem::swap(&mut self.root_left, &mut self.root_right);
        for step in &mut self.nav_steps {
            std::mem::swap(&mut step.left, &mut step.right);
        }
    }

    // -----------------------------------------------------------------------
    // Back/forward session history
    // -----------------------------------------------------------------------

    /// Record the current root pair and navigation steps as a new
    /// history entry, dropping any forward entries.
    fn record_history(&mut self) {
        self.history.truncate(self.history_pos + 1);
        self.history.push(HistoryEntry {
            root_left: self.root_left.clone(),
            root_right: self.root_right.clone(),
            nav_steps: self.nav_steps.clone(),
        });
        self.history_pos = self.history.len() - 1;
    }

    /// Whether the pair can step back to a previously compared state.
    pub fn can_go_back(&self) -> bool {
        self.history_pos > 0
    }

    /// Whether the pair can step forward after going back.
    pub fn can_go_forward(&self) -> bool {
        self.history_pos + 1 < self.history.len()
    }

    /// Step back to the previously compared base-folder pair.
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if !self.can_go_back() {
            return;
        }
        self.history_pos -= 1;
        self.restore_history(cx);
    }

    /// Step forward to the next compared base-folder pair.
    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        if !self.can_go_forward() {
            return;
        }
        self.history_pos += 1;
        self.restore_history(cx);
    }

    /// Restore the roots and steps at `history_pos` and re-compare.
    fn restore_history(&mut self, cx: &mut Context<Self>) {
        let entry = self.history[self.history_pos].clone();
        self.root_left = entry.root_left;
        self.root_right = entry.root_right;
        self.nav_steps = entry.nav_steps;
        let (left, right) = endpoints_at_depth(
            &self.root_left,
            &self.root_right,
            &self.nav_steps,
        );
        self.left = left;
        self.right = right;
        self.notice = None;
        self.expanded.clear();
        self.load_comparison(cx);
    }

    // -----------------------------------------------------------------------
    // Base folder re-rooting
    // -----------------------------------------------------------------------

    /// Whether the selected entry can serve as the base folder for
    /// `side`: the side must have the entry and it must be a directory.
    pub fn can_set_base_folder(&self, side: BaseSide) -> bool {
        let Some(entry) = self.selected_entry() else {
            return false;
        };
        let side_info = match side {
            BaseSide::Left => entry.left.as_ref(),
            BaseSide::Right => entry.right.as_ref(),
            BaseSide::Both => {
                return entry.left.as_ref().is_some_and(|l| l.is_dir)
                    && entry.right.as_ref().is_some_and(|r| r.is_dir);
            }
        };
        side_info.is_some_and(|i| i.is_dir)
    }

    /// Re-root the session at the selected entry for `side`, so the
    /// entry becomes the new base folder of the comparison. Navigation
    /// steps below the old roots are dropped; the re-rooted pair is
    /// recorded in the history so back/forward can undo it.
    pub fn set_base_folder(&mut self, side: BaseSide, cx: &mut Context<Self>) {
        if !self.can_set_base_folder(side) {
            return;
        }
        let Some(entry) = self.selected_entry() else {
            return;
        };
        let (left, right) = entry_endpoints(entry, &self.left, &self.right);
        match side {
            BaseSide::Left => self.root_left = left,
            BaseSide::Right => self.root_right = right,
            BaseSide::Both => {
                self.root_left = left;
                self.root_right = right;
            }
        }
        self.nav_steps.clear();
        self.left = self.root_left.clone();
        self.right = self.root_right.clone();
        self.notice = None;
        self.expanded.clear();
        log::push(
            LogLevel::Info,
            format!(
                "Base folder set: {}",
                match side {
                    BaseSide::Left => self.root_left.display(),
                    BaseSide::Right => self.root_right.display(),
                    BaseSide::Both => {
                        format!(
                            "{} ↔ {}",
                            self.root_left.display(),
                            self.root_right.display()
                        )
                    }
                }
            ),
            cx,
        );
        self.record_history();
        self.load_comparison(cx);
    }

    /// Build the transfer plan for `action` on the selected entry.
    ///
    /// `None` means the entry's shape does not allow the action, which
    /// drives the enabled state of the menu and context-menu commands.
    pub fn transfer_plan(
        &self,
        action: TransferAction,
    ) -> Option<TransferPlan> {
        let entry = self.selected_entry()?;
        transfer_plan_for(entry, action)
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
            self.notice = Some(
                format!(
                    "Skipped \"{name}\": a file and a directory share this \
                     name"
                )
                .into(),
            );
            cx.notify();
        }
    }

    /// Show `message` in the status bar until the next operation.
    pub fn set_notice(&mut self, message: String, cx: &mut Context<Self>) {
        self.notice = Some(message.into());
        cx.notify();
    }

    /// Human-readable metadata of the selected entry for the Attributes
    /// modal.
    pub fn selected_attributes(&self) -> Option<AttributesDetail> {
        let entry = self.selected_entry()?;
        let (left, right) = entry_endpoints(entry, &self.left, &self.right);
        let side = |info: Option<&cocomo_lib::EntryInfo>,
                    endpoint: &Endpoint| {
            match info {
                Some(i) => format!(
                    "{} · {} · {}",
                    endpoint.display(),
                    if i.is_dir {
                        "directory".to_string()
                    } else {
                        format_size_display(i.size)
                    },
                    if i.modified.is_empty() {
                        "no date".to_string()
                    } else {
                        i.modified.clone()
                    }
                ),
                None => "missing".to_string(),
            }
        };
        Some(AttributesDetail {
            name: entry.name.clone(),
            status: format!("{:?}", entry.status),
            left: side(entry.left.as_ref(), &left),
            right: side(entry.right.as_ref(), &right),
        })
    }

    /// Label naming both session endpoints, e.g.
    /// `[left: /a | right: ftp://h/b]`. Failure messages carry it so the
    /// user sees which sides — and therefore which nodes of which
    /// providers — a failure happened between.
    fn endpoints_label(&self) -> String {
        format!("[left: {} | right: {}]", self.left.url(), self.right.url())
    }

    /// Execute a previously planned transfer on the selected entry, then
    /// re-compare so the table reflects the transfer.
    pub fn run_transfer(
        &mut self,
        plan: TransferPlan,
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
        if self.left.same_provider(&self.right)
            && self.left.path() == self.right.path()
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
        if self.loading {
            return;
        }
        let name = items.first().map(|i| i.name.clone()).unwrap_or_default();
        self.loading = true;
        self.busy_label = Some(busy.into());
        self.notice = None;
        cx.notify();

        // Both endpoints are moved into the task so the provider borrows
        // the `FsPair` addresses outlive the await.
        let left = self.left.clone();
        let right = self.right.clone();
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
                            state.loading = false;
                            state.busy_label = None;
                            state.notice = Some(match result {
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

    /// Reload the current comparison.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        self.load_comparison(cx);
    }

    /// Replace the session's compare rules and re-run the comparison so
    /// the panes reflect them (session rules dialog).
    pub fn update_settings(
        &mut self,
        settings: SessionSettings,
        cx: &mut Context<Self>,
    ) {
        self.settings = settings;
        self.reload(cx);
    }

    /// The current session settings, for the rules dialog.
    pub fn settings_mut(&mut self) -> &mut SessionSettings {
        &mut self.settings
    }

    // -----------------------------------------------------------------------
    // Row commands (touch, rename, exchange, folders, sync)
    // -----------------------------------------------------------------------

    /// Absolute endpoints of the selected entry's two sides.
    pub fn selected_endpoints(&self) -> Option<(Endpoint, Endpoint)> {
        let entry = self.selected_entry()?;
        Some(entry_endpoints(entry, &self.left, &self.right))
    }

    /// The endpoints of the selected entry's two sides, if the entry is
    /// a file on both sides: the pair a two-way text merge can seed
    /// from. Orphans have no counterpart and directories are not
    /// text files, so neither reaches a merge.
    pub fn selected_merge_pair(&self) -> Option<(Endpoint, Endpoint)> {
        let entry = self.selected_entry()?;
        let files_on_both_sides =
            entry.left.as_ref().is_some_and(|l| !l.is_dir)
                && entry.right.as_ref().is_some_and(|r| !r.is_dir);
        files_on_both_sides
            .then(|| entry_endpoints(entry, &self.left, &self.right))
    }

    /// Run a filesystem operation on the tokio runtime, then re-compare
    /// so the panes reflect the change. Failures land in the notice and
    /// the log, mirroring [`Self::run_transfer`].
    fn run_fs_op(
        &mut self,
        busy: &'static str,
        done: &'static str,
        op: impl std::future::Future<Output = crate::fsops::FsResult>
        + Send
        + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.busy_label = Some(busy.into());
        self.notice = None;
        cx.notify();

        let join_handle = crate::runtime::spawn_on_tokio(async move {
            op.await.map_err(|e| anyhow::anyhow!(e))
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
                        state.loading = false;
                        state.busy_label = None;
                        state.notice = Some(match result {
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
    /// No provider can set a modification time, so a remote side fails
    /// the whole command up front: touching the local side first would
    /// leave the pair half-updated with only an error to show for it.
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
                    crate::fsops::touch(left).await?;
                }
                if has_right {
                    crate::fsops::touch(right).await?;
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
                    crate::fsops::rename(left, new_name.clone()).await?;
                }
                if has_right {
                    crate::fsops::rename(right, new_name).await?;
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
            async move { crate::fsops::exchange(left, right).await },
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
            Side::Left => self.left.clone(),
            Side::Right => self.right.clone(),
        };
        self.run_fs_op(
            "Creating folder…",
            "Created a new folder",
            async move {
                crate::fsops::create_folder(endpoint).await.map(|_| ())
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
        let left = self.left.clone();
        let right = self.right.clone();
        self.run_fs_op(
            "Creating folder…",
            "Created a new folder on both sides",
            async move {
                let name = crate::fsops::create_folder(left).await?;
                crate::fsops::create_folder_named(right, &name).await
            },
            cx,
        );
    }

    /// The compared path of `side` at every recorded history position,
    /// oldest first, for the path bar's history dropdown.
    pub fn side_path_history(&self, side: Side) -> Vec<String> {
        self.history
            .iter()
            .map(|h| {
                let (left, right) = endpoints_at_depth(
                    &h.root_left,
                    &h.root_right,
                    &h.nav_steps,
                );
                match side {
                    Side::Left => left.display(),
                    Side::Right => right.display(),
                }
            })
            .collect()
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
            entry_endpoints(entry, &self.left, &self.right).0
        } else {
            entry_endpoints(entry, &self.left, &self.right).1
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
        self.run_fs_op(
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

    /// The transfer items a sync run would execute over the whole
    /// comparison tree, together with the count of entries skipped
    /// because the target side alone is newer; `None` when there is
    /// nothing to do.
    pub fn sync_plan(
        &self,
        kind: SyncKind,
    ) -> Option<(Vec<TransferItem>, usize)> {
        let comparison = self.comparison.as_ref()?;
        let mut items = Vec::new();
        let mut skipped_newer = 0usize;
        collect_sync_items(comparison, kind, &mut items, &mut skipped_newer);
        (!items.is_empty()).then_some((items, skipped_newer))
    }

    /// Execute a whole-comparison sync run and re-compare afterwards.
    pub fn run_sync(&mut self, kind: SyncKind, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let Some((items, skipped_newer)) = self.sync_plan(kind) else {
            self.notice = Some("Nothing to synchronize".into());
            cx.notify();
            return;
        };
        let count = items.len();
        self.loading = true;
        self.busy_label = Some(format!("{}…", kind.label()).into());
        self.notice = None;
        cx.notify();

        let left = self.left.clone();
        let right = self.right.clone();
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
                        state.loading = false;
                        state.busy_label = None;
                        state.notice = Some(match result {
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

    /// Sort the entry table by `key`, toggling the direction when it is
    /// already the active key.
    ///
    /// Selection follows the same entry across the reorder (domain identity,
    /// not row index), matching the data-table guidance to keep selection
    /// stable across reordering.
    pub fn set_sort(&mut self, key: SortKey, cx: &mut Context<Self>) {
        if self.sort_key == key {
            self.sort_descending = !self.sort_descending;
        } else {
            self.sort_key = key;
            self.sort_descending = false;
        }
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Toggle the visibility of a status group.
    ///
    /// Umbrella groups flip both side-specific bits together; sub
    /// toggles flip one bit and the umbrella state falls out of the
    /// `contains` rule, matching the View menu labels and the TUI's
    /// filter rows.
    ///
    /// Selection follows the same entry across the change when it stays
    /// visible (domain identity, not row index), matching the guidance to
    /// preserve selection across filtering.
    pub fn toggle_status_filter(
        &mut self,
        filter: StatusFilter,
        cx: &mut Context<Self>,
    ) {
        // A sync session is defined by showing only actionable rows; the
        // same-content toggle is inert there.
        if self.session_type == SessionType::DirSync
            && filter == StatusFilter::Equal
        {
            return;
        }
        self.filters.show_statuses = filter.toggle(self.filters.show_statuses);
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// The preset the toolbar's picker shows for the current filters,
    /// or `None` when the combination is custom (reachable through the
    /// View menu's filter toggles).
    pub fn filter_preset(&self) -> Option<FilterPreset> {
        FilterPreset::matching(&self.filters)
    }

    /// Apply a display-filter preset from the toolbar's picker.
    ///
    /// Selection follows the same entry across the change when it stays
    /// visible (domain identity, not row index), matching the guidance
    /// to preserve selection across filtering.
    pub fn set_filter_preset(
        &mut self,
        preset: FilterPreset,
        cx: &mut Context<Self>,
    ) {
        // Presets select a status group only; hidden display is a
        // separate dimension the user set independently.
        let mut filters = preset.filters();
        filters.show_hidden = self.filters.show_hidden;
        if filters == self.filters {
            return;
        }
        self.filters = filters;
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Toggle the display of hidden (dot-prefixed) entries, keeping the
    /// selection on the same entry when it stays visible.
    pub fn toggle_show_hidden(&mut self, cx: &mut Context<Self>) {
        self.filters.show_hidden = !self.filters.show_hidden;
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Reset every display filter: all status bits and hidden entries.
    pub fn show_all_filters(&mut self, cx: &mut Context<Self>) {
        if self.filters == DisplayFilters::default() {
            return;
        }
        self.filters = DisplayFilters::default();
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// The current name-filter pattern shown in the Filters combo.
    pub fn filter_pattern(&self) -> Option<&str> {
        self.filter_current.as_deref()
    }

    /// The entered filter patterns, oldest first (persisted in the
    /// session settings).
    pub fn filter_history(&self) -> &[String] {
        &self.settings.name_filter
    }

    /// The full filter editor's rules, one glob token per entry with a
    /// `!` prefix marking excludes (persisted in the session settings).
    pub fn filter_rules(&self) -> &[String] {
        &self.settings.filter_rules
    }

    /// Replace the filter editor's rules and re-apply the combined name
    /// filter (quick pattern plus rules) to the visible rows. The
    /// selection follows the entry with the same name when it survives.
    pub fn set_filter_rules(
        &mut self,
        rules: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if rules == self.settings.filter_rules {
            return;
        }
        self.settings.filter_rules = rules;
        self.recompile_name_filter(cx);
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Record `pattern` as the current filter, append it to the history
    /// stored in [`SessionSettings::name_filter`], and apply it to the
    /// visible rows.
    ///
    /// An empty pattern clears the current filter but keeps the history,
    /// so the dropdown still offers the previous entries. The selection
    /// follows the entry with the same name when it survives the filter.
    pub fn push_filter_pattern(
        &mut self,
        pattern: &str,
        cx: &mut Context<Self>,
    ) {
        let pattern = pattern.trim();
        if self.filter_current.as_deref() == Some(pattern) {
            return;
        }
        self.filter_current = if pattern.is_empty() {
            None
        } else {
            Some(pattern.to_string())
        };
        self.recompile_name_filter(cx);
        if !pattern.is_empty()
            && self.settings.name_filter.last().map(String::as_str)
                != Some(pattern)
        {
            self.settings.name_filter.push(pattern.to_string());
        }
        if pattern.is_empty() {
            log::push(LogLevel::Info, "Filter cleared", cx);
        } else {
            log::push(LogLevel::Info, format!("Filter set: {pattern}"), cx);
        }
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Recompile [`Self::name_filter`] from the current quick pattern
    /// and the filter editor rules, logging any glob compilation issues.
    fn recompile_name_filter(&mut self, cx: &mut Context<Self>) {
        let pattern = self.filter_current.clone().unwrap_or_default();
        self.name_filter =
            compile_name_filters(&pattern, &self.settings.filter_rules);
        if let Some(filter) = &self.name_filter
            && !filter.compilation_errors().is_empty()
        {
            log::push(
                LogLevel::Warning,
                format!(
                    "Filter pattern issues: {}",
                    filter.compilation_errors().join("; ")
                ),
                cx,
            );
        }
    }

    /// Display-order position of the entry with the given name.
    fn display_index_of_name(&self, name: &str) -> Option<usize> {
        self.tree_rows
            .iter()
            .position(|row| self.entry_name_at_row(row) == name)
    }

    /// Name of the entry a tree row points at.
    fn entry_name_at_row<'a>(&'a self, row: &'a TreeRow) -> &'a str {
        let entries = match &row.parent {
            Some(sub) => &sub.entries,
            None => {
                return self
                    .comparison
                    .as_ref()
                    .and_then(|c| c.entries.get(row.entry_index))
                    .map_or("", |e| e.name.as_str());
            }
        };
        entries.get(row.entry_index).map_or("", |e| e.name.as_str())
    }

    /// Recompute the visible tree rows from the comparison, sort,
    /// filters, and expansion set. The multi-selection is dropped because
    /// the visible row set changed.
    fn recompute_display_order(&mut self) {
        self.selected_paths.clear();
        self.tree_rows = self.comparison.as_ref().map_or_else(Vec::new, |c| {
            compute_tree_rows(
                c,
                self.sort_key,
                self.sort_descending,
                &self.filters,
                self.name_filter.as_ref(),
                &self.expanded,
            )
        });
    }

    /// Expand or collapse the directory with the given root-relative
    /// path, keeping the selection on the same entry by name.
    pub fn toggle_expanded(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_string());
        }
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Set the expansion state of the directory at `path`. A no-op when
    /// the directory already has that state, so the menu's separate
    /// Expand and Collapse items never toggle each other by accident.
    pub fn set_dir_expanded(
        &mut self,
        path: &str,
        expanded: bool,
        cx: &mut Context<Self>,
    ) {
        let changed = if expanded {
            self.expanded.insert(path.to_string())
        } else {
            self.expanded.remove(path)
        };
        if !changed {
            return;
        }
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Expand every directory in the loaded tree.
    pub fn expand_all(&mut self, cx: &mut Context<Self>) {
        self.apply_expansion(usize::MAX, cx);
    }

    /// Collapse every expanded directory.
    pub fn collapse_all(&mut self, cx: &mut Context<Self>) {
        self.apply_expansion(0, cx);
    }

    /// Rebuild the expansion set to the directories within `depth`
    /// levels (`0` collapses everything, `usize::MAX` expands
    /// everything), keeping the selection on the same entry by name.
    fn apply_expansion(&mut self, depth: usize, cx: &mut Context<Self>) {
        self.expanded.clear();
        if depth > 0
            && let Some(comparison) = &self.comparison
        {
            collect_dir_paths(comparison, depth, &mut self.expanded);
        }
        let selected_name = self.selected_entry().map(|e| e.name.clone());
        self.recompute_display_order();
        self.selected_index = selected_name
            .as_deref()
            .and_then(|name| self.display_index_of_name(name))
            .unwrap_or(0);
        cx.notify();
    }

    /// Invert the multi-selection over the visible rows: selected rows
    /// become unselected and vice versa. The cursor row counts as
    /// selected.
    pub fn invert_selection(&mut self, cx: &mut Context<Self>) {
        let cursor_path = self
            .tree_rows
            .get(self.selected_index)
            .map(|row| row.path().to_string());
        for row in &self.tree_rows {
            let path = row.path();
            let was_selected = self.selected_paths.contains(path)
                || cursor_path.as_deref() == Some(path);
            if was_selected {
                self.selected_paths.remove(path);
            } else {
                self.selected_paths.insert(path.to_string());
            }
        }
        cx.notify();
    }

    /// Select every visible file row (the toolbar's Select ▸ Select
    /// files by filter command): the rows already pass the quick
    /// pattern and the editor rules, so this selects what the filter
    /// leaves visible. Directories stay out of the selection.
    pub fn select_by_filter(&mut self, cx: &mut Context<Self>) {
        self.selected_paths = self.visible_file_paths().into_iter().collect();
        cx.notify();
    }

    /// Root-relative paths of every visible file row, in display order
    /// (the Sessions ▸ Export filenames command writes these).
    pub fn visible_file_paths(&self) -> Vec<String> {
        (0..self.tree_rows.len())
            .filter_map(|i| self.entry_at(i))
            .filter(|e| !entry_is_dir(e))
            .map(entry_tree_path)
            .collect()
    }

    /// Point `side` at `path`, keeping the other side, and re-compare.
    ///
    /// This is the "compare now" of the per-pane path bar: editing one
    /// side rebuilds the compared pair endpoint and reloads.
    pub fn set_side_path(
        &mut self,
        side: Side,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        match side {
            Side::Left => self.left = self.left.with_path(path),
            Side::Right => self.right = self.right.with_path(path),
        }
        self.root_left = self.left.clone();
        self.root_right = self.right.clone();
        self.nav_steps.clear();
        self.notice = None;
        self.expanded.clear();
        self.record_history();
        self.load_comparison(cx);
    }

    /// Set whether the comparison hashes file contents, then reload.
    ///
    /// Backs the "Compare contents" submenu: content hashing versus a
    /// metadata-only (size and date) comparison.
    pub fn set_compare_files(
        &mut self,
        compare_files: bool,
        cx: &mut Context<Self>,
    ) {
        if self.settings.compare_files == compare_files {
            return;
        }
        self.settings.compare_files = compare_files;
        self.reload(cx);
    }

    /// Toggle `name` in the session's ignore list.
    pub fn toggle_ignored(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(pos) = self.settings.ignored.iter().position(|n| n == name)
        {
            self.settings.ignored.remove(pos);
        } else {
            self.settings.ignored.push(name.to_string());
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

    /// Inject a comparison result without running the async load.
    #[cfg(test)]
    pub(crate) fn set_comparison_for_test(
        &mut self,
        comparison: DirComparison,
    ) {
        self.comparison = Some(comparison);
        self.recompute_display_order();
        self.selected_index = 0;
    }

    /// Whether the auto-load has been triggered.
    #[allow(dead_code)]
    pub fn auto_loaded(&self) -> bool {
        self.comparison.is_some() || self.loading || self.error.is_some()
    }

    /// Mark auto-load as triggered and start loading if not already done.
    pub fn trigger_auto_load(&mut self, cx: &mut Context<Self>) {
        if !self.loading && self.comparison.is_none() && self.error.is_none() {
            self.load_comparison(cx);
        }
    }
}

impl gpui::Focusable for AppState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

// ---------------------------------------------------------------------------
// Status summary helpers
// ---------------------------------------------------------------------------

/// Format a file size in human-readable form for metadata displays.
fn format_size_display(bytes: u64) -> String {
    crate::folder_table::format_size(bytes)
}

/// Metadata of the selected entry, rendered by the Attributes modal.
pub struct AttributesDetail {
    /// Entry name.
    pub name: String,
    /// Comparison status.
    pub status: String,
    /// Left side description.
    pub left: String,
    /// Right side description.
    pub right: String,
}

/// Summary counts for the comparison results.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusSummary {
    /// Total number of entries.
    pub total: usize,
    /// Number of entries that are directories on either side.
    pub dirs: usize,
    /// Number of entries that are files on both existing sides.
    pub files: usize,
    /// Number of identical entries.
    pub same: usize,
    /// Number of different entries.
    pub different: usize,
    /// Number of orphan entries (exist on one side only).
    pub orphans: usize,
}

impl StatusSummary {
    /// Compute status summary over an arbitrary set of entries, e.g. the
    /// visible rows of a filtered table.
    pub fn from_entries<'a>(
        entries: impl Iterator<Item = &'a DirEntry>,
    ) -> Self {
        let mut summary = Self::default();
        for entry in entries {
            summary.total += 1;
            if entry_is_dir(entry) {
                summary.dirs += 1;
            } else {
                summary.files += 1;
            }
            match status_category(&entry.status) {
                StatusCategory::Same => summary.same += 1,
                StatusCategory::Different => summary.different += 1,
                StatusCategory::Orphan => summary.orphans += 1,
            }
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use cocomo_lib::{DirComparison, EntryInfo};
    use gpui::{AppContext as _, TestAppContext};

    use super::*;

    fn info(path: &str, size: u64, modified: &str) -> EntryInfo {
        EntryInfo {
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            path: path.to_string(),
            size,
            modified: modified.to_string(),
            is_dir: false,
            is_symlink: false,
            hash: None,
        }
    }

    fn dir_info(path: &str) -> EntryInfo {
        EntryInfo {
            is_dir: true,
            ..info(path, 0, "")
        }
    }

    /// A link entry carrying directory metadata, as a scan with link
    /// resolution records a link to a directory.
    fn link_dir_info(path: &str) -> EntryInfo {
        EntryInfo {
            is_symlink: true,
            ..dir_info(path)
        }
    }

    fn entry(
        name: &str,
        status: DirEntryStatus,
        left: Option<EntryInfo>,
        right: Option<EntryInfo>,
    ) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            status,
            left,
            right,
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    fn comparison(entries: Vec<DirEntry>) -> DirComparison {
        DirComparison {
            entries,
            counts: HashMap::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Install a tokio runtime handle so code paths that spawn through
    /// the runtime bridge work in tests. The runtime must stay alive for
    /// the test's duration, so the caller keeps the returned value.
    fn init_tokio_handle() -> tokio::runtime::Runtime {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        crate::runtime::set_handle();
        rt
    }

    /// Register the log globals that `log::push` requires.
    fn init_log_globals(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::log::LogBuffer::default());
        });
    }

    fn sample_entries() -> Vec<DirEntry> {
        vec![
            entry(
                "delta.txt",
                DirEntryStatus::RightNewer,
                Some(info("delta.txt", 300, "2026-01-03T10:00:00+00:00")),
                Some(info("delta.txt", 400, "2026-01-04T10:00:00+00:00")),
            ),
            entry(
                "Alpha.txt",
                DirEntryStatus::Same,
                Some(info("Alpha.txt", 100, "2026-01-01T10:00:00+00:00")),
                Some(info("Alpha.txt", 100, "2026-01-01T10:00:00+00:00")),
            ),
            entry(
                "charlie.txt",
                DirEntryStatus::LeftOrphan,
                Some(info("charlie.txt", 200, "2026-01-02T10:00:00+00:00")),
                None,
            ),
            entry(
                "bravo.txt",
                DirEntryStatus::RightOrphan,
                None,
                Some(info("bravo.txt", 500, "2026-01-05T10:00:00+00:00")),
            ),
        ]
    }

    fn names_in_order<'a>(
        entries: &'a [DirEntry],
        order: &[usize],
    ) -> Vec<&'a str> {
        order.iter().map(|&i| entries[i].name.as_str()).collect()
    }

    #[test]
    fn name_sort_is_case_insensitive_in_both_directions() {
        let entries = sample_entries();
        let filters = DisplayFilters::default();
        let asc = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &filters,
            None,
        );
        assert_eq!(
            names_in_order(&entries, &asc),
            ["Alpha.txt", "bravo.txt", "charlie.txt", "delta.txt"]
        );
        let desc = compute_display_order(
            &entries,
            SortKey::Name,
            true,
            &filters,
            None,
        );
        assert_eq!(
            names_in_order(&entries, &desc),
            ["delta.txt", "charlie.txt", "bravo.txt", "Alpha.txt"]
        );
    }

    #[test]
    fn status_sort_groups_by_status() {
        let entries = sample_entries();
        let asc = compute_display_order(
            &entries,
            SortKey::Status,
            false,
            &DisplayFilters::default(),
            None,
        );
        // DirEntryStatus order follows the raw bits: Same < RightNewer
        // < LeftOrphan < RightOrphan.
        assert_eq!(
            names_in_order(&entries, &asc),
            ["Alpha.txt", "delta.txt", "charlie.txt", "bravo.txt"]
        );
    }

    #[test]
    fn size_sort_orders_orphans_by_their_existing_side() {
        let entries = sample_entries();
        let filters = DisplayFilters::default();
        let asc = compute_display_order(
            &entries,
            SortKey::SizeLeft,
            false,
            &filters,
            None,
        );
        // Left sizes: 100, 200, 300; bravo.txt has no left side and
        // orders by its right size (500) instead of being pinned last.
        assert_eq!(
            names_in_order(&entries, &asc),
            ["Alpha.txt", "charlie.txt", "delta.txt", "bravo.txt"]
        );
        let desc = compute_display_order(
            &entries,
            SortKey::SizeLeft,
            true,
            &filters,
            None,
        );
        assert_eq!(
            names_in_order(&entries, &desc),
            ["bravo.txt", "delta.txt", "charlie.txt", "Alpha.txt"]
        );
        // The right-side key mirrors the fallback: charlie.txt (left
        // orphan) orders by its left size (200).
        let asc = compute_display_order(
            &entries,
            SortKey::SizeRight,
            false,
            &filters,
            None,
        );
        assert_eq!(
            names_in_order(&entries, &asc),
            ["Alpha.txt", "charlie.txt", "delta.txt", "bravo.txt"]
        );
    }

    #[test]
    fn size_sort_keeps_directories_before_files_in_both_directions() {
        let mut entries = sample_entries();
        entries.push(entry(
            "sub",
            DirEntryStatus::Same,
            Some(dir_info("sub")),
            Some(dir_info("sub")),
        ));
        let filters = DisplayFilters::default();
        // The directory leads the level even though its size would place
        // it among the smallest files; the key orders within the groups.
        let asc = compute_display_order(
            &entries,
            SortKey::SizeLeft,
            false,
            &filters,
            None,
        );
        assert_eq!(
            names_in_order(&entries, &asc),
            ["sub", "Alpha.txt", "charlie.txt", "delta.txt", "bravo.txt"]
        );
        let desc = compute_display_order(
            &entries,
            SortKey::SizeLeft,
            true,
            &filters,
            None,
        );
        assert_eq!(
            names_in_order(&entries, &desc),
            ["sub", "bravo.txt", "delta.txt", "charlie.txt", "Alpha.txt"]
        );
    }

    #[test]
    fn name_sort_keeps_directories_before_files() {
        let mut entries = sample_entries();
        entries.push(entry(
            "sub",
            DirEntryStatus::Same,
            Some(dir_info("sub")),
            Some(dir_info("sub")),
        ));
        // Even the name sort keeps the tree skeleton grouped: `sub`
        // leads instead of interleaving between `charlie.txt` and
        // `delta.txt`.
        let asc = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &DisplayFilters::default(),
            None,
        );
        assert_eq!(
            names_in_order(&entries, &asc),
            ["sub", "Alpha.txt", "bravo.txt", "charlie.txt", "delta.txt"]
        );
    }

    #[test]
    fn date_sort_orders_by_right_side_modified() {
        let entries = sample_entries();
        let asc = compute_display_order(
            &entries,
            SortKey::DateRight,
            false,
            &DisplayFilters::default(),
            None,
        );
        // Right dates: Alpha 01-01, delta 01-04, bravo 01-05; charlie
        // has no right side and orders by its left date (01-02).
        assert_eq!(
            names_in_order(&entries, &asc),
            ["Alpha.txt", "charlie.txt", "delta.txt", "bravo.txt"]
        );
    }

    #[test]
    fn filters_exclude_hidden_categories_from_the_display_order() {
        let entries = sample_entries();
        let filters = DisplayFilters {
            show_statuses: DirEntryStatus::all() ^ DirEntryStatus::EQUAL,
            ..DisplayFilters::default()
        };
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &filters,
            None,
        );
        assert_eq!(
            names_in_order(&entries, &order),
            ["bravo.txt", "charlie.txt", "delta.txt"]
        );
    }

    #[test]
    fn name_filter_include_token_shows_only_matches() {
        let entries = sample_entries();
        let filter = compile_name_filters("charlie*", &[]).unwrap();
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &DisplayFilters::default(),
            Some(&filter),
        );
        assert_eq!(names_in_order(&entries, &order), ["charlie.txt"]);
    }

    #[test]
    fn name_filter_combines_include_and_exclude_tokens() {
        let entries = sample_entries();
        let filter = compile_name_filters("*.txt !delta*", &[]).unwrap();
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &DisplayFilters::default(),
            Some(&filter),
        );
        assert_eq!(
            names_in_order(&entries, &order),
            ["Alpha.txt", "bravo.txt", "charlie.txt"]
        );
    }

    #[test]
    fn name_filter_always_passes_directories() {
        let mut entries = sample_entries();
        entries.push(entry(
            "sub",
            DirEntryStatus::Same,
            Some(dir_info("sub")),
            Some(dir_info("sub")),
        ));
        let filter = compile_name_filters("*.rs", &[]).unwrap();
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &DisplayFilters::default(),
            Some(&filter),
        );
        // No file matches `*.rs`, but the directory stays so its
        // children remain reachable.
        assert_eq!(names_in_order(&entries, &order), ["sub"]);
    }

    #[test]
    fn compile_name_filter_returns_none_without_tokens() {
        assert!(compile_name_filters("", &[]).is_none());
        assert!(compile_name_filters("   ", &[]).is_none());
        assert!(compile_name_filters("!", &[]).is_none());
    }

    #[test]
    fn compile_name_filter_merges_editor_rules_with_the_quick_pattern() {
        // The include rule `charlie*` joins the quick pattern's
        // includes; the exclude rule drops delta from the result.
        let filter = compile_name_filters(
            "delta*",
            &["charlie*".to_string(), "!delta.txt".to_string()],
        )
        .unwrap();
        assert!(filter.passes("charlie.txt", &DirEntryStatus::LeftOrphan));
        assert!(!filter.passes("delta.txt", &DirEntryStatus::RightNewer));
        assert!(!filter.passes("Alpha.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn compile_name_filters_prefixed_grammar() {
        // The shared token grammar is available in the toolbar: `re:`
        // matches via regex, `name:` matches the exact name.
        let filter = compile_name_filters(r"re:^alpha", &[]).unwrap();
        assert!(filter.passes("alpha.txt", &DirEntryStatus::Same));
        assert!(!filter.passes("beta.txt", &DirEntryStatus::Same));

        let filter = compile_name_filters("name:delta*.txt", &[]).unwrap();
        assert!(filter.passes("delta*.txt", &DirEntryStatus::Same));
        assert!(!filter.passes("delta1.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn every_preset_round_trips_through_its_filter_state() {
        for preset in FilterPreset::ALL {
            assert_eq!(
                FilterPreset::matching(&preset.filters()),
                Some(preset),
                "{} must match its own filters",
                preset.label()
            );
        }
    }

    #[test]
    fn directional_presets_narrow_by_newer_side() {
        let entries = sample_entries();
        // delta.txt is the only differing entry and its right side is
        // newer, so the left-newer preset hides everything.
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &FilterPreset::LeftNewer.filters(),
            None,
        );
        assert!(names_in_order(&entries, &order).is_empty());
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &FilterPreset::RightNewer.filters(),
            None,
        );
        assert_eq!(names_in_order(&entries, &order), ["delta.txt"]);
    }

    #[test]
    fn orphan_side_presets_narrow_by_side() {
        let entries = sample_entries();
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &FilterPreset::LeftOrphans.filters(),
            None,
        );
        assert_eq!(names_in_order(&entries, &order), ["charlie.txt"]);
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &FilterPreset::RightOrphans.filters(),
            None,
        );
        assert_eq!(names_in_order(&entries, &order), ["bravo.txt"]);
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &FilterPreset::OrphansOnly.filters(),
            None,
        );
        assert_eq!(
            names_in_order(&entries, &order),
            ["bravo.txt", "charlie.txt"]
        );
    }

    #[test]
    fn combined_presets_keep_newer_and_same_side_orphans() {
        let entries = sample_entries();
        // delta.txt is right-newer, so only the right-side combination
        // shows it (alongside the right orphan).
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &FilterPreset::LeftNewerAndOrphans.filters(),
            None,
        );
        assert_eq!(names_in_order(&entries, &order), ["charlie.txt"]);
        let order = compute_display_order(
            &entries,
            SortKey::Name,
            false,
            &FilterPreset::RightNewerAndOrphans.filters(),
            None,
        );
        assert_eq!(
            names_in_order(&entries, &order),
            ["bravo.txt", "delta.txt"]
        );
    }

    #[gpui::test]
    fn set_sort_toggles_direction_on_the_active_key(cx: &mut TestAppContext) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // Default sort is ascending by name.
            assert_eq!(state.sort_key(), SortKey::Name);
            assert!(!state.is_sort_descending());

            state.set_sort(SortKey::Name, cx);
            assert_eq!(state.sort_key(), SortKey::Name);
            assert!(state.is_sort_descending());

            // Switching keys resets to ascending.
            state.set_sort(SortKey::Status, cx);
            assert_eq!(state.sort_key(), SortKey::Status);
            assert!(!state.is_sort_descending());
        });
    }

    #[gpui::test]
    fn set_sort_preserves_selection_by_entry_name(cx: &mut TestAppContext) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // Name ascending: delta.txt is the last row.
            state.select_row(3, cx);
            assert_eq!(state.selected_entry().unwrap().name, "delta.txt");

            // Reversing the order moves delta.txt to the front; the
            // selection must follow the entry, not the row index.
            state.set_sort(SortKey::Name, cx);
            assert_eq!(state.selected_index(), 0);
            assert_eq!(state.selected_entry().unwrap().name, "delta.txt");
        });
    }

    #[gpui::test]
    fn entry_at_and_side_paths_map_through_the_display_order(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            assert_eq!(state.entry_count(), 4);
            assert_eq!(state.entry_at(0).unwrap().name, "Alpha.txt");
            assert!(state.entry_at(4).is_none());

            state.select_row(3, cx);
            assert_eq!(
                state.selected_left_path().as_deref(),
                Some("/left/delta.txt")
            );
            assert_eq!(
                state.selected_right_path().as_deref(),
                Some("/right/delta.txt")
            );
        });
    }

    /// An orphan entry has no side on the missing side, so there is no
    /// path to copy for it.
    #[gpui::test]
    fn side_paths_are_none_for_the_missing_side_of_an_orphan(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // Name ascending: row 1 is the right orphan.
            state.select_row(1, cx);
            assert_eq!(state.selected_entry().unwrap().name, "bravo.txt");
            assert!(state.selected_left_path().is_none());
            assert_eq!(
                state.selected_right_path().as_deref(),
                Some("/right/bravo.txt")
            );

            // Row 2 is the left orphan.
            state.select_row(2, cx);
            assert_eq!(state.selected_entry().unwrap().name, "charlie.txt");
            assert_eq!(
                state.selected_left_path().as_deref(),
                Some("/left/charlie.txt")
            );
            assert!(state.selected_right_path().is_none());
        });
    }

    /// A selection that is a file on both sides yields the endpoints a
    /// two-way merge seeds from; orphans do not.
    #[gpui::test]
    fn selected_merge_pair_requires_a_file_on_both_sides(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // The name-sorted display starts on the identical file.
            assert_eq!(state.selected_entry().unwrap().name, "Alpha.txt");
            let (left, right) =
                state.selected_merge_pair().expect("a file on both sides");
            assert_eq!(left.path().to_string_lossy(), "/left/Alpha.txt");
            assert_eq!(right.path().to_string_lossy(), "/right/Alpha.txt");

            // An orphan has no counterpart to merge against.
            state.select_row(2, cx);
            assert_eq!(state.selected_entry().unwrap().name, "charlie.txt");
            assert!(state.selected_merge_pair().is_none());
        });
    }

    /// A directory pair is not a merge candidate.
    #[gpui::test]
    fn selected_merge_pair_rejects_directories(cx: &mut TestAppContext) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![entry(
                "sub",
                DirEntryStatus::LeftNewer,
                Some(dir_info("sub")),
                Some(dir_info("sub")),
            )]));
            state
        });

        state.update(cx, |state, _| {
            assert!(state.selected_merge_pair().is_none());
        });
    }

    #[test]
    fn entry_endpoints_join_side_paths_onto_the_comparison_root() {
        let entry = entry(
            "sub",
            DirEntryStatus::Same,
            Some(info("sub", 1, "")),
            Some(info("other/sub", 1, "")),
        );
        let (left, right) = entry_endpoints(
            &entry,
            &Endpoint::local("/left"),
            &Endpoint::local("/right"),
        );
        assert_eq!(left.display(), "/left/sub");
        assert_eq!(right.display(), "/right/other/sub");
    }

    /// A pure unit test of the umbrella/sub toggle semantics behind the
    /// View menu's filter items.
    #[test]
    fn status_filter_umbrella_and_sub_toggles() {
        let all = DirEntryStatus::all();
        // Hiding an umbrella clears both sub-bits together.
        let hidden = StatusFilter::Different.toggle(all);
        assert!(!StatusFilter::Different.is_shown(hidden));
        assert!(!StatusFilter::LeftNewer.is_shown(hidden));
        assert!(!StatusFilter::RightNewer.is_shown(hidden));

        // A sub toggle flips one bit; its umbrella reads unchecked while
        // the sibling stays hidden.
        let partial = StatusFilter::LeftNewer.toggle(hidden);
        assert!(StatusFilter::LeftNewer.is_shown(partial));
        assert!(!StatusFilter::RightNewer.is_shown(partial));
        assert!(!StatusFilter::Different.is_shown(partial));

        // Toggling a partial umbrella shows both sub-bits again.
        let restored = StatusFilter::Different.toggle(partial);
        assert!(StatusFilter::Different.is_shown(restored));
        assert_eq!(restored, all);
    }

    #[gpui::test]
    fn toggle_status_filter_hides_a_group_and_restores_selection(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // Name ascending: Alpha.txt (Same) is the first row.
            state.select_row(0, cx);
            state.toggle_status_filter(StatusFilter::Equal, cx);

            assert_eq!(state.entry_count(), 3);
            // Hiding the identical group from "All" lands exactly on the
            // "No identical" preset.
            assert_eq!(state.filter_preset(), Some(FilterPreset::NoSame));
            // The selected Same entry vanished; selection falls back to
            // the first visible row.
            assert_eq!(state.selected_index(), 0);
            assert_eq!(state.entry_at(0).unwrap().name, "bravo.txt");

            // A visible selection survives toggling another filter.
            state.select_row(2, cx);
            assert_eq!(state.selected_entry().unwrap().name, "delta.txt");
            state.toggle_status_filter(StatusFilter::Orphans, cx);
            assert_eq!(state.entry_count(), 1);
            assert_eq!(state.selected_entry().unwrap().name, "delta.txt");

            // Restoring both filters brings every row back.
            state.toggle_status_filter(StatusFilter::Orphans, cx);
            state.toggle_status_filter(StatusFilter::Equal, cx);
            assert_eq!(state.entry_count(), 4);
            assert_eq!(state.filter_preset(), Some(FilterPreset::All));
        });
    }

    #[gpui::test]
    fn set_filter_preset_applies_the_preset_and_keeps_selection(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            assert_eq!(state.filter_preset(), Some(FilterPreset::All));
            // Name ascending: delta.txt (RightNewer) is the fourth row.
            state.select_row(3, cx);
            state.set_filter_preset(FilterPreset::RightNewer, cx);

            assert_eq!(state.entry_count(), 1);
            assert_eq!(state.filter_preset(), Some(FilterPreset::RightNewer));
            // The selected entry stays visible and selected.
            assert_eq!(state.selected_entry().unwrap().name, "delta.txt");

            // A left-side preset hides the selection; index falls back.
            state.set_filter_preset(FilterPreset::LeftOrphans, cx);
            assert_eq!(state.entry_count(), 1);
            assert_eq!(state.entry_at(0).unwrap().name, "charlie.txt");
            assert_eq!(state.selected_index(), 0);
        });
    }

    #[gpui::test]
    fn next_difference_walks_visible_differences_and_wraps(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // Name ascending: Alpha.txt (Same), bravo.txt (RightOrphan),
            // charlie.txt (LeftOrphan), delta.txt (RightNewer).
            state.select_row(0, cx);

            state.select_next_difference(cx);
            assert_eq!(state.selected_index(), 1);
            state.select_next_difference(cx);
            assert_eq!(state.selected_index(), 2);
            state.select_next_difference(cx);
            assert_eq!(state.selected_index(), 3);
            // Wraps around to the first difference, skipping the leading
            // identical row.
            state.select_next_difference(cx);
            assert_eq!(state.selected_index(), 1);

            state.select_previous_difference(cx);
            assert_eq!(state.selected_index(), 3);
        });
    }

    #[gpui::test]
    fn difference_walking_respects_filters_and_noops_without_differences(
        cx: &mut TestAppContext,
    ) {
        // Only identical entries: walking must not move the selection.
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![entry(
                "a.txt",
                DirEntryStatus::Same,
                Some(info("a.txt", 1, "")),
                Some(info("a.txt", 1, "")),
            )]));
            state
        });
        state.update(cx, |state, cx| {
            state.select_next_difference(cx);
            assert_eq!(state.selected_index(), 0);
        });

        // With differences hidden, walking skips the hidden rows.
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });
        state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::Orphans, cx);
            // Visible: Alpha.txt (Same), delta.txt (RightNewer).
            state.select_row(0, cx);
            state.select_next_difference(cx);
            assert_eq!(state.selected_entry().unwrap().name, "delta.txt");
            // Wrapping skips the hidden orphans and the visible Same row.
            state.select_next_difference(cx);
            assert_eq!(state.selected_entry().unwrap().name, "delta.txt");
        });
    }

    #[gpui::test]
    fn swap_sides_exchanges_endpoints_roots_and_step_sides(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });

        state.update(cx, |state, _| {
            // Exercise the pure bookkeeping half of the swap; the
            // public method mirrors the comparison in place and is
            // covered by the dedicated swap test below.
            state.nav_steps.push(NavStep {
                label: "sub".into(),
                left: "sub".into(),
                right: "other/sub".into(),
            });
            state.left = state.left.join("sub");
            state.right = state.right.join("other/sub");
            state.swap_sides_in_place();
            assert_eq!(state.left.display(), "/right/other/sub");
            assert_eq!(state.right.display(), "/left/sub");
            assert_eq!(state.root_left.display(), "/right");
            assert_eq!(state.root_right.display(), "/left");
            assert_eq!(state.nav_steps[0].left, "other/sub");
            assert_eq!(state.nav_steps[0].right, "sub");
        });
    }

    #[gpui::test]
    fn swap_sides_mirrors_comparison_and_reapplies_filters(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });

        state.update(cx, |state, cx| {
            state.set_comparison_for_test(comparison(sample_entries()));
            // The sample has no left-newer entry, so the preset hides
            // every row before the swap.
            state.set_filter_preset(FilterPreset::LeftNewer, cx);
            assert!(state.tree_rows.is_empty());

            state.swap_sides(cx);

            // No reload: the displayed comparison was mirrored in place.
            assert!(!state.loading);
            // delta.txt was right-newer and is now the only visible
            // left-newer row.
            assert_eq!(state.tree_rows.len(), 1);
            let entry = state.selected_entry().unwrap();
            assert_eq!(entry.name, "delta.txt");
            assert_eq!(entry.status, DirEntryStatus::LeftNewer);
            // The side metadata followed the swap.
            assert_eq!(entry.left.as_ref().unwrap().size, 400);
            assert_eq!(entry.right.as_ref().unwrap().size, 300);

            // The left orphan became a right orphan.
            let entries = &state.comparison.as_ref().unwrap().entries;
            let charlie =
                entries.iter().find(|e| e.name == "charlie.txt").unwrap();
            assert_eq!(charlie.status, DirEntryStatus::RightOrphan);
            assert!(charlie.left.is_none());
            assert!(charlie.right.is_some());
        });
    }

    #[test]
    fn endpoints_at_depth_join_each_step_side() {
        let root_left = Endpoint::local("/left");
        let root_right = Endpoint::local("/right");
        let steps = vec![
            NavStep {
                label: "sub".into(),
                left: "sub".into(),
                right: "other/sub".into(),
            },
            NavStep {
                label: "inner".into(),
                left: "inner".into(),
                right: "inner".into(),
            },
        ];
        let (left, right) = endpoints_at_depth(&root_left, &root_right, &[]);
        assert_eq!(left.display(), "/left");
        assert_eq!(right.display(), "/right");
        let (left, right) =
            endpoints_at_depth(&root_left, &root_right, &steps);
        assert_eq!(left.display(), "/left/sub/inner");
        assert_eq!(right.display(), "/right/other/sub/inner");
        let (left, right) =
            endpoints_at_depth(&root_left, &root_right, &steps[..1]);
        assert_eq!(left.display(), "/left/sub");
        assert_eq!(right.display(), "/right/other/sub");
    }

    #[test]
    fn nav_step_records_both_side_paths() {
        let dir_entry = entry(
            "sub",
            DirEntryStatus::Same,
            Some(info("sub", 1, "")),
            Some(info("other/sub", 1, "")),
        );
        let step = nav_step_for(&dir_entry);
        assert_eq!(step.label, "sub");
        assert_eq!(step.left, "sub");
        assert_eq!(step.right, "other/sub");

        // A missing side falls back to the entry name.
        let orphan = entry(
            "only.txt",
            DirEntryStatus::LeftOrphan,
            Some(info("only.txt", 1, "")),
            None,
        );
        let step = nav_step_for(&orphan);
        assert_eq!(step.right, "only.txt");
    }

    #[test]
    fn transfer_plan_maps_orphans_without_confirmation() {
        let right_orphan = entry(
            "new.txt",
            DirEntryStatus::RightOrphan,
            None,
            Some(info("nested/new.txt", 7, "")),
        );
        let plan = transfer_plan_for(&right_orphan, TransferAction::CopyLeft)
            .unwrap();
        assert_eq!(plan.item.action, TransferAction::CopyLeft);
        assert_eq!(plan.item.name, "new.txt");
        assert_eq!(plan.item.rel_path, "nested/new.txt");
        assert!(!plan.confirm);

        let left_orphan = entry(
            "old.txt",
            DirEntryStatus::LeftOrphan,
            Some(info("old.txt", 3, "")),
            None,
        );
        let plan = transfer_plan_for(&left_orphan, TransferAction::CopyRight)
            .unwrap();
        assert_eq!(plan.item.action, TransferAction::CopyRight);
        assert_eq!(plan.item.rel_path, "old.txt");
        assert!(!plan.confirm);

        // The reverse directions have no source on the missing side.
        assert!(
            transfer_plan_for(&right_orphan, TransferAction::CopyRight)
                .is_none()
        );
        assert!(
            transfer_plan_for(&left_orphan, TransferAction::CopyLeft)
                .is_none()
        );
    }

    #[test]
    fn transfer_plan_offers_overwrite_copies_for_differing_entries() {
        let different = entry(
            "both.txt",
            DirEntryStatus::DIFFERENT,
            Some(info("both.txt", 1, "")),
            Some(info("both.txt", 2, "")),
        );
        // Both copy directions exist and each overwrites the target, so
        // both require confirmation.
        let plan =
            transfer_plan_for(&different, TransferAction::CopyRight).unwrap();
        assert!(plan.confirm);
        assert_eq!(plan.item.rel_path, "both.txt");
        let plan =
            transfer_plan_for(&different, TransferAction::CopyLeft).unwrap();
        assert!(plan.confirm);

        // Moves and deletes are offered for differing entries and always
        // confirm.
        assert!(
            transfer_plan_for(&different, TransferAction::MoveRight)
                .unwrap()
                .confirm
        );
        assert!(
            transfer_plan_for(&different, TransferAction::DeleteLeft)
                .unwrap()
                .confirm
        );

        // Identical entries offer no copy or move, but deletes still
        // apply: they remove content, not reconcile it.
        let same = entry(
            "same.txt",
            DirEntryStatus::Same,
            Some(info("same.txt", 1, "")),
            Some(info("same.txt", 1, "")),
        );
        assert!(transfer_plan_for(&same, TransferAction::CopyRight).is_none());
        assert!(transfer_plan_for(&same, TransferAction::MoveRight).is_none());
        assert!(
            transfer_plan_for(&same, TransferAction::DeleteLeft)
                .unwrap()
                .confirm
        );
        assert!(
            transfer_plan_for(&same, TransferAction::DeleteRight).is_some()
        );
    }

    #[test]
    fn transfer_plan_blocks_name_conflicts() {
        // Both halves of a file-vs-directory clash are blocked for copy
        // and move even though their orphan statuses would map to a copy
        // direction.
        let mut file_half = entry(
            "notes",
            DirEntryStatus::LeftOrphan,
            Some(info("notes", 4, "")),
            None,
        );
        file_half.name_conflict = true;
        assert!(
            transfer_plan_for(&file_half, TransferAction::CopyRight).is_none()
        );

        let mut dir_half = entry(
            "notes",
            DirEntryStatus::RightOrphan,
            None,
            Some(info("notes", 4096, "")),
        );
        dir_half.name_conflict = true;
        assert!(
            transfer_plan_for(&dir_half, TransferAction::CopyLeft).is_none()
        );

        // Deletes stay offered for each half: removing one side of a
        // clash is a valid cleanup, on the side that holds the entry.
        assert!(
            transfer_plan_for(&file_half, TransferAction::DeleteLeft)
                .is_some()
        );
        assert!(
            transfer_plan_for(&file_half, TransferAction::DeleteRight)
                .is_none()
        );
        assert!(
            transfer_plan_for(&dir_half, TransferAction::DeleteRight)
                .is_some()
        );
        assert!(
            transfer_plan_for(&dir_half, TransferAction::DeleteLeft).is_none()
        );
    }

    #[test]
    fn transfer_plan_offers_deletes_for_every_status() {
        // A delete is offered on every side that holds the entry,
        // whatever the comparison status says.
        let cases = [
            (DirEntryStatus::Same, true, true),
            (DirEntryStatus::Equal, true, true),
            (DirEntryStatus::DIFFERENT, true, true),
            (DirEntryStatus::LeftOrphan, true, false),
            (DirEntryStatus::RightOrphan, false, true),
        ];
        for (status, on_left, on_right) in cases {
            let entry = entry(
                "x.txt",
                status,
                on_left.then(|| info("x.txt", 1, "")),
                on_right.then(|| info("x.txt", 1, "")),
            );
            assert_eq!(
                transfer_plan_for(&entry, TransferAction::DeleteLeft)
                    .is_some(),
                on_left,
                "delete-left for {status:?}"
            );
            assert_eq!(
                transfer_plan_for(&entry, TransferAction::DeleteRight)
                    .is_some(),
                on_right,
                "delete-right for {status:?}"
            );
        }
    }

    #[gpui::test]
    fn transfer_plan_of_a_mismatched_direction_is_none(
        cx: &mut TestAppContext,
    ) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, _cx| {
            // Name ascending: row 2 is charlie.txt (LeftOrphan). Asking to
            // copy it to the left has no plan, so nothing can run in the
            // wrong direction.
            state.select_row(2, _cx);
            assert!(state.transfer_plan(TransferAction::CopyLeft).is_none());
            assert!(state.transfer_plan(TransferAction::CopyRight).is_some());
            assert!(!state.is_loading());
            assert!(state.busy_label().is_none());
            assert!(state.notice().is_none());
        });
    }

    #[gpui::test]
    fn select_all_entries_highlights_every_visible_row(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });
        state.update(cx, |state, cx| {
            state.set_comparison_for_test(comparison(sample_entries()));
            assert_eq!(state.entry_count(), 4);
            state.select_row(2, cx);
            // Before select-all only the cursor row is selected.
            assert!(state.is_row_selected(2));
            assert!(!state.is_row_selected(0));

            state.select_all_entries(cx);
            for ix in 0..state.entry_count() {
                assert!(
                    state.is_row_selected(ix),
                    "row {ix} must be selected"
                );
            }

            // Moving the cursor collapses back to a single selection.
            state.select_row(1, cx);
            assert!(state.is_row_selected(1));
            assert!(!state.is_row_selected(0));
            assert!(!state.is_row_selected(2));
        });
    }

    #[gpui::test]
    fn comparison_warnings_log_and_notice_without_error(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });
        let warnings = vec![
            ScanWarning {
                provider: "zip `a.zip`".to_string(),
                entry: "../evil\u{1b}[31m.txt".to_string(),
            },
            ScanWarning {
                provider: "zip `a.zip`".to_string(),
                entry: "C:\\evil.txt".to_string(),
            },
        ];
        state.update(cx, |state, cx| {
            state.surface_comparison_warnings(&warnings, cx);
            assert!(state.error().is_none());
            let notice = state.notice().expect("warning notice");
            assert!(notice.starts_with("2 comparison warnings: "));
            assert!(notice.contains("zip `a.zip`"));
            assert!(notice.contains("../evil\\e[31m.txt"));
            assert!(!notice.contains('\u{1b}'));
        });
        let logged: Vec<(LogLevel, String)> = cx
            .update(|cx| {
                cx.global::<crate::log::LogBuffer>()
                    .entries()
                    .map(|entry| (entry.level, entry.message.to_string()))
                    .collect()
            });
        assert_eq!(
            logged
                .iter()
                .filter(|(level, _)| *level == LogLevel::Warning)
                .count(),
            2
        );
        assert!(
            logged.iter().any(|(level, message)| {
                *level == LogLevel::Warning
                    && message.contains("../evil\\e[31m.txt")
            }),
            "warning not logged safely: {logged:?}"
        );
    }

    #[gpui::test]
    fn stop_keeps_results_and_aborts_loading(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // Simulate an in-flight load without spawning the real task.
            state.loading = true;
            state.busy_label = Some("scanning…".into());
            state.cancel_token = Some(CancellationToken::new());
            let entries_before = state.entry_count();

            state.stop(cx);

            assert!(!state.is_loading());
            assert!(state.busy_label().is_none());
            // The previously displayed comparison stays visible.
            assert_eq!(state.entry_count(), entries_before);
        });
    }

    #[gpui::test]
    fn history_records_navigation_and_steps_back(cx: &mut TestAppContext) {
        // Navigation restores go through the tokio bridge, so the test
        // installs a runtime handle for the duration.
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });

        state.update(cx, |state, _cx| {
            // A fresh session has nowhere to go back to.
            assert!(!state.can_go_back());
            assert!(!state.can_go_forward());

            // Recording a navigation step makes back available.
            state.nav_steps.push(NavStep {
                label: "sub".into(),
                left: "sub".into(),
                right: "sub".into(),
            });
            state.left = state.left.join("sub");
            state.right = state.right.join("sub");
            state.record_history();
            assert!(state.can_go_back());

            // Stepping back restores the session roots.
            state.history_pos -= 1;
            state.restore_history(_cx);
            assert_eq!(state.left().display(), "/left");
            assert_eq!(state.right().display(), "/right");
            assert!(state.nav_steps().is_empty());
            assert!(state.can_go_forward());

            // Stepping forward returns to the entered directory.
            state.history_pos += 1;
            state.restore_history(_cx);
            assert_eq!(state.left().display(), "/left/sub");
            assert_eq!(state.nav_steps().len(), 1);
        });
    }

    /// Navigating into a pair of links enters the directories the links
    /// finally point to; navigating up restores the session roots.
    #[gpui::test]
    fn navigate_into_link_pair_round_trips_through_final_targets(
        cx: &mut TestAppContext,
    ) {
        // Resolution and comparison run over the tokio bridge.
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        // The resolution completion wakes from a tokio worker thread,
        // so the test executor must be allowed to park and wait for it.
        cx.executor().allow_parking();

        // A real on-disk pair: both sides hold a link to a directory
        // with a side-specific target name, so the entered endpoints
        // are distinguishable from each other and from the link.
        let base = std::env::temp_dir().join("cocomo-state-nav-links");
        let _ = std::fs::remove_dir_all(&base);
        let left_root = base.join("left");
        let right_root = base.join("right");
        std::fs::create_dir_all(left_root.join("alpha/inner")).unwrap();
        std::fs::create_dir_all(right_root.join("beta/inner")).unwrap();
        std::os::unix::fs::symlink("alpha", left_root.join("link")).unwrap();
        std::os::unix::fs::symlink("beta", right_root.join("link")).unwrap();

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local(&left_root),
                Endpoint::local(&right_root),
                "nav-links".into(),
                cx,
            );
            // A scan with link resolution records the pair as symlinks
            // carrying their targets' directory metadata.
            state.set_comparison_for_test(comparison(vec![entry(
                "link",
                DirEntryStatus::Same,
                Some(link_dir_info("link")),
                Some(link_dir_info("link")),
            )]));
            state.select_row(0, cx);
            state
        });

        state.update(cx, |state, cx| state.navigate_into_subdir(cx));
        // The resolution completes on a tokio worker thread; drive both
        // executors until its result lands in the session.
        for _ in 0..500 {
            cx.run_until_parked();
            let entered = state.read_with(cx, |state, _cx| {
                state.left().path().ends_with("alpha")
                    && state.right().path().ends_with("beta")
            });
            if entered {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // The entered endpoints are the final targets, not the links.
        state.update(cx, |state, _cx| {
            assert!(
                state.left().path().ends_with("alpha"),
                "left entered {} instead of the target",
                state.left().display()
            );
            assert!(
                state.right().path().ends_with("beta"),
                "right entered {} instead of the target",
                state.right().display()
            );
            assert_eq!(state.nav_steps().len(), 1);
        });

        // Navigating up restores the session roots, so the round trip
        // leaves the session where it started.
        state.update(cx, |state, cx| state.navigate_up(cx));
        cx.run_until_parked();
        state.update(cx, |state, _cx| {
            assert_eq!(*state.left(), Endpoint::local(&left_root));
            assert_eq!(*state.right(), Endpoint::local(&right_root));
            assert!(state.nav_steps().is_empty());
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A failed ancestor scan surfaces as an error instead of leaving
    /// the merge column silently empty.
    #[gpui::test]
    fn merge_scan_failure_surfaces_error(cx: &mut TestAppContext) {
        // The merge scan runs over the tokio bridge.
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        // The scan's completion wakes from a tokio worker thread, so the
        // test executor must be allowed to park and wait for it.
        cx.executor().allow_parking();

        // A real on-disk pair so the main scan succeeds, while the
        // ancestor endpoint points at a directory that does not exist,
        // so the merge scan fails.
        let base = std::env::temp_dir().join("cocomo-state-merge-fail");
        let _ = std::fs::remove_dir_all(&base);
        let left_root = base.join("left");
        let right_root = base.join("right");
        std::fs::create_dir_all(&left_root).unwrap();
        std::fs::create_dir_all(&right_root).unwrap();
        let center_absent = base.join("center-absent");

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local(&left_root),
                Endpoint::local(&right_root),
                "merge-fail".into(),
                cx,
            );
            state.session_type = SessionType::DirMerge;
            state.center = Some(Endpoint::local(&center_absent));
            // Isolate the merge scan; the content pass is out of scope.
            state.settings.compare_files = false;
            state
        });

        state.update(cx, |state, cx| state.load_comparison(cx));
        // Drive both executors until the merge scan's failure lands.
        for _ in 0..500 {
            cx.run_until_parked();
            let errored = state.read_with(cx, |state, _cx| {
                state
                    .error()
                    .is_some_and(|e| e.contains("Merge scan failed"))
            });
            if errored {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        state.update(cx, |state, _cx| {
            let error = state
                .error()
                .expect("merge scan failure surfaces as an error");
            assert!(
                error.contains("Merge scan failed"),
                "unexpected error: {error}"
            );
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A failed content pass shows a "metadata only" notice instead of
    /// silently keeping the metadata-only comparison.
    #[gpui::test]
    fn content_pass_failure_shows_metadata_only_notice(
        cx: &mut TestAppContext,
    ) {
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        cx.executor().allow_parking();

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "content-fail".into(),
                cx,
            );
            // An eligible Equal file pair gives the content pass one
            // candidate, so its cancellation check runs.
            state.set_comparison_for_test(comparison(vec![entry(
                "file.txt",
                DirEntryStatus::Equal,
                Some(info("file.txt", 100, "2026-01-01T00:00:00+00:00")),
                Some(info("file.txt", 100, "2026-01-01T00:00:00+00:00")),
            )]));
            state
        });

        state.update(cx, |state, cx| {
            state.loading = true;
            // Pre-cancel the token so the pass aborts deterministically
            // in its Err arm with FsError::Cancelled, the only failure
            // mode compare_content_pair_node has.
            let token = CancellationToken::new();
            token.cancel();
            state.cancel_token = Some(token);
            // Keep load_revision unchanged so the pass reaches the Err
            // arm instead of the superseded-load early return.
            let revision = state.load_revision;
            state.start_content_pass(revision, cx);
        });

        for _ in 0..500 {
            cx.run_until_parked();
            let noticed = state.read_with(cx, |state, _cx| {
                state.notice().is_some_and(|n| n.contains("metadata only"))
            });
            if noticed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        state.update(cx, |state, _cx| {
            let notice = state
                .notice()
                .expect("content pass failure shows a metadata-only notice");
            assert!(
                notice.contains("metadata only"),
                "unexpected notice: {notice}"
            );
        });
    }

    #[gpui::test]
    fn set_base_folder_reroots_the_selected_sides(cx: &mut TestAppContext) {
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![
                entry(
                    "both",
                    DirEntryStatus::Same,
                    Some(dir_info("both")),
                    Some(dir_info("other/both")),
                ),
                entry(
                    "lonely",
                    DirEntryStatus::LeftOrphan,
                    Some(dir_info("lonely")),
                    None,
                ),
                entry(
                    "file.txt",
                    DirEntryStatus::Same,
                    Some(info("file.txt", 1, "")),
                    Some(info("file.txt", 1, "")),
                ),
            ]));
            state
        });

        state.update(cx, |state, _cx| {
            // Row 0 is the shared directory: all three re-roots apply.
            state.select_row(0, _cx);
            assert!(state.can_set_base_folder(BaseSide::Left));
            assert!(state.can_set_base_folder(BaseSide::Right));
            assert!(state.can_set_base_folder(BaseSide::Both));

            state.set_base_folder(BaseSide::Both, _cx);
            assert_eq!(state.root_left().display(), "/left/both");
            assert_eq!(state.root_right().display(), "/right/other/both");
            assert!(state.nav_steps().is_empty());
            // The re-root is recorded, so back can undo it.
            assert!(state.can_go_back());
        });

        state.update(cx, |state, _cx| {
            // Dirs-first name order: row 1 is the left-only directory
            // `lonely`, so only the left re-root applies; row 2 is a
            // file, where none apply.
            state.go_back(_cx);
            state.select_row(1, _cx);
            assert!(state.can_set_base_folder(BaseSide::Left));
            assert!(!state.can_set_base_folder(BaseSide::Right));
            assert!(!state.can_set_base_folder(BaseSide::Both));
            state.select_row(2, _cx);
            assert!(!state.can_set_base_folder(BaseSide::Left));
        });
    }

    #[gpui::test]
    fn visible_summary_counts_only_visible_entries(cx: &mut TestAppContext) {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            let summary = state.visible_summary();
            assert_eq!(
                (
                    summary.total,
                    summary.same,
                    summary.different,
                    summary.orphans
                ),
                (4, 1, 1, 2)
            );

            state.toggle_status_filter(StatusFilter::Equal, cx);

            let summary = state.visible_summary();
            assert_eq!(
                (
                    summary.total,
                    summary.same,
                    summary.different,
                    summary.orphans
                ),
                (3, 0, 1, 2)
            );
        });
    }

    /// A directory entry carrying a prebuilt subtree, for tree tests.
    fn dir_with_sub(
        name: &str,
        status: DirEntryStatus,
        sub: DirComparison,
    ) -> DirEntry {
        DirEntry {
            sub_entries: Some(Arc::new(sub)),
            ..entry(name, status, Some(dir_info(name)), Some(dir_info(name)))
        }
    }

    #[gpui::test]
    fn tree_rows_expand_and_collapse_a_directory_in_place(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![
                dir_with_sub(
                    "sub",
                    DirEntryStatus::Same,
                    comparison(vec![entry(
                        "inner.txt",
                        DirEntryStatus::Same,
                        Some(info("sub/inner.txt", 1, "")),
                        Some(info("sub/inner.txt", 1, "")),
                    )]),
                ),
                entry(
                    "top.txt",
                    DirEntryStatus::Same,
                    Some(info("top.txt", 1, "")),
                    Some(info("top.txt", 1, "")),
                ),
            ]));
            state
        });

        // Collapsed: only the two root rows are visible.
        cx.update(|cx| {
            let state = state.read(cx);
            assert_eq!(state.entry_count(), 2);
            assert!(!state.is_expanded("sub"));
        });

        // Expanding `sub` inserts its child right below it, at depth 1.
        cx.update(|cx| {
            state.update(cx, |state, cx| state.toggle_expanded("sub", cx));
            let state = state.read(cx);
            assert_eq!(state.entry_count(), 3);
            assert!(state.is_expanded("sub"));
            assert_eq!(state.entry_at(1).unwrap().name, "inner.txt");
            assert_eq!(state.row_at(1).unwrap().depth(), 1);
            assert_eq!(state.row_at(1).unwrap().path(), "sub/inner.txt");
        });

        // Collapsing restores the two-row view.
        cx.update(|cx| {
            state.update(cx, |state, cx| state.toggle_expanded("sub", cx));
            assert_eq!(state.read(cx).entry_count(), 2);
        });
    }

    /// The View menu's separate Expand/Collapse directory items must
    /// never toggle each other: setting the current state again is a
    /// no-op.
    #[gpui::test]
    fn set_dir_expanded_sets_without_toggling(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![
                dir_with_sub(
                    "sub",
                    DirEntryStatus::DIFFERENT,
                    comparison(vec![entry(
                        "inner.txt",
                        DirEntryStatus::DIFFERENT,
                        Some(info("sub/inner.txt", 1, "")),
                        Some(info("sub/inner.txt", 2, "")),
                    )]),
                ),
                entry(
                    "top.txt",
                    DirEntryStatus::Same,
                    Some(info("top.txt", 1, "")),
                    Some(info("top.txt", 1, "")),
                ),
            ]));
            state
        });

        // Expanding twice stays expanded.
        cx.update(|cx| {
            state.update(cx, |state, cx| {
                state.set_dir_expanded("sub", true, cx);
            });
            state.update(cx, |state, cx| {
                state.set_dir_expanded("sub", true, cx);
            });
            assert!(state.read(cx).is_expanded("sub"));
            assert_eq!(state.read(cx).entry_count(), 3);
        });

        // Collapsing twice stays collapsed.
        cx.update(|cx| {
            state.update(cx, |state, cx| {
                state.set_dir_expanded("sub", false, cx);
            });
            state.update(cx, |state, cx| {
                state.set_dir_expanded("sub", false, cx);
            });
            assert!(!state.read(cx).is_expanded("sub"));
            assert_eq!(state.read(cx).entry_count(), 2);
        });
    }

    /// The hidden-items filter removes dot-prefixed rows from every
    /// level, and Show all brings them back.
    #[gpui::test]
    fn hidden_toggle_hides_dot_prefixed_rows(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![
                entry(
                    ".dotfile",
                    DirEntryStatus::DIFFERENT,
                    Some(info(".dotfile", 1, "")),
                    Some(info(".dotfile", 2, "")),
                ),
                entry(
                    "plain.txt",
                    DirEntryStatus::Same,
                    Some(info("plain.txt", 1, "")),
                    Some(info("plain.txt", 1, "")),
                ),
            ]));
            state
        });

        cx.update(|cx| {
            assert!(state.read(cx).show_hidden());
            assert_eq!(state.read(cx).entry_count(), 2);
            state.update(cx, |state, cx| state.toggle_show_hidden(cx));
            assert!(!state.read(cx).show_hidden());
            assert_eq!(state.read(cx).entry_count(), 1);

            state.update(cx, |state, cx| state.show_all_filters(cx));
            assert!(state.read(cx).show_hidden());
            assert_eq!(state.read(cx).entry_count(), 2);
        });
    }

    /// Show all resets the filter toggles as well, and the label
    /// readers track the toggles.
    #[gpui::test]
    fn show_all_resets_filter_toggles(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![entry(
                "same.txt",
                DirEntryStatus::Same,
                Some(info("same.txt", 1, "")),
                Some(info("same.txt", 1, "")),
            )]));
            state
        });

        cx.update(|cx| {
            assert!(
                StatusFilter::Equal
                    .is_shown(state.read(cx).filters().show_statuses)
            );
            state.update(cx, |state, cx| {
                state.toggle_status_filter(StatusFilter::Equal, cx);
            });
            assert!(
                !StatusFilter::Equal
                    .is_shown(state.read(cx).filters().show_statuses)
            );
            assert_eq!(state.read(cx).entry_count(), 0);

            state.update(cx, |state, cx| state.show_all_filters(cx));
            assert!(
                StatusFilter::Equal
                    .is_shown(state.read(cx).filters().show_statuses)
            );
            assert_eq!(state.read(cx).entry_count(), 1);
        });
    }

    /// Delete-both is offered exactly when both single-side deletes are:
    /// the entry exists on both sides.
    #[gpui::test]
    fn delete_both_items_require_the_entry_on_both_sides(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        fn differing(
            cx: &mut TestAppContext,
            entries: Vec<DirEntry>,
        ) -> gpui::Entity<AppState> {
            cx.new(|cx| {
                let mut state = AppState::new(
                    Endpoint::local("/left"),
                    Endpoint::local("/right"),
                    "test".into(),
                    cx,
                );
                state.set_comparison_for_test(comparison(entries));
                state
            })
        }

        let both = differing(
            cx,
            vec![entry(
                "pair.txt",
                DirEntryStatus::DIFFERENT,
                Some(info("pair.txt", 1, "")),
                Some(info("pair.txt", 2, "")),
            )],
        );
        both.update(cx, |state, _cx| {
            let items = state.delete_both_items().expect("both sides exist");
            assert_eq!(items.len(), 2);
            assert!(items.iter().all(|i| i.name == "pair.txt"));
        });

        // A left-only orphan has no right side to delete from.
        let orphan = differing(
            cx,
            vec![entry(
                "only-left.txt",
                DirEntryStatus::LeftOrphan,
                Some(info("only-left.txt", 1, "")),
                None,
            )],
        );
        orphan.update(cx, |state, _cx| {
            assert!(state.delete_both_items().is_none());
        });

        // Equal content is still deletable: deletes remove content, they
        // do not reconcile it.
        let equal = differing(
            cx,
            vec![entry(
                "equal.txt",
                DirEntryStatus::Same,
                Some(info("equal.txt", 1, "")),
                Some(info("equal.txt", 1, "")),
            )],
        );
        equal.update(cx, |state, _cx| {
            let items = state.delete_both_items().expect("both sides exist");
            assert_eq!(items.len(), 2);
        });

        // A shared root is one file, so delete-both submits a single
        // item: a second delete would fail on what the first removed.
        let shared = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/same"),
                Endpoint::local("/same"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![entry(
                "pair.txt",
                DirEntryStatus::DIFFERENT,
                Some(info("pair.txt", 1, "")),
                Some(info("pair.txt", 2, "")),
            )]));
            state
        });
        shared.update(cx, |state, _cx| {
            let items = state.delete_both_items().expect("both sides exist");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].action, TransferAction::DeleteLeft);
        });
    }

    /// A two-directory comparison: `quiet` holds only identical files,
    /// `loud` holds a difference.
    fn sparse_comparison() -> DirComparison {
        comparison(vec![
            dir_with_sub(
                "loud",
                DirEntryStatus::DIFFERENT,
                comparison(vec![entry(
                    "diff.txt",
                    DirEntryStatus::DIFFERENT,
                    Some(info("loud/diff.txt", 1, "")),
                    Some(info("loud/diff.txt", 2, "")),
                )]),
            ),
            dir_with_sub(
                "quiet",
                DirEntryStatus::Same,
                comparison(vec![entry(
                    "same.txt",
                    DirEntryStatus::Same,
                    Some(info("quiet/same.txt", 1, "")),
                    Some(info("quiet/same.txt", 1, "")),
                )]),
            ),
            entry(
                "top.txt",
                DirEntryStatus::Same,
                Some(info("top.txt", 1, "")),
                Some(info("top.txt", 1, "")),
            ),
        ])
    }

    /// A chain of nested directories `a/b/c` with a `leaf.txt` file at
    /// the bottom, for tree expansion tests.
    fn nested_dirs() -> DirComparison {
        let dir = |path: &str, sub: DirComparison| DirEntry {
            sub_entries: Some(Arc::new(sub)),
            ..entry(
                path.rsplit('/').next().unwrap_or(path),
                DirEntryStatus::Same,
                Some(dir_info(path)),
                Some(dir_info(path)),
            )
        };
        let leaf = entry(
            "leaf.txt",
            DirEntryStatus::Same,
            Some(info("a/b/c/leaf.txt", 1, "")),
            Some(info("a/b/c/leaf.txt", 1, "")),
        );
        comparison(vec![dir(
            "a",
            comparison(vec![dir(
                "a/b",
                comparison(vec![dir("a/b/c", comparison(vec![leaf]))]),
            )]),
        )])
    }

    #[gpui::test]
    fn expand_all_and_collapse_all_walk_the_loaded_tree(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(nested_dirs());
            state
        });

        // Expand all reveals the whole a/b/c/leaf.txt chain.
        state.update(cx, |state, cx| {
            state.expand_all(cx);
            assert_eq!(state.entry_count(), 4);
            assert!(state.is_expanded("a"));
            assert!(state.is_expanded("a/b"));
            assert!(state.is_expanded("a/b/c"));
        });

        // Collapse all returns to the single root row.
        state.update(cx, |state, cx| {
            state.collapse_all(cx);
            assert_eq!(state.entry_count(), 1);
            assert!(!state.is_expanded("a"));
        });
    }

    #[gpui::test]
    fn invert_selection_flips_the_visible_rows(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        // The cursor row counts as selected, so inverting selects the
        // other three rows.
        state.update(cx, |state, cx| {
            state.invert_selection(cx);
            assert!(state.is_row_selected(0));
            for row in 1..4 {
                assert!(state.is_row_selected(row), "row {row}");
            }
        });

        // Inverting again clears the multi-selection (the cursor row
        // stays highlighted through `selected_index`).
        state.update(cx, |state, cx| {
            state.invert_selection(cx);
            for row in 1..4 {
                assert!(!state.is_row_selected(row), "row {row}");
            }
        });
    }

    #[gpui::test]
    fn select_by_filter_selects_visible_files_only(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(sparse_comparison());
            state
        });

        // With no pattern, all visible files are selected; directories
        // stay out of the selection (the cursor moves to the file row
        // so the directory row's highlight reflects only the set).
        state.update(cx, |state, cx| {
            state.select_row(2, cx);
            state.select_by_filter(cx);
            assert!(state.is_row_selected(2)); // top.txt
            assert!(!state.is_row_selected(0)); // loud (directory)
            assert_eq!(state.visible_file_paths(), ["top.txt"]);
        });

        // Expanding the differing directory and filtering to `diff*`
        // narrows the selection to the surviving file row.
        state.update(cx, |state, cx| {
            state.toggle_expanded("loud", cx);
            state.push_filter_pattern("diff*", cx);
            state.select_row(1, cx);
            state.select_by_filter(cx);
            assert_eq!(state.visible_file_paths(), ["loud/diff.txt"]);
            let paths: Vec<&str> = (0..state.entry_count())
                .filter(|&i| state.is_row_selected(i))
                .map(|i| state.row_at(i).unwrap().path())
                .collect();
            assert_eq!(paths, ["loud/diff.txt"]);
        });
    }

    #[gpui::test]
    fn set_filter_rules_applies_and_persists(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            state.set_filter_rules(vec!["!delta*".to_string()], cx);
            let names: Vec<&str> = (0..state.entry_count())
                .map(|i| state.entry_at(i).unwrap().name.as_str())
                .collect();
            assert_eq!(names, ["Alpha.txt", "bravo.txt", "charlie.txt"]);
            assert_eq!(state.filter_rules(), ["!delta*"]);

            // The rules ride along into the persisted session settings.
            let config = state.to_config("test".into());
            assert_eq!(config.settings.filter_rules, ["!delta*"]);
        });
    }

    #[gpui::test]
    fn tree_expansion_survives_a_sort_and_keeps_selection(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![
                dir_with_sub(
                    "sub",
                    DirEntryStatus::Same,
                    comparison(vec![entry(
                        "inner.txt",
                        DirEntryStatus::Same,
                        Some(info("sub/inner.txt", 1, "")),
                        Some(info("sub/inner.txt", 1, "")),
                    )]),
                ),
                entry(
                    "aaa.txt",
                    DirEntryStatus::Same,
                    Some(info("aaa.txt", 1, "")),
                    Some(info("aaa.txt", 1, "")),
                ),
            ]));
            state
        });

        cx.update(|cx| {
            // Expand and select the child row (dirs-first name order:
            // sub, sub/inner.txt, aaa.txt).
            state.update(cx, |state, cx| {
                state.toggle_expanded("sub", cx);
                state.select_row(1, cx);
            });
            assert_eq!(
                state.read(cx).selected_entry().unwrap().name,
                "inner.txt"
            );
            assert_eq!(
                state.read(cx).selected_entry().unwrap().name,
                "inner.txt"
            );

            // Re-sorting recomputes the tree; the selection follows the
            // child by name and the expansion stays open.
            state.update(cx, |state, cx| state.set_sort(SortKey::Name, cx));
            let state_r = state.read(cx);
            assert!(state_r.is_expanded("sub"));
            assert_eq!(state_r.selected_entry().unwrap().name, "inner.txt");
        });
    }

    #[gpui::test]
    fn size_sort_keeps_an_expanded_subtree_under_its_directory(
        cx: &mut TestAppContext,
    ) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![
                dir_with_sub(
                    "sub",
                    DirEntryStatus::Same,
                    comparison(vec![entry(
                        "big.txt",
                        DirEntryStatus::Same,
                        Some(info("sub/big.txt", 900, "")),
                        Some(info("sub/big.txt", 900, "")),
                    )]),
                ),
                entry(
                    "aaa.txt",
                    DirEntryStatus::Same,
                    Some(info("aaa.txt", 1, "")),
                    Some(info("aaa.txt", 1, "")),
                ),
                entry(
                    "zzz.txt",
                    DirEntryStatus::Same,
                    Some(info("zzz.txt", 500, "")),
                    Some(info("zzz.txt", 500, "")),
                ),
            ]));
            state
        });

        cx.update(|cx| {
            state.update(cx, |state, cx| {
                state.toggle_expanded("sub", cx);
                // First click activates `SizeLeft` ascending, the second
                // reverses it.
                state.set_sort(SortKey::SizeLeft, cx);
                state.set_sort(SortKey::SizeLeft, cx);
            });
            let state = state.read(cx);
            // Descending size would float `zzz.txt` above the (size-0)
            // directory; the dirs-first grouping keeps the subtree
            // directly below its parent, with the files ordered below.
            let rows: Vec<(&str, usize)> = (0..state.entry_count())
                .map(|i| {
                    (
                        state.entry_at(i).unwrap().name.as_str(),
                        state.row_at(i).unwrap().depth(),
                    )
                })
                .collect();
            assert_eq!(
                rows,
                [("sub", 0), ("big.txt", 1), ("zzz.txt", 0), ("aaa.txt", 0),]
            );
        });
    }

    #[test]
    fn sync_plan_collects_items_over_the_whole_tree() {
        let sub = comparison(vec![entry(
            "sub/new.txt",
            DirEntryStatus::RightOrphan,
            None,
            Some(info("sub/new.txt", 1, "")),
        )]);
        let root = comparison(vec![
            entry(
                "only-left.txt",
                DirEntryStatus::LeftOrphan,
                Some(info("only-left.txt", 1, "")),
                None,
            ),
            entry(
                "only-right.txt",
                DirEntryStatus::RightOrphan,
                None,
                Some(info("only-right.txt", 1, "")),
            ),
            DirEntry {
                sub_entries: Some(Arc::new(sub)),
                ..entry(
                    "sub",
                    DirEntryStatus::Same,
                    Some(dir_info("sub")),
                    Some(dir_info("sub")),
                )
            },
        ]);

        let mut items = Vec::new();
        collect_sync_items(&root, SyncKind::UpdateRight, &mut items, &mut 0);
        // Update right copies the left orphan toward the right; the right
        // orphans are not touched by an update-right run.
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, TransferAction::CopyRight);
        assert_eq!(items[0].rel_path, "only-left.txt");

        let mut items = Vec::new();
        collect_sync_items(&root, SyncKind::UpdateBoth, &mut items, &mut 0);
        // Update both also copies the right orphans (including the nested
        // one) toward the left.
        assert_eq!(items.len(), 3);

        let mut items = Vec::new();
        collect_sync_items(&root, SyncKind::MirrorRight, &mut items, &mut 0);
        // Mirror right additionally deletes the right orphans.
        let deletes = items
            .iter()
            .filter(|i| i.action == TransferAction::DeleteRight)
            .count();
        assert_eq!(deletes, 2);
    }

    #[test]
    fn sync_plan_skips_entries_newer_on_the_target() {
        let root = comparison(vec![
            entry(
                "right-newer.txt",
                DirEntryStatus::RightNewer,
                Some(info("right-newer.txt", 1, "2026-01-01T10:00:00+00:00")),
                Some(info("right-newer.txt", 2, "2026-01-02T10:00:00+00:00")),
            ),
            entry(
                "left-newer.txt",
                DirEntryStatus::LeftNewer,
                Some(info("left-newer.txt", 3, "2026-01-03T10:00:00+00:00")),
                Some(info("left-newer.txt", 4, "2026-01-01T10:00:00+00:00")),
            ),
        ]);

        // Update right copies the left-newer pair and skips the pair
        // whose right (target) side alone is newer, counting the skip.
        let mut items = Vec::new();
        let mut skipped = 0usize;
        collect_sync_items(
            &root,
            SyncKind::UpdateRight,
            &mut items,
            &mut skipped,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, TransferAction::CopyRight);
        assert_eq!(items[0].rel_path, "left-newer.txt");
        assert_eq!(skipped, 1);

        // Update left applies the same rule in its own direction.
        let mut items = Vec::new();
        let mut skipped = 0usize;
        collect_sync_items(
            &root,
            SyncKind::UpdateLeft,
            &mut items,
            &mut skipped,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, TransferAction::CopyLeft);
        assert_eq!(items[0].rel_path, "right-newer.txt");
        assert_eq!(skipped, 1);

        // Update both propagates each pair toward its older side; no
        // entry is skipped.
        let mut items = Vec::new();
        let mut skipped = 0usize;
        collect_sync_items(
            &root,
            SyncKind::UpdateBoth,
            &mut items,
            &mut skipped,
        );
        assert_eq!(items.len(), 2);
        assert_eq!(skipped, 0);

        // Mirrors stay exempt: they overwrite the newer target file and
        // report no skips.
        let mut items = Vec::new();
        let mut skipped = 0usize;
        collect_sync_items(
            &root,
            SyncKind::MirrorRight,
            &mut items,
            &mut skipped,
        );
        assert!(items.iter().any(|i| i.rel_path == "right-newer.txt"
            && i.action == TransferAction::CopyRight));
        assert_eq!(skipped, 0);
    }

    #[gpui::test]
    fn visible_summary_counts_dirs_and_files(cx: &mut TestAppContext) {
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(vec![
                entry(
                    "a.txt",
                    DirEntryStatus::Same,
                    Some(info("a.txt", 1, "")),
                    Some(info("a.txt", 1, "")),
                ),
                entry(
                    "b.txt",
                    DirEntryStatus::DIFFERENT,
                    Some(info("b.txt", 1, "")),
                    Some(info("b.txt", 2, "")),
                ),
                entry(
                    "c.txt",
                    DirEntryStatus::LeftOrphan,
                    Some(info("c.txt", 1, "")),
                    None,
                ),
                entry(
                    "sub",
                    DirEntryStatus::Same,
                    Some(dir_info("sub")),
                    Some(dir_info("sub")),
                ),
            ]));
            state
        });

        cx.update(|cx| {
            let summary = state.read(cx).visible_summary();
            assert_eq!(summary.dirs, 1);
            assert_eq!(summary.files, 3);
            assert_eq!(summary.same, 2);
            assert_eq!(summary.different, 1);
            assert_eq!(summary.orphans, 1);
        });
    }
}
