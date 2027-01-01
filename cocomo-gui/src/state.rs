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

mod core;
mod fs_ops;
mod load;
mod loading;
mod nav;
mod navigation;
mod session;
mod transfer;
mod view;

pub use self::{
    core::{AppState, AttributesDetail, StatusSummary},
    nav::NavStep,
    navigation::BaseSide,
    session::MergeRowStatus,
    transfer::SyncKind,
    view::{
        DisplayFilters, FilterPreset, SortKey, StatusCategory, StatusFilter,
        status_category,
    },
};
pub(crate) use self::{
    navigation::resolve_open_pair,
    session::entry_endpoints,
    transfer::{TransferPlan, transfer_plan_for},
    view::TreeRow,
};

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use cocomo_lib::{
        CancellationToken, DirComparison, DirEntry, DirEntryStatus, EntryInfo,
        LocalEndpoints, ScanWarning, SessionType, TransferAction,
        filter::compile_name_filters,
    };
    use gpui::{AppContext as _, TestAppContext};

    use super::*;
    use crate::{
        log::LogLevel,
        state::{
            nav::{endpoints_at_depth, nav_step_for},
            transfer::collect_sync_items,
            view::compute_display_order,
        },
    };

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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let entry = entry(
            "sub",
            DirEntryStatus::Same,
            Some(info("sub", 1, "")),
            Some(info("other/sub", 1, "")),
        );
        let (left, right) = entry_endpoints(
            &entry,
            &local_scope.endpoint("/left"),
            &local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        // Only identical entries: walking must not move the selection.
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            )
        });

        state.update(cx, |state, _| {
            // Exercise the pure bookkeeping half of the swap; the
            // public method mirrors the comparison in place and is
            // covered by the dedicated swap test below.
            state.nav.nav_steps.push(NavStep {
                label: "sub".into(),
                left: "sub".into(),
                right: "other/sub".into(),
            });
            state.session.left = state.session.left.join("sub");
            state.session.right = state.session.right.join("other/sub");
            state.swap_sides_in_place();
            assert_eq!(state.session.left.display(), "/right/other/sub");
            assert_eq!(state.session.right.display(), "/left/sub");
            assert_eq!(state.nav.root_left.display(), "/right");
            assert_eq!(state.nav.root_right.display(), "/left");
            assert_eq!(state.nav.nav_steps[0].left, "other/sub");
            assert_eq!(state.nav.nav_steps[0].right, "sub");
        });
    }

    #[gpui::test]
    fn swap_sides_mirrors_comparison_and_reapplies_filters(
        cx: &mut TestAppContext,
    ) {
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            )
        });

        state.update(cx, |state, cx| {
            state.set_comparison_for_test(comparison(sample_entries()));
            // The sample has no left-newer entry, so the preset hides
            // every row before the swap.
            state.set_filter_preset(FilterPreset::LeftNewer, cx);
            assert!(state.view.tree_rows.is_empty());

            state.swap_sides(cx);

            // No reload: the displayed comparison was mirrored in place.
            assert!(!state.load.loading);
            // delta.txt was right-newer and is now the only visible
            // left-newer row.
            assert_eq!(state.view.tree_rows.len(), 1);
            let entry = state.selected_entry().unwrap();
            assert_eq!(entry.name, "delta.txt");
            assert_eq!(entry.status, DirEntryStatus::LeftNewer);
            // The side metadata followed the swap.
            assert_eq!(entry.left.as_ref().unwrap().size, 400);
            assert_eq!(entry.right.as_ref().unwrap().size, 300);

            // The left orphan became a right orphan.
            let entries = &state.session.comparison.as_ref().unwrap().entries;
            let charlie =
                entries.iter().find(|e| e.name == "charlie.txt").unwrap();
            assert_eq!(charlie.status, DirEntryStatus::RightOrphan);
            assert!(charlie.left.is_none());
            assert!(charlie.right.is_some());
        });
    }

    #[test]
    fn endpoints_at_depth_join_each_step_side() {
        let local_scope = LocalEndpoints::new();
        let root_left = local_scope.endpoint("/left");
        let root_right = local_scope.endpoint("/right");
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let logged: Vec<(LogLevel, String)> = cx.update(|cx| {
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(comparison(sample_entries()));
            state
        });

        state.update(cx, |state, cx| {
            // Simulate an in-flight load without spawning the real task.
            state.load.loading = true;
            state.load.busy_label = Some("scanning…".into());
            state.load.cancel_token = Some(CancellationToken::new());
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
        let local_scope = LocalEndpoints::new();
        // Navigation restores go through the tokio bridge, so the test
        // installs a runtime handle for the duration.
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            )
        });

        state.update(cx, |state, _cx| {
            // A fresh session has nowhere to go back to.
            assert!(!state.can_go_back());
            assert!(!state.can_go_forward());

            // Recording a navigation step makes back available.
            state.nav.nav_steps.push(NavStep {
                label: "sub".into(),
                left: "sub".into(),
                right: "sub".into(),
            });
            state.session.left = state.session.left.join("sub");
            state.session.right = state.session.right.join("sub");
            state.nav.record_history();
            assert!(state.can_go_back());

            // Stepping back restores the session roots.
            state.nav.history_pos -= 1;
            state.restore_history(_cx);
            assert_eq!(state.left().display(), "/left");
            assert_eq!(state.right().display(), "/right");
            assert!(state.nav_steps().is_empty());
            assert!(state.can_go_forward());

            // Stepping forward returns to the entered directory.
            state.nav.history_pos += 1;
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
        let local_scope = LocalEndpoints::new();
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
                local_scope.endpoint(&left_root),
                local_scope.endpoint(&right_root),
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
            assert_eq!(*state.left(), local_scope.endpoint(&left_root));
            assert_eq!(*state.right(), local_scope.endpoint(&right_root));
            assert!(state.nav_steps().is_empty());
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A failed ancestor scan surfaces as an error instead of leaving
    /// the merge column silently empty.
    #[gpui::test]
    fn merge_scan_failure_surfaces_error(cx: &mut TestAppContext) {
        let local_scope = LocalEndpoints::new();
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
                local_scope.endpoint(&left_root),
                local_scope.endpoint(&right_root),
                "merge-fail".into(),
                cx,
            );
            state.session.session_type = SessionType::DirMerge;
            state.session.center = Some(local_scope.endpoint(&center_absent));
            // Isolate the merge scan; the content pass is out of scope.
            state.session.settings.compare_files = false;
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
        let local_scope = LocalEndpoints::new();
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        cx.executor().allow_parking();

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
            state.load.loading = true;
            // Pre-cancel the token so the pass aborts deterministically
            // in its Err arm with FsError::Cancelled, the only failure
            // mode compare_content_pair_node has.
            let token = CancellationToken::new();
            token.cancel();
            state.load.cancel_token = Some(token);
            // Keep load_revision unchanged so the pass reaches the Err
            // arm instead of the superseded-load early return.
            let revision = state.load.load_revision;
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
        let local_scope = LocalEndpoints::new();
        let _rt = init_tokio_handle();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        fn differing(
            cx: &mut TestAppContext,
            local: &LocalEndpoints,
            entries: Vec<DirEntry>,
        ) -> gpui::Entity<AppState> {
            cx.new(|cx| {
                let mut state = AppState::new(
                    local.endpoint("/left"),
                    local.endpoint("/right"),
                    "test".into(),
                    cx,
                );
                state.set_comparison_for_test(comparison(entries));
                state
            })
        }

        let both = differing(
            cx,
            &local_scope,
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
            &local_scope,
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
            &local_scope,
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
                local_scope.endpoint("/same"),
                local_scope.endpoint("/same"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
        let local_scope = LocalEndpoints::new();
        init_log_globals(cx);
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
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
