// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Core application state: constructors, getters, config, and view
//! orchestration.

use cocomo_lib::{
    CopyOptions, DirComparison, DirEntry, DirEntryStatus, Endpoint,
    SessionConfig, SessionSettings, SessionType, filter::compile_name_filters,
};
use gpui::{App, Context, FocusHandle, SharedString};

use super::{
    DisplayFilters, FilterPreset, NavStep, SortKey, StatusCategory,
    StatusFilter,
    load::LoadState,
    nav::NavHistory,
    session::{FolderSession, MergeRowStatus, entry_endpoints},
    status_category,
    view::{TreeRow, ViewState, entry_is_dir},
};
use crate::log::{self, LogLevel};

/// Application state that holds the comparison results.
pub struct AppState {
    /// Focus handle for keyboard navigation.
    pub(super) focus_handle: FocusHandle,
    /// Window title.
    #[expect(dead_code, reason = "part of the AppState title API")]
    pub(super) title: SharedString,
    /// Session endpoints, comparison result, settings, and merge status.
    pub(super) session: FolderSession,
    /// View-only state: sorting, filtering, expansion, and selection.
    pub(super) view: ViewState,
    /// Load status, notices, errors, and cancellation.
    pub(super) load: LoadState,
    /// Navigation roots, entered steps, and back/forward history.
    pub(super) nav: NavHistory,
}

impl AppState {
    /// Create a new application state for the given endpoints.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by state tests"))]
    pub fn new(
        left: Endpoint,
        right: Endpoint,
        title: SharedString,
        cx: &mut Context<Self>,
    ) -> Self {
        let nav = NavHistory::new(left.clone(), right.clone());
        let session = FolderSession::new(
            left,
            right,
            None,
            SessionSettings::default(),
            SessionType::DirCompare,
        );
        let view = ViewState::new(DisplayFilters::default(), None, None);
        let load = LoadState::new();
        Self {
            focus_handle: cx.focus_handle(),
            title,
            session,
            view,
            load,
            nav,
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
        let nav = NavHistory::new(left.clone(), right.clone());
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
        let session = FolderSession::new(
            left,
            right,
            center,
            config.settings.clone(),
            config.session_type,
        );
        let view = ViewState::new(filters, filter_current, name_filter);
        let load = LoadState::new();
        Self {
            focus_handle: cx.focus_handle(),
            title,
            session,
            view,
            load,
            nav,
        }
    }

    // Public accessors
    // -----------------------------------------------------------------------

    /// Return the focus handle for keyboard navigation.
    pub fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// Return the window title.
    #[expect(dead_code, reason = "part of the AppState title API")]
    pub fn title(&self) -> &SharedString {
        &self.title
    }

    /// Return the left-side endpoint.
    pub fn left(&self) -> &Endpoint {
        self.session.left()
    }

    /// Return the right-side endpoint.
    pub fn right(&self) -> &Endpoint {
        self.session.right()
    }

    /// Return the comparison result, if loaded.
    pub fn comparison(&self) -> Option<&DirComparison> {
        self.session.comparison()
    }

    /// Return the selected row index in display order.
    pub fn selected_index(&self) -> usize {
        self.view.selected_index()
    }

    /// Return the active column sort key.
    pub fn sort_key(&self) -> SortKey {
        self.view.sort_key()
    }

    /// Whether the active sort is descending.
    pub fn is_sort_descending(&self) -> bool {
        self.view.is_sort_descending()
    }

    /// Return the active display filters.
    pub fn filters(&self) -> DisplayFilters {
        self.view.filters()
    }

    /// Whether dot-prefixed entries appear in the table.
    pub fn show_hidden(&self) -> bool {
        self.view.show_hidden()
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
    #[cfg_attr(not(test), expect(dead_code, reason = "used by state tests"))]
    pub fn nav_steps(&self) -> &[NavStep] {
        self.nav.nav_steps()
    }

    /// Return the left session root (the breadcrumb's first crumb).
    #[cfg_attr(not(test), expect(dead_code, reason = "used by state tests"))]
    pub fn root_left(&self) -> &Endpoint {
        self.nav.root_left()
    }

    /// Return the right session root.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by state tests"))]
    pub fn root_right(&self) -> &Endpoint {
        self.nav.root_right()
    }

    /// Return the label for the in-flight operation, if any.
    pub fn busy_label(&self) -> Option<&str> {
        self.load.busy_label()
    }

    /// Return the outcome of the last completed transfer, if any.
    pub fn notice(&self) -> Option<&str> {
        self.load.notice()
    }

    /// Whether a comparison is currently in progress.
    pub fn is_loading(&self) -> bool {
        self.load.is_loading()
    }

    /// Return the error message, if any.
    pub fn error(&self) -> Option<&str> {
        self.load.error()
    }

    /// Return the entry at a display-order position, if any.
    pub fn entry_at(&self, display_index: usize) -> Option<&DirEntry> {
        self.view
            .entry_at(self.session.comparison.as_ref(), display_index)
    }

    /// Return the tree row at a display-order position, if any.
    pub(crate) fn row_at(&self, display_index: usize) -> Option<&TreeRow> {
        self.view.row_at(display_index)
    }

    /// Whether the directory with this root-relative path is expanded.
    pub fn is_expanded(&self, path: &str) -> bool {
        self.view.is_expanded(path)
    }

    /// Return the currently selected entry, if any.
    pub fn selected_entry(&self) -> Option<&DirEntry> {
        self.view.selected_entry(self.session.comparison.as_ref())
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
        let (left, _) =
            entry_endpoints(entry, &self.session.left, &self.session.right);
        Some(left.display())
    }

    /// Display path of the selected entry's right side, for the clipboard.
    /// `None` when the entry is an orphan missing on the right.
    pub fn selected_right_path(&self) -> Option<String> {
        if !self.can_copy_path_right() {
            return None;
        }
        let entry = self.selected_entry()?;
        let (_, right) =
            entry_endpoints(entry, &self.session.left, &self.session.right);
        Some(right.display())
    }

    /// Return the number of visible tree rows.
    pub fn entry_count(&self) -> usize {
        self.view.entry_count()
    }

    /// Summary counts over the visible (filtered) rows, so the status
    /// bar describes what the panes actually show.
    pub fn visible_summary(&self) -> super::StatusSummary {
        super::StatusSummary::from_entries(
            (0..self.view.tree_rows.len()).filter_map(|i| self.entry_at(i)),
        )
    }

    /// Return the session type.
    #[expect(dead_code, reason = "part of the AppState session API")]
    pub fn session_type(&self) -> SessionType {
        self.session.session_type()
    }

    /// The ancestor endpoint of a folder merge session, if any.
    #[expect(dead_code, reason = "part of the AppState merge API")]
    pub fn center(&self) -> Option<&Endpoint> {
        self.session.center()
    }

    /// Whether this session is a folder sync: only actionable rows are
    /// shown and the same-content filter stays off.
    pub fn is_sync_mode(&self) -> bool {
        self.session.is_sync_mode()
    }

    /// Whether this session is a three-folder merge.
    pub fn is_merge_mode(&self) -> bool {
        self.session.is_merge_mode()
    }

    /// The merge status of the tree row at `path`, once the ancestor
    /// scans have completed. `None` outside merge mode or for paths the
    /// scans do not cover.
    pub fn merge_row_status(&self, path: &str) -> Option<MergeRowStatus> {
        self.session.merge_row_status(path)
    }

    /// Number of merge rows that both sides changed differently.
    pub fn merge_conflict_count(&self) -> usize {
        self.session.merge_conflict_count()
    }

    /// Return the session settings.
    pub fn settings(&self) -> &SessionSettings {
        self.session.settings()
    }

    /// The effective copy options for this session: the per-session
    /// overrides in the settings resolved against the global defaults in
    /// the shared `config.toml`.
    ///
    /// An unreadable config (first run, restrictive permissions) falls
    /// back to the built-in defaults rather than failing the transfer.
    pub(crate) fn resolved_copy_options(&self) -> CopyOptions {
        self.session.resolved_copy_options()
    }

    /// The effective "Follow links" comparison option for this
    /// session: the per-session override in the settings resolved
    /// against the global default in the shared `config.toml`.
    ///
    /// Like [`Self::resolved_copy_options`], an unreadable config falls
    /// back to the built-in default rather than failing the comparison.
    pub(crate) fn resolved_follow_links(&self) -> bool {
        self.session.resolved_follow_links()
    }

    /// Convert the current state to a serializable session config.
    pub fn to_config(&self, name: String) -> SessionConfig {
        self.session.to_config(name)
    }

    /// Whether a comparison result is currently displayed.
    pub fn has_comparison(&self) -> bool {
        self.session.has_comparison()
    }

    /// Human-readable metadata of the selected entry for the Attributes
    /// modal.
    pub fn selected_attributes(&self) -> Option<super::AttributesDetail> {
        let entry = self.selected_entry()?;
        let (left, right) =
            entry_endpoints(entry, &self.session.left, &self.session.right);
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
        Some(super::AttributesDetail {
            name: entry.name.clone(),
            status: format!("{:?}", entry.status),
            left: side(entry.left.as_ref(), &left),
            right: side(entry.right.as_ref(), &right),
        })
    }

    /// Replace the session's compare rules and re-run the comparison so
    /// the panes reflect them (session rules dialog).
    pub fn update_settings(
        &mut self,
        settings: SessionSettings,
        cx: &mut Context<Self>,
    ) {
        self.session.update_settings(settings);
        self.reload(cx);
    }

    /// The current session settings, for the rules dialog.
    #[expect(dead_code, reason = "part of the AppState settings API")]
    pub fn settings_mut(&mut self) -> &mut SessionSettings {
        self.session.settings_mut()
    }

    // Row commands (touch, rename, exchange, folders, sync)
    // -----------------------------------------------------------------------

    /// Absolute endpoints of the selected entry's two sides.
    pub fn selected_endpoints(&self) -> Option<(Endpoint, Endpoint)> {
        let entry = self.selected_entry()?;
        Some(entry_endpoints(
            entry,
            &self.session.left,
            &self.session.right,
        ))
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
        files_on_both_sides.then(|| {
            entry_endpoints(entry, &self.session.left, &self.session.right)
        })
    }

    /// Select a row by display-order index, dropping any multi-selection.
    pub fn select_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.view.select_row(index) {
            cx.notify();
        }
    }

    /// Whether the row is the cursor row or part of the multi-selection.
    pub fn is_row_selected(&self, row_ix: usize) -> bool {
        self.view.is_row_selected(row_ix)
    }

    /// Select every visible entry (the Edit ▸ Select all entries
    /// command). The cursor stays put; the other visible rows join the
    /// highlight set until the next cursor move or recompute.
    pub fn select_all_entries(&mut self, cx: &mut Context<Self>) {
        self.view.select_all_entries();
        cx.notify();
    }

    /// Navigate down by one row.
    pub fn select_next(&mut self, cx: &mut Context<Self>) {
        if self.view.select_next() {
            cx.notify();
        }
    }

    /// Navigate up by one row.
    pub fn select_previous(&mut self, cx: &mut Context<Self>) {
        if self.view.select_previous() {
            cx.notify();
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
        if self
            .view
            .select_difference(self.session.comparison.as_ref(), direction)
        {
            cx.notify();
        }
    }

    /// Sort the entry table by `key`, toggling the direction when it is
    /// already the active key.
    ///
    /// Selection follows the same entry across the reorder (domain identity,
    /// not row index), matching the data-table guidance to keep selection
    /// stable across reordering.
    pub fn set_sort(&mut self, key: SortKey, cx: &mut Context<Self>) {
        self.view.set_sort(self.session.comparison.as_ref(), key);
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
        if self.session.session_type == SessionType::DirSync
            && filter == StatusFilter::Equal
        {
            return;
        }
        self.view
            .toggle_status_filter(self.session.comparison.as_ref(), filter);
        cx.notify();
    }

    /// The preset the toolbar's picker shows for the current filters,
    /// or `None` when the combination is custom (reachable through the
    /// View menu's filter toggles).
    pub fn filter_preset(&self) -> Option<FilterPreset> {
        self.view.filter_preset()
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
        if self
            .view
            .set_filter_preset(self.session.comparison.as_ref(), preset)
        {
            cx.notify();
        }
    }

    /// Toggle the display of hidden (dot-prefixed) entries, keeping the
    /// selection on the same entry when it stays visible.
    pub fn toggle_show_hidden(&mut self, cx: &mut Context<Self>) {
        self.view
            .toggle_show_hidden(self.session.comparison.as_ref());
        cx.notify();
    }

    /// Reset every display filter: all status bits and hidden entries.
    pub fn show_all_filters(&mut self, cx: &mut Context<Self>) {
        if self.view.show_all_filters(self.session.comparison.as_ref()) {
            cx.notify();
        }
    }

    /// The current name-filter pattern shown in the Filters combo.
    pub fn filter_pattern(&self) -> Option<&str> {
        self.view.filter_pattern()
    }

    /// The entered filter patterns, oldest first (persisted in the
    /// session settings).
    pub fn filter_history(&self) -> &[String] {
        &self.session.settings.name_filter
    }

    /// The full filter editor's rules, one glob token per entry with a
    /// `!` prefix marking excludes (persisted in the session settings).
    pub fn filter_rules(&self) -> &[String] {
        &self.session.settings.filter_rules
    }

    /// Replace the filter editor's rules and re-apply the combined name
    /// filter (quick pattern plus rules) to the visible rows. The
    /// selection follows the entry with the same name when it survives.
    pub fn set_filter_rules(
        &mut self,
        rules: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if rules == self.session.settings.filter_rules {
            return;
        }
        self.session.settings.filter_rules = rules;
        self.view.reapply_filter(
            self.session.comparison.as_ref(),
            &self.session.settings.filter_rules,
            cx,
        );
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
        if self.view.filter_pattern() == Some(pattern) {
            return;
        }
        self.view.set_filter_pattern(
            self.session.comparison.as_ref(),
            (!pattern.is_empty()).then(|| pattern.to_string()),
            &self.session.settings.filter_rules,
            cx,
        );
        if !pattern.is_empty()
            && self.session.settings.name_filter.last().map(String::as_str)
                != Some(pattern)
        {
            self.session.settings.name_filter.push(pattern.to_string());
        }
        if pattern.is_empty() {
            log::push(LogLevel::Info, "Filter cleared", cx);
        } else {
            log::push(LogLevel::Info, format!("Filter set: {pattern}"), cx);
        }
        cx.notify();
    }

    /// Expand or collapse the directory with the given root-relative
    /// path, keeping the selection on the same entry by name.
    pub fn toggle_expanded(&mut self, path: &str, cx: &mut Context<Self>) {
        self.view
            .toggle_expanded(self.session.comparison.as_ref(), path);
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
        if self.view.set_dir_expanded(
            self.session.comparison.as_ref(),
            path,
            expanded,
        ) {
            cx.notify();
        }
    }

    /// Expand every directory in the loaded tree.
    pub fn expand_all(&mut self, cx: &mut Context<Self>) {
        self.view.expand_all(self.session.comparison.as_ref());
        cx.notify();
    }

    /// Collapse every expanded directory.
    pub fn collapse_all(&mut self, cx: &mut Context<Self>) {
        self.view.collapse_all(self.session.comparison.as_ref());
        cx.notify();
    }

    /// Invert the multi-selection over the visible rows: selected rows
    /// become unselected and vice versa. The cursor row counts as
    /// selected.
    pub fn invert_selection(&mut self, cx: &mut Context<Self>) {
        self.view.invert_selection();
        cx.notify();
    }

    /// Select every visible file row (the toolbar's Select ▸ Select
    /// files by filter command): the rows already pass the quick
    /// pattern and the editor rules, so this selects what the filter
    /// leaves visible. Directories stay out of the selection.
    pub fn select_by_filter(&mut self, cx: &mut Context<Self>) {
        self.view.select_by_filter(self.session.comparison.as_ref());
        cx.notify();
    }

    /// Root-relative paths of every visible file row, in display order
    /// (the Sessions ▸ Export filenames command writes these).
    pub fn visible_file_paths(&self) -> Vec<String> {
        self.view
            .visible_file_paths(self.session.comparison.as_ref())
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
        if self.session.set_compare_files(compare_files) {
            self.reload(cx);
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
