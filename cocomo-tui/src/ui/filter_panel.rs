// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Filter panel modal: the `f` entry point for all view filters.
//!
//! The panel edits a [`FilterDraft`] held by the active session. On a
//! folder session that is five field sections above the "Show items:"
//! checkbox list (hidden and system, same/equal, different with its
//! newer-side subs, orphan with its side subs): the filter token field,
//! the file-type cycle (`Space`/arrows step `all` → `files` → `dirs` →
//! `symlinks`), the size range text (`min..max`, parsed through
//! [`FilterDef::parse_sizes`](crate::state::FilterDef::parse_sizes)), the
//! date range text (`after..before`, parsed through
//! [`FilterDef::parse_dates`](crate::state::FilterDef::parse_dates)) and
//! the content regex; each text field shows its editable `Input` buffer
//! while focused and its value (or a dim placeholder) otherwise. On a
//! text session the field sections are dropped — a name filter has no
//! meaning over diff rows — and the checkbox list becomes "Show chunks:"
//! with one row per chunk group.
//! The token field holds a whitespace-separated token list following the
//! library's grammar: bare tokens are case-sensitive globs (so the
//! pre-token-filter behaviour of a case-insensitive regex now needs the
//! `re:` prefix), `name:` takes an exact name, and a `!` prefix excludes
//! instead of includes. `Tab` cycles which section owns the keys, which
//! on a text session leaves the list focused; while a field has focus its
//! label carries the `>` pointer, while the checkbox list has focus the
//! pointer marks the selected row. `Space` toggles that checkbox,
//! `j`/`k` move the row cursor (the panel's key handling lives in
//! [`crate::keys`]). `Enter` applies the draft to the session and closes
//! the panel; an invalid token, size, date, or regex keeps it open and
//! shows the validation message instead.
//!
//! Like `TransferDialog` the component lives in the App shell and reads
//! the active session, so one implementation serves every tab of either
//! session kind. It owns an exclusive input layer while open and registers
//! its handler in that layer with `EventPriority::High`, so the panel sees
//! its keys before the child widgets; the children that need keys are the
//! text fields' `Input`s (rendering the buffer and cursor), and unowned
//! keys are reported as unclaimed so they still get them through the
//! shared layer.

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

use super::{frame::hint_line, theme::CocomoTheme};
use crate::{
    controller::dispatch_filter_panel_key,
    state::{
        APP_STATE, FilterDraft, FilterFocus, FilterRow, SessionMode,
        file_type_name,
    },
};

/// Filter panel modal rendered above the active session.
#[component]
pub(super) fn FilterPanel(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // Resolve the draft from the active session; cloning it keeps the read
    // guard from living into the render below. The session kind picks the
    // panel variant: a text session edits the chunk show-mask over the
    // `TEXT_ROWS` set, a folder session the name pattern and the status
    // checkboxes.
    let panel: Option<(FilterDraft, bool)> =
        app_handle.read().active().and_then(|s| match &s.ui.mode {
            SessionMode::FilterPanel { draft } => {
                Some((*draft.clone(), s.content.is_text()))
            }
            _ => None,
        });
    let open = panel.is_some();

    // All hooks must run on every frame, open or not, so the layer and the
    // handler are minted unconditionally.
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

            // The panel owns its keys (via the keymap and the focused
            // section); an unowned key stays unclaimed here so the child
            // widget in the same layer still gets it.
            if dispatch_filter_panel_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some((draft, text)) = panel else {
        // A childless `Fragment` has a transparent layout and falls back to
        // the default `Fill(1)` height, which would steal the main view's
        // rows in the App shell's vertical flex. A closed `Modal` is
        // zero-sized instead (as in `TransferDialog`).
        return element!(Modal(open: false)).into_any();
    };

    // Flatten the draft into render values. The text variant drops the
    // field sections: name filters have no meaning over diff rows.
    let (pattern_input, size_input, date_input, content_input) = if text {
        (None, None, None, None)
    } else {
        (
            Some(
                tui_input::Input::new(draft.pattern.clone())
                    .with_cursor(draft.cursor),
            ),
            Some(
                tui_input::Input::new(draft.size.clone())
                    .with_cursor(draft.size_cursor),
            ),
            Some(
                tui_input::Input::new(draft.date.clone())
                    .with_cursor(draft.date_cursor),
            ),
            Some(
                tui_input::Input::new(draft.content.clone())
                    .with_cursor(draft.content_cursor),
            ),
        )
    };
    let rows = checkbox_rows(
        &draft,
        text,
        draft.focus == FilterFocus::Checks,
        &theme,
    );
    let error_line = draft.error.as_ref().map(|e| {
        Line::from(Span::styled(
            e.clone(),
            Style::new()
                .fg(theme.status.different)
                .add_modifier(Modifier::BOLD),
        ))
    });
    // Without field sections there is no second section to switch to,
    // so the `Tab` hint would advertise a no-op.
    let hints: Vec<(&'static str, &'static str)> = if text {
        vec![("Space", "toggle"), ("Enter", "apply"), ("Esc", "cancel")]
    } else {
        vec![
            ("Tab", "focus"),
            ("Space", "toggle"),
            ("Enter", "apply"),
            ("Esc", "cancel"),
        ]
    };
    // Two border rows plus the padding, the section header and a blank,
    // plus the checkbox rows; the folder variant adds the five field
    // sections above the list: token label and input, the file-type row,
    // the size, date and content label-and-input pairs, and a blank.
    let height = (if text { 6 } else { 16 })
        + rows.len() as u16
        + u16::from(error_line.is_some());

    element!(
        Modal(
            open: true,
            // Reuse this component's layer instead of letting `Modal` mint
            // its own, which would deafen the handler above.
            layer: Some(layer),
            width: Constraint::Length(60),
            height: Constraint::Length(height),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(" Filter ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&hints)
                    .style(theme.dim)
                    .centered(),
                padding: Padding::uniform(1),
            ) {
                if let Some(input) = pattern_input {
                    Text(text: focus_line(
                        "Filter tokens:",
                        draft.focus == FilterFocus::Pattern,
                        &theme,
                    ))
                    Input(
                        input: input,
                        placeholder:
                            "e.g. *.rs re:log !vendor/*".to_string(),
                        hide_cursor: draft.focus != FilterFocus::Pattern,
                    )
                    Text(text: file_type_line(
                        draft.focus == FilterFocus::FileType,
                        file_type_name(draft.file_type),
                        &theme,
                    ))
                    Text(text: focus_line(
                        "Size (min..max):",
                        draft.focus == FilterFocus::Size,
                        &theme,
                    ))
                    Input(
                        input: size_input.expect("folder variant"),
                        placeholder: "e.g. 10k..500k".to_string(),
                        hide_cursor: draft.focus != FilterFocus::Size,
                    )
                    Text(text: focus_line(
                        "Date (after..before):",
                        draft.focus == FilterFocus::Date,
                        &theme,
                    ))
                    Input(
                        input: date_input.expect("folder variant"),
                        placeholder: "e.g. 2026-01-01..".to_string(),
                        hide_cursor: draft.focus != FilterFocus::Date,
                    )
                    Text(text: focus_line(
                        "Content regex:",
                        draft.focus == FilterFocus::Content,
                        &theme,
                    ))
                    Input(
                        input: content_input.expect("folder variant"),
                        placeholder: "e.g. TODO".to_string(),
                        hide_cursor: draft.focus != FilterFocus::Content,
                    )
                    // Blank between the field sections and the checkbox
                    // section; the text variant starts with the section,
                    // so it needs none.
                    Text(text: Line::from(""))
                }
                Text(text: Line::from(Span::styled(
                    if text { "Show chunks:" } else { "Show items:" },
                    theme.dim,
                )))
                Text(text: Line::from(""))
                for (index, line) in rows.into_iter().enumerate() {
                    Text(key: index, text: line)
                }
                if let Some(line) = error_line {
                    Text(text: line)
                }
            }
        }
    )
    .into_any()
}

/// The panel's checkbox rows in display order.
///
/// `text` selects the row set: the folder statuses (with a blank separator
/// after the hidden toggle) or the text view's chunk groups. Checkbox rows
/// lead with the focus pointer (only while the section has focus and the
/// row is selected), sub-checkboxes are indented under their umbrella, and
/// the `[x]`/`[ ]` box reads the draft directly — the draft is the single
/// source of truth for the check state.
fn checkbox_rows(
    draft: &FilterDraft,
    text: bool,
    active: bool,
    theme: &CocomoTheme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for row in FilterRow::rows(text) {
        lines.push(checkbox_line(*row, draft, text, active, theme));
        if *row == FilterRow::System {
            // Separator between the display toggles and the status groups.
            lines.push(Line::from(""));
        }
    }
    lines
}

/// Render one checkbox line: pointer, indentation, box and label.
fn checkbox_line(
    row: FilterRow,
    draft: &FilterDraft,
    text: bool,
    active: bool,
    theme: &CocomoTheme,
) -> Line<'static> {
    let selected = active && FilterRow::rows(text)[draft.selected] == row;
    let indent = if row.is_child() { "    " } else { "" };
    let checked = draft.row_shown(row);
    Line::from(vec![
        focus_marker(selected, theme),
        Span::raw(indent),
        Span::styled(
            if checked { "[x] " } else { "[ ] " },
            if checked { theme.title } else { theme.dim },
        ),
        Span::raw(row.label()),
    ])
}

/// The file-type cycle row: pointer, label and current value.
///
/// Unlike the text fields the row owns no `Input` — `Space` and the arrow
/// keys cycle the value (see [`crate::keys`]) — so it renders the current
/// [`FileTypeFilter`](cocomo_lib::filter::FileTypeFilter) name inline.
fn file_type_line(
    focused: bool,
    value: &'static str,
    theme: &CocomoTheme,
) -> Line<'static> {
    Line::from(vec![
        focus_marker(focused, theme),
        Span::raw("File type: "),
        Span::styled(
            value,
            if focused {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            },
        ),
    ])
}

/// A section label with a `>` pointer while the section has focus.
///
/// Shared with the new-comparison prompt (`ui::new_session`), which marks
/// its focused endpoint buffer the same way.
pub(super) fn focus_line(
    label: &'static str,
    focused: bool,
    theme: &CocomoTheme,
) -> Line<'static> {
    Line::from(vec![focus_marker(focused, theme), Span::raw(label)])
}

/// The focus pointer span: a bold `>` on focused sections, a blank pad
/// otherwise so the labels stay aligned.
pub(super) fn focus_marker(
    focused: bool,
    theme: &CocomoTheme,
) -> Span<'static> {
    if focused {
        Span::styled("> ", theme.title)
    } else {
        Span::styled("  ", theme.dim)
    }
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{DirEntryStatus, Grammar, LocalEndpoints, TextDiff};
    use ratatui_kit::{ratatui::buffer::Buffer, test_util::render_frames};

    use super::*;
    use crate::{
        state::{AppState, ChunkStatus, SessionView, TextSource},
        ui::theme::cocomo_palette,
    };

    /// A dir session whose only content is the given open filter panel.
    fn app_with_draft(draft: FilterDraft) -> AppState {
        let local = LocalEndpoints::new();
        let mut session = SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        );
        session.ui.mode = SessionMode::FilterPanel {
            draft: Box::new(draft),
        };
        let mut app = AppState::new();
        app.add_session(session);
        app
    }

    /// A text session whose only content is the given open filter panel.
    fn app_with_text_draft(draft: FilterDraft) -> AppState {
        let local = LocalEndpoints::new();
        let mut session = SessionView::new_text_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            TextDiff::default(),
            Grammar::plain_text(),
            TextSource::default(),
        );
        session.ui.mode = SessionMode::FilterPanel {
            draft: Box::new(draft),
        };
        let mut app = AppState::new();
        app.add_session(session);
        app
    }

    /// Render the open panel into a buffer sized to its fixed layout.
    fn render(draft: FilterDraft) -> Buffer {
        // The folder variant is taller than the 20-row text default: five
        // field sections above nine checkbox rows and a separator.
        render_in(app_with_draft(draft), 30)
    }

    /// Render the text variant of the open panel.
    fn render_text(draft: FilterDraft) -> Buffer {
        render_in(app_with_text_draft(draft), 20)
    }

    fn render_in(app: AppState, height: u16) -> Buffer {
        APP_STATE.set(app);
        render_frames(
            element!(PaletteProvider(palette: cocomo_palette()) {
                FilterPanel()
            }),
            60,
            height,
            1,
        )
    }

    /// First content column inside the panel (border plus padding).
    const X: u16 = 2;
    /// First content row inside the folder panel (centred border plus
    /// padding).
    const Y0: u16 = 4;

    #[test]
    fn checkbox_rows_show_the_draft_state_and_cursor() {
        let draft = FilterDraft {
            focus: FilterFocus::Checks,
            show_hidden: false,
            statuses: DirEntryStatus::all() - DirEntryStatus::EQUAL,
            selected: 3,
            ..FilterDraft::default()
        };
        let buf = render(draft);

        // The five field sections take ten rows, then a blank, the section
        // header and its blank; `selected` 3 addresses the "different"
        // row after the hidden, system and separator rows.
        let hidden_y = Y0 + 12;
        let system_y = hidden_y + 1;
        let different_y = hidden_y + 4;
        assert_eq!(buf[(X, different_y)].symbol(), ">");
        // Unselected rows pad instead.
        assert_eq!(buf[(X, hidden_y)].symbol(), " ");
        // The hidden checkbox is unchecked, the system and different ones
        // checked.
        assert_eq!(buf[(X + 2, hidden_y)].symbol(), "[");
        assert_eq!(buf[(X + 3, hidden_y)].symbol(), " ");
        assert_eq!(buf[(X + 3, system_y)].symbol(), "x");
        assert_eq!(buf[(X + 3, different_y)].symbol(), "x");
        // A blank separator row sits between the system toggle and the
        // status groups.
        assert_eq!(buf[(X + 2, hidden_y + 2)].symbol(), " ");
        // The sub-checkboxes are indented under their umbrellas.
        let left_newer_y = hidden_y + 5;
        assert_eq!(buf[(X + 6, left_newer_y)].symbol(), "[");
        assert_eq!(buf[(X + 7, left_newer_y)].symbol(), "x");
    }

    #[test]
    fn pattern_focus_hides_the_row_pointer() {
        let draft = FilterDraft {
            focus: FilterFocus::Pattern,
            ..FilterDraft::default()
        };
        let buf = render(draft);
        // The pattern label carries the pointer instead of any row.
        assert_eq!(buf[(X, Y0)].symbol(), ">");
        let hidden_y = Y0 + 12;
        assert_eq!(buf[(X, hidden_y)].symbol(), " ");
        assert_eq!(buf[(X, hidden_y + 4)].symbol(), " ");
    }

    #[test]
    fn text_variant_lists_the_chunk_rows_without_a_pattern() {
        let draft = FilterDraft {
            focus: FilterFocus::Checks,
            chunks: ChunkStatus::ALL - ChunkStatus::EQUAL,
            selected: 1,
            ..FilterDraft::default()
        };
        let buf = render_text(draft);

        // The modal is exactly as tall as its rows: four checkboxes plus
        // the border, padding, header and blank, centred in the 20-row
        // buffer.
        let height = 6 + u16::try_from(FilterRow::TEXT_ROWS.len()).unwrap();
        let top = (20 - height) / 2;
        assert_eq!(buf[(0, top - 1)].symbol(), " ");
        assert_ne!(buf[(0, top)].symbol(), " ");
        assert_ne!(buf[(0, top + height - 1)].symbol(), " ");
        assert_eq!(buf[(0, top + height)].symbol(), " ");

        // The text variant drops the pattern label and field: the section
        // header is the first content row.
        let y0 = top + 2;
        assert_eq!(buf[(X, y0)].symbol(), "S");
        // Four chunk rows follow the header and its blank, starting with
        // the unchecked "identical lines" group.
        let chunks_y = y0 + 2;
        assert_eq!(buf[(X + 2, chunks_y)].symbol(), "[");
        assert_eq!(buf[(X + 3, chunks_y)].symbol(), " ");
        assert_eq!(buf[(X + 3, chunks_y + 1)].symbol(), "x");
        // The pointer marks the selected chunk row, here the second one.
        assert_eq!(buf[(X, chunks_y)].symbol(), " ");
        assert_eq!(buf[(X, chunks_y + 1)].symbol(), ">");
        // The folder-only rows have no place in the text variant.
        let text = (y0..chunks_y + 4)
            .flat_map(|y| (X..X + 40).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_string())
            .collect::<String>();
        assert!(!text.contains("hidden"));
        assert!(!text.contains("orphan"));
    }
}
