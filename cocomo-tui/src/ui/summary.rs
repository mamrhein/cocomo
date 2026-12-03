// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Change summary shared by the approval dialogs.
//!
//! [`change_summary`] turns a list of planned [`TransferItem`]s into the
//! lines that describe the change before it is approved: one block per
//! distinct action, each opening with a styled summary line that names the
//! op once (`copy left → right: 2 files, 1 dir`) followed by that group's
//! item rows, indented below it (`  a.txt`). The list is complete — every
//! planned item stays its own row, nothing is collapsed — and the delete
//! groups lead, so the irreversible deletions are always the first rows
//! the user reviews. The
//! transfer dialog feeds it the preview of the option under the cursor and
//! the sync approval modal the whole planned batch, so both answer the same
//! question — "what will change?" — with the same rendering. Summary lines
//! carry [`CocomoTheme::transfer_action_style`], the same colors the
//! sync-preview table uses.

use cocomo_lib::{TransferAction, TransferItem};
use ratatui_kit::ratatui::text::{Line, Span};

use super::theme::CocomoTheme;

/// The action groups, in display order: deletes, then copies, then moves,
/// each pointing right-to-left-last so the irreversible groups lead the
/// summary and the dominant left → right direction reads first per op.
const ACTION_ORDER: [TransferAction; 6] = [
    TransferAction::DeleteRight,
    TransferAction::DeleteLeft,
    TransferAction::CopyRight,
    TransferAction::CopyLeft,
    TransferAction::MoveRight,
    TransferAction::MoveLeft,
];

/// Render the changes `items` would apply.
///
/// Empty for an empty item list, so a caller can render the summary
/// unconditionally and simply gets nothing when the highlighted option
/// would not change anything.
///
/// Every item gets its own row under its action's summary line (stable
/// within each group); the delete groups render first so the destructive
/// entries are never hidden behind the copies and moves.
pub(super) fn change_summary(
    items: &[TransferItem],
    theme: &CocomoTheme,
) -> Vec<Line<'static>> {
    if items.is_empty() {
        return Vec::new();
    }

    // One block per action that actually occurs, in the fixed display
    // order: a styled summary line naming the op and its totals, then the
    // group's item rows indented below it, in plan order. The op and
    // direction appear only in the summary line, never repeated per row.
    // Deletes lead via the group order, so the entries the user must
    // review most carefully are never buried behind the rest.
    let mut lines: Vec<Line<'static>> = Vec::new();
    for &action in &ACTION_ORDER {
        let group: Vec<&TransferItem> =
            items.iter().filter(|item| item.action == action).collect();
        if group.is_empty() {
            continue;
        }
        let files = group.iter().filter(|item| !item.is_dir).count();
        lines.push(Line::from(Span::styled(
            format!(
                "{}: {}",
                action.label(),
                count_totals(files, group.len() - files)
            ),
            theme.transfer_action_style(action),
        )));
        lines.extend(group.iter().map(|item| {
            if item.is_dir {
                Line::from(format!(
                    "  {}{}",
                    item.rel_path,
                    std::path::MAIN_SEPARATOR
                ))
            } else {
                Line::from(format!("  {}", item.rel_path))
            }
        }));
    }
    lines
}

/// Format `N files, M dirs` totals, omitting the zero parts.
pub(super) fn count_totals(files: usize, dirs: usize) -> String {
    let plural = |count: usize, noun: &str| {
        format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
    };
    let mut parts = Vec::new();
    if files > 0 {
        parts.push(plural(files, "file"));
    }
    if dirs > 0 {
        parts.push(plural(dirs, "dir"));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use cocomo_lib::TransferAction::*;

    use super::*;

    fn item(action: TransferAction, name: &str, is_dir: bool) -> TransferItem {
        TransferItem::new(action, name.into(), is_dir, format!("dir/{name}"))
    }

    #[test]
    fn empty_plan_renders_nothing() {
        assert!(change_summary(&[], &CocomoTheme::default()).is_empty());
    }

    #[test]
    fn totals_group_by_action_with_file_and_dir_counts() {
        let items = vec![
            item(CopyRight, "a.txt", false),
            item(CopyRight, "b.txt", false),
            item(CopyRight, "sub", true),
            item(DeleteLeft, "gone.txt", false),
        ];
        let lines = change_summary(&items, &CocomoTheme::default());
        let texts: Vec<String> =
            lines.iter().map(ToString::to_string).collect();
        // The delete group leads: its summary line, then its indented
        // path; then the copy group's summary and its paths in plan
        // order.
        assert!(texts[0].contains("delete left: 1 file"));
        assert_eq!(texts[1], "  dir/gone.txt");
        assert!(texts[2].contains("copy left \u{2192} right: 2 files, 1 dir"));
        assert_eq!(texts[3], "  dir/a.txt");
        assert_eq!(texts[4], "  dir/b.txt");
        assert_eq!(
            texts[5],
            format!("  dir/sub{}", std::path::MAIN_SEPARATOR)
        );
    }

    #[test]
    fn single_counts_are_singular() {
        let lines = change_summary(
            &[item(MoveRight, "a.txt", false)],
            &CocomoTheme::default(),
        );
        assert!(
            lines[0]
                .to_string()
                .contains("move left \u{2192} right: 1 file")
        );
    }

    #[test]
    fn all_item_rows_are_listed_never_collapsed() {
        // Regression test for issue #48: the summary used to cap the item
        // rows at five and collapse the tail into a dim `+N more` line.
        // Every planned operation must be reviewable before approval.
        let item_count = 9;
        let items: Vec<TransferItem> = (0..item_count)
            .map(|i| item(CopyRight, &format!("f{i}.txt"), false))
            .collect();
        let lines = change_summary(&items, &CocomoTheme::default());
        // 1 group summary line + one row per item.
        assert_eq!(lines.len(), 1 + item_count);
        let texts: Vec<String> =
            lines.iter().map(ToString::to_string).collect();
        assert!(
            !texts.iter().any(|t| t.contains("more")),
            "item rows were collapsed: {texts:?}"
        );
        for i in 0..item_count {
            let path = format!("dir/f{i}.txt");
            assert!(
                texts.iter().any(|t| t.contains(&path)),
                "missing item row for {path}: {texts:?}"
            );
        }
    }

    #[test]
    fn delete_rows_lead_a_mirror_style_plan() {
        // Regression test for issue #48: in a mirror-style plan the copies
        // come first and the deletes last in plan order, so the old cap
        // hid exactly the destructive entries the user needs to review.
        // The delete rows must render before all copy/move rows.
        let mut items: Vec<TransferItem> = (0..6)
            .map(|i| item(CopyRight, &format!("keep{i}.txt"), false))
            .collect();
        items.push(item(DeleteRight, "gone1.txt", false));
        items.push(item(DeleteLeft, "gone2.txt", false));

        let lines = change_summary(&items, &CocomoTheme::default());
        let texts: Vec<String> =
            lines.iter().map(ToString::to_string).collect();

        // 3 group blocks (delete right, delete left, copy) with one row
        // per item under their group, nothing collapsed.
        assert_eq!(lines.len(), 3 + 8);
        assert!(
            !texts.iter().any(|t| t.contains("more")),
            "item rows were collapsed: {texts:?}"
        );

        let first_copy = texts
            .iter()
            .position(|t| t.contains("dir/keep0.txt"))
            .expect("missing first copy row");
        let last_delete = texts
            .iter()
            .rposition(|t| t.contains("dir/gone2.txt"))
            .expect("missing last delete row");
        assert!(
            last_delete < first_copy,
            "delete rows must lead the item rows: {texts:?}"
        );
    }

    #[test]
    fn item_rows_do_not_repeat_the_action_label() {
        // The grouped format names the op and direction only in each
        // group's summary line; the indented item rows carry just the
        // path.
        let items = vec![
            item(CopyRight, "a.txt", false),
            item(MoveLeft, "b.txt", false),
            item(DeleteRight, "c.txt", true),
        ];
        let lines = change_summary(&items, &CocomoTheme::default());
        let item_rows: Vec<String> = lines
            .iter()
            .map(ToString::to_string)
            .filter(|t| t.starts_with("  "))
            .collect();
        assert_eq!(item_rows.len(), 3);
        for row in &item_rows {
            let lower = row.to_lowercase();
            assert!(
                !lower.contains("copy")
                    && !lower.contains("move")
                    && !lower.contains("delete")
                    && !row.contains('\u{2192}'),
                "item row repeats the action label: {row:?}"
            );
        }
    }

    #[test]
    fn groups_list_deletes_then_copies_then_moves() {
        // Plan order is scrambled on purpose; the group order must be
        // deletes, copies, moves, right-to-left last within each op.
        let items = vec![
            item(MoveRight, "m1.txt", false),
            item(CopyLeft, "c2.txt", false),
            item(DeleteRight, "d1.txt", false),
            item(CopyRight, "c1.txt", false),
            item(DeleteLeft, "d2.txt", false),
            item(MoveLeft, "m2.txt", false),
        ];
        let lines = change_summary(&items, &CocomoTheme::default());
        let texts: Vec<String> =
            lines.iter().map(ToString::to_string).collect();
        let summary_order = |needle: &str| {
            texts
                .iter()
                .position(|t| t.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?}: {texts:?}"))
        };
        let order = [
            summary_order("delete right"),
            summary_order("delete left"),
            summary_order("copy left \u{2192} right"),
            summary_order("copy right \u{2192} left"),
            summary_order("move left \u{2192} right"),
            summary_order("move right \u{2192} left"),
        ];
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "groups must be deletes, copies, moves: {texts:?}"
        );
    }
}
