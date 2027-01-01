// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Thin adapters from a [`SessionView`] to the diff-group model in
//! `cocomo-lib`.
//!
//! The difference analysis itself (which lines differ, how they group into
//! contiguous blocks, and where the cursor sits relative to those groups)
//! lives on [`TextDiff`] in `cocomo-lib` and is tested there. These helpers
//! only bridge the session's `Option<TextDiff>` and its table selection to
//! those methods, so the view layer never has to unwrap the diff itself.

use cocomo_lib::DirEntryStatus;

use crate::state::{SessionContent, SessionView, TextDiffView};

/// The difference groups a text session can navigate to, as display indices.
///
/// A group keeps its place in the sequence while at least one of its
/// difference rows survives the chunk show-mask, and its target is that row's
/// display index. A group whose difference rows are all hidden drops out:
/// the trailing context rows it spans up to the next group start are not
/// navigation targets of their own, so `n`/`N` never lands on a row that is
/// not a difference.
fn text_group_starts(text: &TextDiffView) -> Vec<usize> {
    let Some(diff) = text.text_diff.as_ref() else {
        return Vec::new();
    };
    let starts = diff.group_starts();
    let model_end = |i: usize| {
        starts.get(i + 1).copied().unwrap_or(text.merged_rows.len())
    };
    let list = text.display_list();
    starts
        .iter()
        .enumerate()
        .filter_map(|(i, &start)| {
            // The display list is in model order, so the group's visible
            // rows form one contiguous slice of it.
            let from = list.partition_point(|&model| model < start);
            let end = model_end(i);
            list[from..]
                .iter()
                .take_while(|&&model| model < end)
                .position(|&model| {
                    text.merged_rows[model].status.is_difference()
                })
                .map(|offset| from + offset)
        })
        .collect()
}

/// Return the first row index of each contiguous difference group.
///
/// Each element is the row index (0-based into the table the cursor
/// addresses) where a difference group starts. These are the targets for
/// n/N navigation.
///
/// Text sessions group their differing lines into blocks, mapped through the
/// display list so the targets are rows the chunk mask actually shows;
/// directory sessions treat every entry whose status carries a non-equal bit
/// (anything outside `DirEntryStatus::EQUAL`) as its own group, so n/N
/// step through the differing entries one by one.
pub fn diff_group_starts(session: &SessionView) -> Vec<usize> {
    match &session.content {
        SessionContent::Dir(_) => session
            .visible_rows()
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                // A group counts as a difference when it carries any
                // non-equal bit.
                !row.entry
                    .status
                    .intersection(!DirEntryStatus::EQUAL)
                    .is_empty()
            })
            .map(|(i, _)| i)
            .collect(),
        SessionContent::Text(text) => text_group_starts(text),
    }
}

/// Return the current diff group index (1-based) and total count.
///
/// Returns `(current, total)` where `current` is 1-based, `(0, total)` if the
/// cursor precedes the first group, and `(0, 0)` for a session with no text
/// diff. Both counts cover the groups the chunk mask shows, so the status
/// bar's `Diff i/n` matches where `n`/`N` actually takes the cursor.
pub fn current_diff_position(session: &SessionView) -> (usize, usize) {
    let SessionContent::Text(text) = &session.content else {
        return (0, 0);
    };
    let groups = text_group_starts(text);
    let total = groups.len();
    if total == 0 {
        return (0, 0);
    }
    // The cursor is a display index, just like the group targets, so the
    // group it sits in is the last one starting at or before it.
    let cursor = session.ui.table_state.selected().unwrap_or(0);
    let current = groups
        .iter()
        .rposition(|&start| cursor >= start)
        .map_or(0, |i| i + 1);
    (current, total)
}

/// Return the memoization key of the text diff row model: the session
/// identity, the diff revision, which
/// [`TextDiffView::set_text_diff`](crate::state::TextDiffView::set_text_diff)
/// bumps on every replacement, and the chunk show-mask.
///
/// The revision subsumes the merged row count: the rows are only rebuilt
/// together with the diff, and a fresh session gets a fresh id. The mask
/// must be part of the key as well because toggling a chunk group changes
/// the rendered rows while leaving both the diff and its revision alone.
///
/// `None` for a directory session, which has no text row model to memoize.
pub fn rows_memo_key(session: &SessionView) -> Option<(usize, u64, u8)> {
    session
        .text()
        .map(|text| (session.core.id, text.revision, text.show_chunks.bits()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use cocomo_lib::{
        Grammar, LocalEndpoints, TextCompareSettings, compare_texts,
    };

    use super::*;
    use crate::state::{ChunkFilter, ChunkStatus, TextRules, TextSource};

    /// Text session with 12 merged rows: line 3 differs, lines 4 and 5
    /// were added on the right, line 7 (left) differs against line 9
    /// (right).
    fn session() -> SessionView {
        let local = LocalEndpoints::new();
        let left = "l1\nl2\nA\nl4\nl5\nl6\nB\nl8\nl9\nl10\n";
        let right = "l1\nl2\nB\nX\nY\nl4\nl5\nl6\nA\nl8\nl9\nl10\n";
        let diff = compare_texts(left, right, &TextCompareSettings::new());
        SessionView::new_text_compare(
            local.endpoint(PathBuf::from("/left")),
            local.endpoint(PathBuf::from("/right")),
            diff,
            Grammar::plain_text(),
            TextSource {
                left: left.to_string(),
                right: right.to_string(),
                rules: TextRules::default(),
            },
        )
    }

    #[test]
    fn diff_group_starts_delegates_to_lib() {
        // Diff rows 2, 3, 4 (0-based into the merged view) form one group,
        // row 8 another.
        assert_eq!(diff_group_starts(&session()), vec![2, 8]);
    }

    #[test]
    fn current_diff_position_uses_the_selected_row() {
        let mut session = session();
        session.ui.table_state.select(Some(0));
        assert_eq!(current_diff_position(&session), (0, 2));
        session.ui.table_state.select(Some(3));
        assert_eq!(current_diff_position(&session), (1, 2));
        session.ui.table_state.select(Some(11));
        assert_eq!(current_diff_position(&session), (2, 2));
    }

    #[test]
    fn session_without_a_text_diff_is_empty() {
        let mut session = session();
        session.text_mut().unwrap().set_text_diff(None);
        assert!(diff_group_starts(&session).is_empty());
        assert_eq!(current_diff_position(&session), (0, 0));
    }

    #[test]
    fn rows_memo_key_changes_on_an_equal_row_count_diff_replacement() {
        // Same line shape as the helper session's diff (identical common
        // lines and differing positions), but different content on the
        // differing lines.
        let left = "l1\nl2\nC\nl4\nl5\nl6\nD\nl8\nl9\nl10\n";
        let right = "l1\nl2\nE\nX\nY\nl4\nl5\nl6\nF\nl8\nl9\nl10\n";
        let mut session = session();
        let key_before = rows_memo_key(&session);
        let rows_before = session.text().unwrap().merged_rows.len();
        session
            .text_mut()
            .unwrap()
            .set_text_diff(Some(compare_texts(
                left,
                right,
                &TextCompareSettings::new(),
            )));

        assert_eq!(session.text().unwrap().merged_rows.len(), rows_before);
        assert_ne!(rows_memo_key(&session), key_before);
    }

    #[test]
    fn rows_memo_key_changes_on_a_chunk_mask_toggle() {
        let mut session = session();
        let key_before = rows_memo_key(&session);
        // The mask changes neither the revision nor the row count, so it has
        // to show up in the key on its own.
        session.toggle_chunk_filter(ChunkFilter::Equal);
        let text = session.text().unwrap();
        assert_eq!(text.revision, 0);
        let key_after = rows_memo_key(&session);
        assert_ne!(key_after, key_before);
        assert_eq!(
            key_after.map(|(id, revision, _)| (id, revision)),
            key_before.map(|(id, revision, _)| (id, revision))
        );
    }

    #[test]
    fn hidden_groups_leave_the_navigation_targets() {
        let mut session = session();
        // Hiding the changed chunks leaves the first group reachable through
        // its right-only rows and drops the second group, which consists of
        // a single changed row.
        session.toggle_chunk_filter(ChunkFilter::Different);
        let groups = diff_group_starts(&session);
        let text = session.text().unwrap();
        assert_eq!(groups.len(), 1);
        let model = text.model_row(groups[0]).unwrap();
        assert_eq!(
            ChunkStatus::from(text.merged_rows[model].status),
            ChunkStatus::RIGHT_ONLY
        );
        // The status bar counts exactly the groups n/N can reach.
        session.set_cursor(Some(0));
        assert_eq!(current_diff_position(&session), (0, 1));
        session.set_cursor(Some(groups[0]));
        assert_eq!(current_diff_position(&session), (1, 1));
    }
}
