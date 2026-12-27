// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Apply-patch modal: the `P` entry point for patching a session side
//! with a unified diff file (Phase 2 of issue #94).
//!
//! The modal edits an [`ApplyPatchDraft`] held by the active session: the
//! patch file path and the side of the comparison to patch. `Enter` reads
//! the patch and applies it to the chosen side's local file; an empty path
//! keeps the modal open with a validation message, and a parse, hunk or
//! I/O failure surfaces in the `AlertModal` while the session keeps
//! showing the pre-patch comparison.
//!
//! Like `ExportPatchModal` the component lives in the App shell and reads
//! the active session. Its handler runs in the modal's exclusive input
//! layer with `EventPriority::High`; it owns `Enter`, `Esc`, `Tab` and the
//! side-selector arrows and reports everything else as unbound so the
//! focused `Input` child still gets it.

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
    controller::{dispatch_apply_patch_key, select_patch_side},
    state::{APP_STATE, ApplyPatchDraft, SessionMode, TextSide},
};

/// Apply-patch modal rendered above the active session.
#[component]
pub(super) fn ApplyPatchModal(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // Resolve the draft from the active session; cloning it keeps the read
    // guard from living into the render below.
    let draft: Option<ApplyPatchDraft> =
        app_handle.read().active().and_then(|s| match &s.ui.mode {
            SessionMode::ApplyPatch { draft } => Some(*draft.clone()),
            _ => None,
        });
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

            // The modal owns `Enter`, `Esc`, `Tab` and the selector
            // arrows (via the keymap and the dynamic rules in `keys`); an
            // unowned key stays unclaimed here so the path `Input` in the
            // same layer still gets it.
            if dispatch_apply_patch_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some(draft) = draft else {
        // A closed `Modal` is zero-sized, unlike a childless `Fragment`
        // (see `ReportModal` for why that matters in the App shell).
        return element!(Modal(open: false)).into_any();
    };

    // Flatten the draft into render values.
    let side_label = focus_line("Apply to", !draft.focus_path, &theme);
    let path_label = focus_line("Patch file", draft.focus_path, &theme);
    let input = tui_input::Input::new(draft.patch_path.clone())
        .with_cursor(draft.cursor);
    let error_line = draft.error.as_ref().map(|e| {
        Line::from(Span::styled(
            e.clone(),
            Style::new()
                .fg(theme.status.different)
                .add_modifier(Modifier::BOLD),
        ))
    });
    // Two border rows plus the padding, the two labels, the framed side
    // list (two rows plus its border), and the input.
    let height = 10 + u16::from(error_line.is_some());

    element!(
        Modal(
            open: true,
            // Reuse this component's layer; see `FilterPanel`.
            layer: Some(layer),
            width: Constraint::Length(60),
            height: Constraint::Length(height),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(" Apply patch ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&[
                    ("Tab", "focus"),
                    ("Up/Down", "side"),
                    ("Enter", "apply"),
                    ("Esc", "cancel"),
                ])
                .style(theme.dim)
                .centered(),
                padding: Padding::uniform(1),
            ) {
                Text(text: side_label)
                Select<String>(
                    items: vec!["left".to_string(), "right".to_string()],
                    on_select: Handler::from(move |label: String| {
                        select_patch_side(match label.as_str() {
                            "left" => TextSide::Left,
                            _ => TextSide::Right,
                        });
                    }),
                    active: !draft.focus_path,
                    default_index: Some(match draft.side {
                        TextSide::Left => 0,
                        TextSide::Right => 1,
                    }),
                    height: Constraint::Length(2),
                )
                Text(text: path_label)
                Input(
                    input: input,
                    placeholder: "changes.patch".to_string(),
                    hide_cursor: !draft.focus_path,
                )
                if let Some(line) = error_line {
                    Text(text: line)
                }
            }
        }
    )
    .into_any()
}

/// A section label with a `>` pointer while the section has focus.
fn focus_line(
    label: &'static str,
    focused: bool,
    theme: &CocomoTheme,
) -> Line<'static> {
    let marker = if focused {
        Span::styled("> ", theme.title)
    } else {
        Span::styled("  ", theme.dim)
    };
    Line::from(vec![marker, Span::raw(label)])
}
