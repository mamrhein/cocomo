// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Directory comparison view component.

use cocomo_lib::{DirEntryStatus, filter::DisplayFilters};
use ratatui_kit::{
    crossterm::event::{Event, KeyCode, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        text::{Line, Span},
    },
};

use super::{
    frame::{
        COMMAND_PLACEHOLDER, HelpBar, StatusBar, busy_indicator, use_busy_tick,
    },
    rows::{CellRow, cell_row_renderer, dir_rows},
    save_input::SaveInput,
    session_table::SessionTable,
    theme::CocomoTheme,
};
use crate::{
    controller::{
        dispatch_dir_key, extend_selection, scroll_active, select_row,
        set_active_mode, set_mode_buffer, submit_command, submit_search,
    },
    keys::{self, KeyScope},
    state::{APP_STATE, SessionMode, StatusFilter, StatusSummary},
};

/// Directory comparison view using ratatui-kit's `Table` component.
///
/// Subscribes to the global [`APP_STATE`] atom for reactive reads and
/// and registers an event handler that delegates to the controller
/// (`dispatch_dir_key`); all state mutations go through controller
/// functions. The table renders the comparison as an expandable tree with
/// the same box-drawing indicators as `cocomo-cli`'s tree output; the
/// cursor keys `→`/`←` expand or collapse the selected directory in place,
/// and `Enter` opens a new tab rooted at the selection. The table rows are
/// memoized view models ([`CellRow`]) that are rebuilt only when the
/// comparison revision, the tree revision, the display filters, or the name
/// filter changes. All text entry (save name and search) uses `SearchInput`,
/// which owns its exclusive input layer; the filter panel, session browser,
/// settings, and report live in modal components in the App shell.
#[component]
pub(super) fn DirCompareView(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    // Subscribe to global state for re-render notifications on writes.
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();
    // Terminal width drives the help bar wrapping; the hook re-renders on
    // resize. Must stay above the early returns below (stable hook order).
    let (term_width, _) = hooks.use_terminal_size();
    // Spinner frame for the status bar's busy indicator. Like the hooks
    // above it, it must stay above the early returns (stable hook order).
    let busy_tick = use_busy_tick(&mut hooks);

    // Event handler for session-level keys (j/k, g/G, Enter, f, F, etc.).
    // The App component's global handler runs first and consumes global keys
    // (Ctrl+W, Ctrl+Tab, q). For remaining keys, the controller
    // locks the state briefly, lets `handle_session_key` mutate the session,
    // and dispatches the resulting intent. Like the hooks above it, this
    // registration must stay above the early returns below (stable hook
    // order); it captures nothing session-specific, so it can run before the
    // session is resolved.
    hooks.use_event_handler(
        EventScope::Current,
        EventPriority::Normal,
        move |event| {
            let Event::Key(key) = event else {
                return EventResult::Ignored;
            };
            if key.kind != KeyEventKind::Press {
                return EventResult::Ignored;
            }

            if dispatch_dir_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    // Read session data from the atom.
    let app = app_handle.read();
    let session = app.active().filter(|s| s.content.is_dir());
    let dir = session.and_then(|s| s.dir());
    let session_selected = session.and_then(|s| s.ui.table_state.selected());

    // Memo keys: the session identity plus the revision counters and the
    // filters that change the visible rows. `DirComparison` has no
    // `PartialEq`, so the counters (bumped by `set_comparison` and
    // expand/collapse) are the change signal.
    let rows_key = session.and_then(|s| {
        s.dir().map(|d| {
            (
                s.core.id,
                d.comparison_revision,
                d.tree_revision,
                d.content_revision,
                d.display.show_statuses,
                d.display.show_hidden,
                s.ui.name_filter.as_ref().map(|f| f.def.tokens()),
            )
        })
    });

    let entry_rows: Vec<CellRow> = hooks.use_memo(
        || match session {
            Some(s) => dir_rows(&s.visible_rows(), &theme),
            None => Vec::new(),
        },
        rows_key.clone(),
    );

    // Status bar summary: counts over the visible rows only, so the line
    // reacts to expand/collapse. Memoized on the same key as the table
    // rows, keeping the tree walk out of the busy-spinner re-renders.
    let status_summary: Option<StatusSummary> =
        hooks.use_memo(|| session.and_then(|s| s.visible_summary()), rows_key);

    let Some(session) = session else {
        drop(app);
        return element!(View {});
    };
    // The filter above guarantees a dir session; the binding keeps the
    // borrow checker happy without a panic path.
    let Some(dir) = dir else {
        drop(app);
        return element!(View {});
    };

    // Extract rendering data from the session.
    let mode = session.ui.mode.clone();
    let show_same = dir.shows_equal();
    let display = dir.display.clone();
    let name_filter = session.ui.name_filter.as_ref().map(|f| f.def.tokens());
    let has_extra_filter_criteria = session
        .ui
        .name_filter
        .as_ref()
        .is_some_and(|f| f.def.has_extra_criteria());
    let left_path_str = session.core.left.display().to_string();
    let right_path_str = session.core.right.display().to_string();
    let show_help = app.show_help;
    let selection_range = session.selection_range();

    // Extract data needed after dropping the app handle (for status bar and
    // element! rendering). All session references below use these locals.
    let comparison_stats = status_summary.map(|s| {
        format!(
            "Total: {}  Same: {}  Diff: {}  Orphans: {}",
            s.total, s.same, s.different, s.orphans,
        )
    });
    let comparison_is_none = dir.comparison.is_none();
    let operation_notice = dir.operation_notice.clone();
    let warning_notice = dir.warning_notice();
    let busy_label = app.busy_label();

    drop(app);

    // -- Build status bar line -----------------------------------------------
    // When in SaveSession or Search mode, the status bar is replaced by a
    // SearchInput rendered in the element! tree.

    let mut status_bar_line: Line<'static> = Line::from(Span::raw(
        comparison_stats.unwrap_or_else(|| "No data".to_string()),
    ));

    // The completion notice of the last directory operation (a sync's
    // skip notice, a snapshot capture's entry counts) leads the bar until
    // a fresh comparison drops it; a sync's skipped entries are absent
    // from the table, so the bar is the only place explaining why they
    // were not synced.
    let mut leading_notices: Vec<String> = Vec::new();
    if let Some(notice) = operation_notice {
        leading_notices.push(notice);
    }
    if let Some(notice) = warning_notice {
        leading_notices.push(notice);
    }
    if !leading_notices.is_empty() {
        let mut spans = Vec::new();
        for (index, notice) in leading_notices.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw("  |  "));
            }
            spans.push(Span::styled(notice, theme.sync_status));
        }
        spans.push(Span::raw("  |  "));
        spans.append(&mut status_bar_line.spans);
        status_bar_line = Line::from(spans);
    }

    // A running background task takes the front of the status bar, so the
    // spinner is visible whichever line is shown behind it.
    if let Some(label) = busy_label {
        let mut spans = busy_indicator(busy_tick, label, theme.sync_status);
        spans.append(&mut status_bar_line.spans);
        status_bar_line = Line::from(spans);
    }

    // The shown filter states render as the table's state-column glyphs,
    // right-aligned in the same row (hidden first, then the status groups
    // in panel order). Extra criteria the glyphs cannot show (type, size,
    // dates, system files, content regex) append a funnel tag (issue #97,
    // phase 5).
    let mut filter_line = filter_symbols(&display, &theme);
    if has_extra_filter_criteria {
        filter_line
            .spans
            .push(Span::styled(" \u{25bd}", theme.filter_tag));
    }

    // -- Build help bar lines ------------------------------------------------
    // Mode-specific hints stay hand-written (they fit a single line); the
    // normal-mode bindings come from the keymap, wrapped to the terminal
    // width so the bar cannot drift from the actual dispatch and never
    // truncates an item.

    let help_bar_lines: Vec<Line<'static>> =
        if matches!(mode, SessionMode::SaveSession { .. }) {
            vec![Line::from("Enter=save  Esc=cancel")]
        } else if matches!(mode, SessionMode::Search { .. }) {
            vec![Line::from("/=activate  Enter=jump  Esc=cancel")]
        } else if matches!(mode, SessionMode::Command { .. }) {
            vec![Line::from(":=activate  Enter=run  Esc=cancel")]
        } else {
            keys::help_lines(
                &[KeyScope::DirNormal, KeyScope::Global],
                term_width,
            )
        };

    // -- Build the element tree ----------------------------------------------

    // Compute the empty-state message before element! (let bindings are not
    // allowed inside element! children blocks).
    let empty_msg = if comparison_is_none {
        "Loading comparison\u{2026}"
    } else if !show_same {
        "No differing entries."
    } else if name_filter.is_some() {
        "No entries match the current filter."
    } else {
        "Directories are identical."
    };

    // The header's path information now lives in the table's border title,
    // so the view spends no rows on a separate header panel.
    let compare_title = format!("{left_path_str} \u{21c4} {right_path_str}");

    element!(
        View(flex_direction: Direction::Vertical, height: Constraint::Fill(1)) {
            // Main content area: the comparison table.
            SessionTable(
                selected: session_selected,
                selection_range: selection_range,
                title: compare_title,
                columns: vec![
                    TableColumn::new("Name", Constraint::Fill(1)),
                    TableColumn::new(
                        format!("{:>6} {:^17}", "Size", "Modified"),
                        Constraint::Length(24),
                    ),
                    TableColumn::new("S", Constraint::Length(2)),
                    TableColumn::new(
                        format!("{:>6} {:^17}", "Size", "Modified"),
                        Constraint::Length(24),
                    ),
                ],
                rows: entry_rows,
                render_row: Some(cell_row_renderer()),
                empty_message: Line::from(empty_msg),
                on_select: Handler::from(move |index| {
                    select_row(index);
                }),
                on_extend: Handler::from(move |index| {
                    extend_selection(index);
                }),
                on_scroll: Handler::from(move |delta| {
                    scroll_active(delta);
                }),
            )
            // Status bar or input component depending on mode. Search and
            // command entry use SearchInput, which owns its exclusive input
            // layer; the activate key matches the key that entered the mode.
            // The save prompt is a dedicated focused component (issue #2).
            if let SessionMode::SaveSession { .. } = &mode {
                SaveInput()
            } else if let SessionMode::Search { query } = &mode {
                SearchInput(
                    value: query.clone(),
                    placeholder: "Search entries...".to_string(),
                    is_editing: true,
                    activate_key: KeyCode::Char('/'),
                    on_change: Handler::from(move |val: String| {
                        set_mode_buffer(val);
                    }),
                    on_submit: Handler::from(move |val: String| -> bool {
                        submit_search(val)
                    }),
                    clear_on_escape: true,
                    on_clear: Handler::from(move |_: ()| {
                        set_active_mode(SessionMode::Normal);
                    }),
                )
            } else if let SessionMode::Command { input } = &mode {
                SearchInput(
                    value: input.clone(),
                    placeholder: COMMAND_PLACEHOLDER.to_string(),
                    is_editing: true,
                    activate_key: KeyCode::Char(':'),
                    on_change: Handler::from(move |val: String| {
                        set_mode_buffer(val);
                    }),
                    on_submit: Handler::from(move |val: String| -> bool {
                        submit_command(val)
                    }),
                    clear_on_escape: true,
                    on_clear: Handler::from(move |_: ()| {
                        set_active_mode(SessionMode::Normal);
                    }),
                )
            } else {
                StatusBar(line: status_bar_line, right: Some(filter_line))
            }
            // Help bar: only rendered when toggled on (`?`), so the main
            // view area keeps the rows by default.
            if show_help {
                HelpBar(lines: help_bar_lines)
            }
        }
    )
}

/// The right-aligned filter indicator: the state-column glyph of every
/// shown filter state, in checkbox-panel order.
///
/// Hidden items have no state-column glyph; they are indicated by a dim
/// `.` while hidden entries are visible. The equal pair renders under its
/// single umbrella checkbox; the newer and orphan sides render under their
/// own checkboxes, reusing [`DirEntryStatus::symbol`] and the themed
/// status colors so the indicator and the table column never disagree.
fn filter_symbols(
    display: &DisplayFilters,
    theme: &CocomoTheme,
) -> Line<'static> {
    let mask = display.show_statuses;
    let mut spans: Vec<Span<'static>> = Vec::new();
    if display.show_hidden {
        spans.push(Span::styled(".", theme.dim));
    }
    let equal = StatusFilter::Equal.is_shown(mask);
    let states: [(DirEntryStatus, bool); 7] = [
        (DirEntryStatus::Same, equal),
        (DirEntryStatus::Equal, equal),
        (
            DirEntryStatus::LeftNewer,
            StatusFilter::LeftNewer.is_shown(mask),
        ),
        (
            DirEntryStatus::RightNewer,
            StatusFilter::RightNewer.is_shown(mask),
        ),
        (
            DirEntryStatus::LeftOrphan,
            StatusFilter::LeftOnly.is_shown(mask),
        ),
        (
            DirEntryStatus::RightOrphan,
            StatusFilter::RightOnly.is_shown(mask),
        ),
        (
            DirEntryStatus::Unresolvable,
            StatusFilter::Different.is_shown(mask),
        ),
    ];
    for (state, shown) in states {
        if shown {
            let (glyph, _) = state.symbol();
            spans.push(Span::styled(
                glyph.to_string(),
                theme.status_style(state),
            ));
        }
    }
    Line::from(spans)
}
