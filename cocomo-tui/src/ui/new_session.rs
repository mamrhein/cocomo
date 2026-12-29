// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! New-comparison prompt: the `n` entry point and Session menu item for
//! creating a session.
//!
//! The prompt edits the app-level
//! [`NewSessionDraft`](crate::state::NewSessionDraft): a left and a right
//! path or URL, each followed by the profile picker that side
//! authenticates with. `Tab` cycles which row owns the keys (its label
//! carries the `>` pointer, as in the filter panel), the arrow keys cycle
//! the focused picker (`Auto` and the stored ids), `Enter` submits, and
//! `Esc` closes. Unlike the save-name prompt this one lives at app level,
//! so it works on the welcome screen, where no session could carry it.
//!
//! The component is only mounted while the draft is open, so its exclusive
//! input layer is open from the first frame and the prompt is focused and
//! editable right away, mirroring
//! [`SaveInput`](super::save_input::SaveInput).
//! All keys are forwarded to [`controller::dispatch_new_session_key`],
//! which edits the focused buffer, cycles the focused picker, cancels on
//! `Esc`, switches focus on `Tab`, and submits on `Enter`.
//!
//! The child `Input`s are render-only (controlled `tui_input` displays);
//! the handler above owns the keys, mirroring the `FilterPanel` idiom.

use ratatui_kit::{
    crossterm::event::{Event, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        text::{Line, Span},
        widgets::Padding,
    },
};

use super::{
    filter_panel::{focus_line, focus_marker},
    frame::hint_line,
    theme::CocomoTheme,
};
use crate::{
    controller::dispatch_new_session_key,
    state::{APP_STATE, NewSessionFocus},
};

/// Fixed modal height: two border rows, the padding, and the seven
/// content rows (left label, left input, left picker, blank, right
/// label, right input, right picker).
const MODAL_HEIGHT: u16 = 11;

/// New-comparison prompt rendered above the active view.
#[component]
pub(super) fn NewSessionModal(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // Resolve the draft from the app-level state; cloning it keeps the
    // read guard from living into the render below. The component is only
    // mounted while the draft is open, so the layer is open from the very
    // first frame.
    let draft = app_handle.read().new_session.clone();
    let open = draft.is_some();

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

            // The prompt owns its keys; anything it does not claim (e.g.
            // mouse events are filtered out above) falls through.
            if dispatch_new_session_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some(draft) = draft else {
        // Closed: a zero-sized `Modal` instead of a `Fragment` whose default
        // `Fill(1)` height would steal the main view's rows (as in
        // `SessionBrowser`). Returning early also unmounts the inputs, so
        // every open starts with empty buffers.
        return element!(Modal(open: false)).into_any();
    };

    // The focused row's label carries the `>` pointer; only the focused
    // buffer shows its cursor.
    let left_label =
        focus_line("Left:", draft.focus == NewSessionFocus::Left, &theme);
    let right_label =
        focus_line("Right:", draft.focus == NewSessionFocus::Right, &theme);
    let left_picker = picker_line(
        "Profile: ",
        draft.left_profile.as_deref(),
        draft.focus == NewSessionFocus::LeftProfile,
        &theme,
    );
    let right_picker = picker_line(
        "Profile: ",
        draft.right_profile.as_deref(),
        draft.focus == NewSessionFocus::RightProfile,
        &theme,
    );
    let left_input = tui_input::Input::new(draft.left.clone())
        .with_cursor(draft.left_cursor);
    let right_input = tui_input::Input::new(draft.right.clone())
        .with_cursor(draft.right_cursor);

    element!(
        Modal(
            open: true,
            // Reuse this component's layer; see `FilterPanel`.
            layer: Some(layer),
            width: Constraint::Length(60),
            height: Constraint::Length(MODAL_HEIGHT),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(" New comparison ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&[
                    ("Tab", "field"),
                    ("\u{2190}/\u{2192}", "profile"),
                    ("Enter", "open"),
                    ("Esc", "cancel"),
                ])
                .style(theme.dim)
                .centered(),
                padding: Padding::uniform(1),
            ) {
                Text(text: left_label)
                Input(
                    input: left_input,
                    placeholder: "Path or URL...".to_string(),
                    hide_cursor: draft.focus != NewSessionFocus::Left,
                )
                Text(text: left_picker)
                Text(text: Line::from(""))
                Text(text: right_label)
                Input(
                    input: right_input,
                    placeholder: "Path or URL...".to_string(),
                    hide_cursor: draft.focus != NewSessionFocus::Right,
                )
                Text(text: right_picker)
            }
        }
    )
    .into_any()
}

/// One profile-picker row: the focus pointer, a static label, and the
/// current choice — the stored id, or `Auto` (resolver auto-matching,
/// dimmed like the placeholder) when no profile is picked.
fn picker_line(
    label: &'static str,
    profile: Option<&str>,
    focused: bool,
    theme: &CocomoTheme,
) -> Line<'static> {
    let choice = match profile {
        Some(id) => Span::raw(id.to_string()),
        None => Span::styled("Auto", theme.dim),
    };
    Line::from(vec![focus_marker(focused, theme), Span::raw(label), choice])
}

#[cfg(test)]
mod tests {
    use ratatui_kit::{ratatui::buffer::Buffer, test_util::render_frames};

    use super::*;
    use crate::{
        state::{AppState, NewSessionDraft},
        ui::theme::cocomo_palette,
    };

    /// App state whose only content is the open prompt with the draft.
    fn app_with_draft(draft: NewSessionDraft) -> AppState {
        let mut app = AppState::new();
        app.new_session = Some(draft);
        app
    }

    /// Render the open prompt into a buffer sized to its fixed layout.
    fn render(draft: NewSessionDraft) -> Buffer {
        APP_STATE.set(app_with_draft(draft));
        render_frames(
            element!(PaletteProvider(palette: cocomo_palette()) {
                NewSessionModal()
            }),
            60,
            13,
            1,
        )
    }

    /// Flatten a rendered buffer to text, for `contains` assertions.
    fn buf_text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn prompt_shows_both_endpoint_fields_and_the_hints() {
        let draft = NewSessionDraft {
            left: "/left".into(),
            right: "/right".into(),
            ..Default::default()
        };
        let text = buf_text(&render(draft));
        assert!(text.contains("New comparison"), "title missing:\n{text}");
        assert!(text.contains("Left:"), "left label missing:\n{text}");
        assert!(text.contains("Right:"), "right label missing:\n{text}");
        assert!(text.contains("/left"), "left buffer missing:\n{text}");
        assert!(text.contains("/right"), "right buffer missing:\n{text}");
        // The bottom border carries the key hints.
        assert!(text.contains("Tab"), "focus hint missing:\n{text}");
        assert!(text.contains("Enter"), "open hint missing:\n{text}");
        assert!(text.contains("Esc"), "cancel hint missing:\n{text}");
    }

    #[test]
    fn empty_buffers_fall_back_to_the_placeholder() {
        let text = buf_text(&render(NewSessionDraft::default()));
        assert!(text.contains("Path or URL"), "placeholder missing:\n{text}");
    }

    #[test]
    fn the_focused_buffer_carries_the_pointer() {
        // The left buffer has focus by default: its label carries the `>`
        // pointer, the other rows pad instead.
        let text = buf_text(&render(NewSessionDraft::default()));
        assert!(text.contains("> Left:"), "left pointer missing:\n{text}");
        assert!(
            !text.contains("> Right:"),
            "right must not carry the pointer:\n{text}"
        );
        // Focus on the right buffer moves the pointer to its label.
        let draft = NewSessionDraft {
            focus: NewSessionFocus::Right,
            ..Default::default()
        };
        let text = buf_text(&render(draft));
        assert!(text.contains("> Right:"), "right pointer missing:\n{text}");
        assert!(
            !text.contains("> Left:"),
            "left must not carry the pointer:\n{text}"
        );
    }

    #[test]
    fn each_side_shows_a_profile_picker_defaulting_to_auto() {
        let text = buf_text(&render(NewSessionDraft::default()));
        // Both pickers render, one under each endpoint input, and an
        // unpicked side shows the `Auto` default.
        assert_eq!(
            text.matches("Profile:").count(),
            2,
            "one picker per side expected:\n{text}"
        );
        assert_eq!(
            text.matches("Profile: Auto").count(),
            2,
            "both pickers should read Auto:\n{text}"
        );
    }

    #[test]
    fn a_picked_profile_shows_its_id() {
        let draft = NewSessionDraft {
            left_profile: Some("alpha".into()),
            right_profile: Some("beta".into()),
            available_profiles: vec!["alpha".into(), "beta".into()],
            ..Default::default()
        };
        let text = buf_text(&render(draft));
        assert!(
            text.contains("Profile: alpha"),
            "left choice missing:\n{text}"
        );
        assert!(
            text.contains("Profile: beta"),
            "right choice missing:\n{text}"
        );
    }

    #[test]
    fn the_focused_picker_carries_the_pointer() {
        let draft = NewSessionDraft {
            focus: NewSessionFocus::RightProfile,
            ..Default::default()
        };
        let text = buf_text(&render(draft));
        assert!(
            text.contains("> Profile:"),
            "picker pointer missing:\n{text}"
        );
        assert!(
            !text.contains("> Left:") && !text.contains("> Right:"),
            "no other row may carry the pointer:\n{text}"
        );
    }

    #[test]
    fn the_hints_mention_the_profile_picker_keys() {
        let text = buf_text(&render(NewSessionDraft::default()));
        assert!(
            text.contains("\u{2190}/\u{2192}"),
            "picker cycling hint missing:\n{text}"
        );
    }
}
