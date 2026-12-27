// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Snapshot diff modal: the comparison result of issue #171.
//!
//! The modal shows what changed on the live tree since the snapshot the
//! browser selected: a header line naming the snapshot, a [`SessionTable`]
//! of the change rows (status, path, snapshot and live size), and a
//! footer summarizing the counts. It is read-only — `j`/`k`, `Home`/`End`
//! and `PgUp`/`PgDn` navigate the rows, `Esc`/`q` close it — so its
//! handler runs in the modal's exclusive input layer and owns exactly the
//! keys of [`keys::KeyScope::SnapshotDiff`] (issue #171).
//!
//! Like [`super::snapshot_browser`] the modal is app-level: its state
//! lives in [`snapshot_diff`](crate::state::AppState::snapshot_diff), so
//! a comparison result also displays on the welcome screen. The rows are
//! pre-rendered [`CellRow`]s built once per view change and shared
//! through an `Arc`, so per-frame clones stay cheap for large trees.

use std::sync::Arc;

use cocomo_lib::{SnapshotEntryStatus, format_size};
use ratatui_kit::{
    crossterm::event::{Event, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        style::{Modifier, Style},
        text::{Line, Span},
        widgets::Padding,
    },
};

use super::{
    frame::hint_line,
    rows::{CellRow, cell_row_renderer},
    session_table::SessionTable,
    theme::CocomoTheme,
};
use crate::{
    controller::{
        dispatch_snapshot_diff_key, move_snapshot_diff_selection,
        select_snapshot_diff_row,
    },
    snapshot_model::SnapshotDiffView,
    state::APP_STATE,
};

/// Snapshot diff modal rendered above everything but the error alert.
#[component]
pub(super) fn SnapshotDiffModal(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // The modal is app-level: its state lives in
    // `AppState::snapshot_diff`, not in the active session.
    let view: Option<SnapshotDiffView> =
        app_handle.read().snapshot_diff.clone();
    let open = view.is_some();

    let layer = hooks.use_input_layer(open, true);
    hooks.use_event_handler(
        EventScope::Layer(layer),
        EventPriority::High,
        move |event| {
            let Event::Key(key) = event else {
                return EventResult::Ignored;
            };
            if key.kind != KeyEventKind::Press {
                return EventResult::Ignored;
            }
            if dispatch_snapshot_diff_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some(view) = view else {
        // Closed: a zero-sized `Modal` instead of a `Fragment` whose
        // default `Fill(1)` height would steal the main view's rows.
        return element!(Modal(open: false)).into_any();
    };

    // Flatten the view state into render values before `element!` (let
    // bindings are not allowed inside `element!` children blocks).
    let header = Line::from(vec![
        Span::styled(
            format!("{}:{}", view.listing.provider, view.listing.root),
            theme.title,
        ),
        Span::styled(
            format!(
                "  \u{b7} captured {}  \u{b7} {} entries",
                view.listing.created_at.format("%Y-%m-%d %H:%M:%S"),
                view.listing.entry_count,
            ),
            theme.dim,
        ),
    ]);
    let rows = diff_rows(&view, &theme);
    let summary = if view.diff.counts.has_changes() {
        Line::from(Span::styled(view.diff.counts.summary(), theme.dim))
    } else {
        Line::from(Span::styled("No changes.", theme.dim))
    };
    let selected = if view.row_count() == 0 {
        None
    } else {
        Some(view.selected)
    };

    element!(
        Modal(
            open: true,
            // Reuse this component's layer; see `FilterPanel`.
            layer: Some(layer),
            width: Constraint::Percentage(90),
            height: Constraint::Percentage(90),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(" Snapshot Comparison ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&[
                    ("j/k", "select"),
                    ("PgUp/PgDn", "page"),
                    ("Home/End", "jump"),
                    ("Esc", "close"),
                ])
                .style(theme.dim)
                .centered(),
                padding: Padding::uniform(1),
            ) {
                // The text rows must claim an explicit `Length` height:
                // the default child constraint is `Min(0)`, which absorbs
                // the free space a sibling `Fill(1)` element needs,
                // collapsing the table to zero rows.
                View(height: Constraint::Length(1)) {
                    Text(text: header)
                }
                SessionTable(
                    selected: selected,
                    selection_range: None,
                    title: view.listing.id.clone(),
                    columns: vec![
                        TableColumn::new("Status", Constraint::Length(8)),
                        TableColumn::new("Path", Constraint::Fill(1)),
                        TableColumn::new(
                            "Snapshot",
                            Constraint::Length(10),
                        ),
                        TableColumn::new(
                            "Live",
                            Constraint::Length(10),
                        ),
                    ],
                    rows: rows,
                    render_row: Some(cell_row_renderer()),
                    empty_message: Line::from(
                        "The snapshot matches the live tree.",
                    ),
                    on_select: Handler::from(move |index| {
                        select_snapshot_diff_row(index);
                    }),
                    on_extend: Handler::from(move |index| {
                        select_snapshot_diff_row(index);
                    }),
                    on_scroll: Handler::from(move |delta| {
                        move_snapshot_diff_selection(delta);
                    }),
                )
                View(height: Constraint::Length(1)) {
                    Text(text: summary)
                }
            }
        }
    )
    .into_any()
}

/// Pre-render the change rows of `view` for the table.
///
/// The status cell carries the diff color (red for modified, blue for
/// added, dim gray for deleted, mirroring the status color roles of the
/// comparison table); the size cells show `-` for the side the entry does
/// not exist on, as in the CLI's compare listing.
fn diff_rows(view: &SnapshotDiffView, theme: &CocomoTheme) -> Vec<CellRow> {
    let cells: Vec<Arc<[_]>> = view
        .diff
        .rows
        .iter()
        .map(|row| {
            let style = diff_status_style(row.status, theme);
            Arc::from(vec![
                TableCell::new(status_label(row.status)).style(style),
                TableCell::new(row.path.clone()),
                TableCell::new(
                    row.snapshot_size
                        .map(format_size)
                        .unwrap_or_else(|| "-".to_string()),
                ),
                TableCell::new(
                    row.live_size
                        .map(format_size)
                        .unwrap_or_else(|| "-".to_string()),
                ),
            ])
        })
        .collect();
    cells
        .into_iter()
        .enumerate()
        .map(|(index, cells)| CellRow::new(index, cells))
        .collect()
}

/// The style of a change row's status cell.
fn diff_status_style(
    status: SnapshotEntryStatus,
    theme: &CocomoTheme,
) -> Style {
    let color = match status {
        // A changed entry reads like a differing comparison entry.
        SnapshotEntryStatus::Modified => theme.status.different,
        // One-sided entries read like orphans of the comparison table.
        SnapshotEntryStatus::Added => theme.status.orphan,
        // A vanished entry, and the never-listed unchanged class, fade.
        SnapshotEntryStatus::Deleted | SnapshotEntryStatus::Unchanged => {
            theme.status.equal
        }
    };
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}

/// The status cell text: the class name, as in the modal's summary.
fn status_label(status: SnapshotEntryStatus) -> &'static str {
    match status {
        SnapshotEntryStatus::Unchanged => "unchanged",
        SnapshotEntryStatus::Modified => "modified",
        SnapshotEntryStatus::Added => "added",
        SnapshotEntryStatus::Deleted => "deleted",
    }
}
