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

use cocomo_lib::{DirEntryStatus, TextDiff};

use crate::state::{SessionContent, SessionView};

/// Return the first row index of each contiguous difference group.
///
/// Each element is the row index (0-based into the merged view) where a
/// difference group starts. These are the targets for n/N navigation.
///
/// Text sessions group their differing lines into blocks; directory
/// sessions treat every entry whose status carries a non-equal bit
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
        SessionContent::Text(_) => session
            .text()
            .and_then(|text| text.text_diff.as_ref())
            .map_or_else(Vec::new, TextDiff::group_starts),
    }
}

/// Return the current diff group index (1-based) and total count.
///
/// Returns `(current, total)` where `current` is 1-based, `(0, total)` if the
/// cursor precedes the first group, and `(0, 0)` for a session with no text
/// diff.
pub fn current_diff_position(session: &SessionView) -> (usize, usize) {
    match session.text().and_then(|text| text.text_diff.as_ref()) {
        Some(diff) => {
            let selected = session.ui.table_state.selected().unwrap_or(0);
            diff.position_of(selected)
        }
        None => (0, 0),
    }
}

/// Return the memoization key of the text diff row model: the session
/// identity plus the diff revision, which
/// [`TextDiffView::set_text_diff`](crate::state::TextDiffView::set_text_diff)
/// bumps on every replacement.
///
/// The revision subsumes the merged row count: the rows are only rebuilt
/// together with the diff, and a fresh session gets a fresh id.
///
/// `None` for a directory session, which has no text row model to memoize.
pub fn rows_memo_key(session: &SessionView) -> Option<(usize, u64)> {
    session.text().map(|text| (session.core.id, text.revision))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use cocomo_lib::{Endpoint, Grammar, TextCompareSettings, compare_texts};

    use super::*;
    use crate::state::{TextRules, TextSource};

    /// Text session with 12 merged rows: line 3 differs, lines 4 and 5
    /// were added on the right, line 7 (left) differs against line 9
    /// (right).
    fn session() -> SessionView {
        let left = "l1\nl2\nA\nl4\nl5\nl6\nB\nl8\nl9\nl10\n";
        let right = "l1\nl2\nB\nX\nY\nl4\nl5\nl6\nA\nl8\nl9\nl10\n";
        let diff = compare_texts(left, right, &TextCompareSettings::new());
        SessionView::new_text_compare(
            Endpoint::local(PathBuf::from("/left")),
            Endpoint::local(PathBuf::from("/right")),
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
}
