// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! View-only state and helpers for folder comparisons.

use std::{cmp::Ordering, collections::HashSet, sync::Arc};

use cocomo_lib::{
    DirComparison, DirEntry, DirEntryStatus,
    filter::{FilterSet, compile_name_filters},
};
use gpui::App;

use crate::log::{self, LogLevel};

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
    #[cfg_attr(not(test), expect(dead_code, reason = "used by sorting tests"))]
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
pub(super) fn compute_display_order(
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
pub(super) fn entry_is_dir(entry: &DirEntry) -> bool {
    entry.left.as_ref().is_some_and(|l| l.is_dir)
        || entry.right.as_ref().is_some_and(|r| r.is_dir)
}

/// The expansion key of an entry: its side path relative to the
/// comparison root, preferring the left side.
pub(super) fn entry_tree_path(entry: &DirEntry) -> String {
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

/// View-only state of a folder comparison: sorting, filtering, tree
/// expansion, selection, and the compiled name filter.
pub(crate) struct ViewState {
    /// Active column sort key.
    pub(super) sort_key: SortKey,
    /// Whether the active sort is descending.
    pub(super) sort_descending: bool,
    /// Visible tree rows (root entries plus the expanded subtrees).
    ///
    /// All row access and selection goes through this list so sorting,
    /// filtering, and expansion never reorder the underlying comparison
    /// data.
    pub(super) tree_rows: Vec<TreeRow>,
    /// Root-relative paths of the directories expanded in place.
    pub(super) expanded: HashSet<String>,
    /// Which entry categories the table displays.
    pub(super) filters: DisplayFilters,
    /// Selected row index in display order (the cursor).
    pub(super) selected_index: usize,
    /// Paths of additionally selected rows (multi-select, e.g. Select
    /// all entries). The cursor row is highlighted through
    /// `selected_index`, not this set.
    pub(super) selected_paths: HashSet<String>,
    /// Current name-filter pattern shown in the toolbar's Filters combo.
    ///
    /// Kept apart from the settings history so an empty (cleared) filter
    /// does not pollute the history list.
    pub(super) filter_current: Option<String>,
    /// Compiled form of `filter_current`, applied to file rows during
    /// display-order computation.
    pub(super) name_filter: Option<FilterSet>,
}

impl ViewState {
    /// Create a view state with the given initial filters and name filter.
    pub(super) fn new(
        filters: DisplayFilters,
        filter_current: Option<String>,
        name_filter: Option<FilterSet>,
    ) -> Self {
        Self {
            sort_key: SortKey::Name,
            sort_descending: false,
            tree_rows: Vec::new(),
            expanded: HashSet::new(),
            filters,
            selected_index: 0,
            selected_paths: HashSet::new(),
            filter_current,
            name_filter,
        }
    }

    /// Return the selected row index in display order.
    pub(super) fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Return the active column sort key.
    pub(super) fn sort_key(&self) -> SortKey {
        self.sort_key
    }

    /// Whether the active sort is descending.
    pub(super) fn is_sort_descending(&self) -> bool {
        self.sort_descending
    }

    /// Return the active display filters.
    pub(super) fn filters(&self) -> DisplayFilters {
        self.filters
    }

    /// Whether dot-prefixed entries appear in the table.
    pub(super) fn show_hidden(&self) -> bool {
        self.filters.show_hidden
    }

    /// Return the entry at a display-order position, if any.
    pub(super) fn entry_at<'a>(
        &'a self,
        comparison: Option<&'a DirComparison>,
        display_index: usize,
    ) -> Option<&'a DirEntry> {
        let row = self.tree_rows.get(display_index)?;
        let entries = match &row.parent {
            Some(sub) => &sub.entries,
            None => &comparison?.entries,
        };
        entries.get(row.entry_index)
    }

    /// Return the tree row at a display-order position, if any.
    pub(super) fn row_at(&self, display_index: usize) -> Option<&TreeRow> {
        self.tree_rows.get(display_index)
    }

    /// Whether the directory with this root-relative path is expanded.
    pub(super) fn is_expanded(&self, path: &str) -> bool {
        self.expanded.contains(path)
    }

    /// Return the currently selected entry, if any.
    pub(super) fn selected_entry<'a>(
        &'a self,
        comparison: Option<&'a DirComparison>,
    ) -> Option<&'a DirEntry> {
        self.entry_at(comparison, self.selected_index)
    }

    /// Return the number of visible tree rows.
    pub(super) fn entry_count(&self) -> usize {
        self.tree_rows.len()
    }

    /// Whether the row is the cursor row or part of the multi-selection.
    pub(super) fn is_row_selected(&self, row_ix: usize) -> bool {
        if self.selected_index == row_ix {
            return true;
        }
        self.tree_rows
            .get(row_ix)
            .is_some_and(|row| self.selected_paths.contains(row.path()))
    }

    /// The preset the toolbar's picker shows for the current filters, or
    /// `None` when the combination is custom.
    pub(super) fn filter_preset(&self) -> Option<FilterPreset> {
        FilterPreset::matching(&self.filters)
    }

    /// The current name-filter pattern shown in the Filters combo.
    pub(super) fn filter_pattern(&self) -> Option<&str> {
        self.filter_current.as_deref()
    }

    /// Root-relative paths of every visible file row, in display order.
    pub(super) fn visible_file_paths(
        &self,
        comparison: Option<&DirComparison>,
    ) -> Vec<String> {
        (0..self.tree_rows.len())
            .filter_map(|i| self.entry_at(comparison, i))
            .filter(|e| !entry_is_dir(e))
            .map(entry_tree_path)
            .collect()
    }

    /// Recompute the visible tree rows from the comparison, sort,
    /// filters, and expansion set. The multi-selection is dropped because
    /// the visible row set changed.
    pub(super) fn recompute_display_order(
        &mut self,
        comparison: Option<&DirComparison>,
    ) {
        self.selected_paths.clear();
        self.tree_rows = comparison.map_or_else(Vec::new, |c| {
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

    /// Recompute the display order while keeping the selection on the
    /// same entry by name when it stays visible.
    pub(super) fn recompute_keeping_selection(
        &mut self,
        comparison: Option<&DirComparison>,
    ) {
        let selected_name =
            self.selected_entry(comparison).map(|e| e.name.clone());
        self.recompute_display_order(comparison);
        self.select_name(comparison, selected_name.as_deref());
    }

    /// Set the cursor to the display position of `name`, or row zero when
    /// the entry is not visible.
    pub(super) fn select_name(
        &mut self,
        comparison: Option<&DirComparison>,
        name: Option<&str>,
    ) {
        self.selected_index = name
            .and_then(|name| self.display_index_of_name(comparison, name))
            .unwrap_or(0);
    }

    /// Recompile the name filter from the current quick pattern and the
    /// given filter rules, logging any glob compilation issues.
    pub(super) fn recompile_name_filter(
        &mut self,
        filter_rules: &[String],
        cx: &mut App,
    ) {
        let pattern = self.filter_current.clone().unwrap_or_default();
        self.name_filter = compile_name_filters(&pattern, filter_rules);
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

    /// Recompile the name filter and recompute the display order, keeping
    /// the selection on the same entry by name when it survives.
    pub(super) fn reapply_filter(
        &mut self,
        comparison: Option<&DirComparison>,
        filter_rules: &[String],
        cx: &mut App,
    ) {
        self.recompile_name_filter(filter_rules, cx);
        self.recompute_keeping_selection(comparison);
    }

    /// Record `pattern` as the current filter, recompile it against the
    /// rules, and apply it to the visible rows.
    pub(super) fn set_filter_pattern(
        &mut self,
        comparison: Option<&DirComparison>,
        pattern: Option<String>,
        filter_rules: &[String],
        cx: &mut App,
    ) {
        self.filter_current = pattern;
        self.reapply_filter(comparison, filter_rules, cx);
    }

    /// Display-order position of the entry with the given name.
    fn display_index_of_name(
        &self,
        comparison: Option<&DirComparison>,
        name: &str,
    ) -> Option<usize> {
        self.tree_rows
            .iter()
            .position(|row| self.entry_name_at_row(comparison, row) == name)
    }

    /// Name of the entry a tree row points at.
    fn entry_name_at_row<'a>(
        &'a self,
        comparison: Option<&'a DirComparison>,
        row: &'a TreeRow,
    ) -> &'a str {
        let entries = match &row.parent {
            Some(sub) => &sub.entries,
            None => {
                return comparison
                    .and_then(|c| c.entries.get(row.entry_index))
                    .map_or("", |e| e.name.as_str());
            }
        };
        entries.get(row.entry_index).map_or("", |e| e.name.as_str())
    }

    /// Sort the entry table by `key`, toggling the direction when it is
    /// already the active key.
    pub(super) fn set_sort(
        &mut self,
        comparison: Option<&DirComparison>,
        key: SortKey,
    ) {
        if self.sort_key == key {
            self.sort_descending = !self.sort_descending;
        } else {
            self.sort_key = key;
            self.sort_descending = false;
        }
        self.recompute_keeping_selection(comparison);
    }

    /// Toggle the visibility of a status group.
    pub(super) fn toggle_status_filter(
        &mut self,
        comparison: Option<&DirComparison>,
        filter: StatusFilter,
    ) {
        self.filters.show_statuses = filter.toggle(self.filters.show_statuses);
        self.recompute_keeping_selection(comparison);
    }

    /// Apply a display-filter preset, preserving the hidden-display
    /// dimension. Returns whether the filters changed.
    pub(super) fn set_filter_preset(
        &mut self,
        comparison: Option<&DirComparison>,
        preset: FilterPreset,
    ) -> bool {
        // Presets select a status group only; hidden display is a
        // separate dimension the user set independently.
        let mut filters = preset.filters();
        filters.show_hidden = self.filters.show_hidden;
        if filters == self.filters {
            return false;
        }
        self.filters = filters;
        self.recompute_keeping_selection(comparison);
        true
    }

    /// Toggle the display of hidden (dot-prefixed) entries.
    pub(super) fn toggle_show_hidden(
        &mut self,
        comparison: Option<&DirComparison>,
    ) {
        self.filters.show_hidden = !self.filters.show_hidden;
        self.recompute_keeping_selection(comparison);
    }

    /// Reset every display filter: all status bits and hidden entries.
    /// Returns whether the filters changed.
    pub(super) fn show_all_filters(
        &mut self,
        comparison: Option<&DirComparison>,
    ) -> bool {
        if self.filters == DisplayFilters::default() {
            return false;
        }
        self.filters = DisplayFilters::default();
        self.recompute_keeping_selection(comparison);
        true
    }

    /// Select a row by display-order index, dropping any multi-selection.
    pub(super) fn select_row(&mut self, index: usize) -> bool {
        if index < self.tree_rows.len() {
            self.move_cursor(index);
            true
        } else {
            false
        }
    }

    /// Move the cursor to `index`, clearing the multi-selection set so
    /// the single-row selection model stays coherent.
    fn move_cursor(&mut self, index: usize) {
        self.selected_index = index;
        self.selected_paths.clear();
    }

    /// Select every visible entry. The cursor stays put; the other
    /// visible rows join the highlight set until the next cursor move or
    /// recompute.
    pub(super) fn select_all_entries(&mut self) {
        self.selected_paths = self
            .tree_rows
            .iter()
            .map(|row| row.path().to_string())
            .collect();
    }

    /// Navigate down by one row. Returns whether the cursor moved.
    pub(super) fn select_next(&mut self) -> bool {
        if self.selected_index + 1 < self.tree_rows.len() {
            let index = self.selected_index + 1;
            self.move_cursor(index);
            true
        } else {
            false
        }
    }

    /// Navigate up by one row. Returns whether the cursor moved.
    pub(super) fn select_previous(&mut self) -> bool {
        if self.selected_index > 0 {
            let index = self.selected_index - 1;
            self.move_cursor(index);
            true
        } else {
            false
        }
    }

    /// Move the selection `direction` rows to the next non-`Same` entry,
    /// wrapping around the visible list.
    pub(super) fn select_difference(
        &mut self,
        comparison: Option<&DirComparison>,
        direction: isize,
    ) -> bool {
        let len = self.tree_rows.len() as isize;
        if len == 0 {
            return false;
        }
        let start = self.selected_index as isize;
        // A full turn covers every visible row, including wrapping back
        // to the start; landing on the current row is a deliberate no-op.
        for offset in 1..=len {
            let index = (start + direction * offset).rem_euclid(len) as usize;
            let Some(status) =
                self.entry_at(comparison, index).map(|e| e.status)
            else {
                continue;
            };
            if status_category(&status) != StatusCategory::Same {
                if index != self.selected_index {
                    self.move_cursor(index);
                    return true;
                }
                return false;
            }
        }
        false
    }

    /// Expand or collapse the directory with the given root-relative
    /// path, keeping the selection on the same entry by name.
    pub(super) fn toggle_expanded(
        &mut self,
        comparison: Option<&DirComparison>,
        path: &str,
    ) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_string());
        }
        self.recompute_keeping_selection(comparison);
    }

    /// Set the expansion state of the directory at `path`. A no-op when
    /// the directory already has that state. Returns whether it changed.
    pub(super) fn set_dir_expanded(
        &mut self,
        comparison: Option<&DirComparison>,
        path: &str,
        expanded: bool,
    ) -> bool {
        let changed = if expanded {
            self.expanded.insert(path.to_string())
        } else {
            self.expanded.remove(path)
        };
        if !changed {
            return false;
        }
        self.recompute_keeping_selection(comparison);
        true
    }

    /// Expand every directory in the loaded tree.
    pub(super) fn expand_all(&mut self, comparison: Option<&DirComparison>) {
        self.apply_expansion(comparison, usize::MAX);
    }

    /// Collapse every expanded directory.
    pub(super) fn collapse_all(&mut self, comparison: Option<&DirComparison>) {
        self.apply_expansion(comparison, 0);
    }

    /// Rebuild the expansion set to the directories within `depth`
    /// levels (`0` collapses everything, `usize::MAX` expands
    /// everything), keeping the selection on the same entry by name.
    pub(super) fn apply_expansion(
        &mut self,
        comparison: Option<&DirComparison>,
        depth: usize,
    ) {
        self.expanded.clear();
        if depth > 0
            && let Some(comparison) = comparison
        {
            collect_dir_paths(comparison, depth, &mut self.expanded);
        }
        self.recompute_keeping_selection(comparison);
    }

    /// Invert the multi-selection over the visible rows: selected rows
    /// become unselected and vice versa. The cursor row counts as
    /// selected.
    pub(super) fn invert_selection(&mut self) {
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
    }

    /// Select every visible file row.
    pub(super) fn select_by_filter(
        &mut self,
        comparison: Option<&DirComparison>,
    ) {
        self.selected_paths =
            self.visible_file_paths(comparison).into_iter().collect();
    }
}
