// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Export-patch modal: the `p` entry point for unified diff files
//! (Phase 1 of issue #94).
//!
//! The modal edits an [`ExportPatchDraft`] held by the active session: a
//! single destination path. `Enter` generates a unified diff of the
//! session's retained comparison sources and writes it to the destination;
//! an empty destination keeps the modal open with a validation message,
//! and an I/O failure surfaces in the `AlertModal` while the draft stays
//! editable.
//!
//! Like `ReportModal` the component lives in the App shell and reads the
//! active session. Its handler runs in the modal's exclusive input layer
//! with `EventPriority::High`; it owns `Enter` and `Esc` and reports
//! everything else as unbound so the focused `Input` child still gets it.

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
    controller::dispatch_export_patch_key,
    state::{APP_STATE, ExportPatchDraft, SessionMode},
};

/// Export-patch modal rendered above the active session.
#[component]
pub(super) fn ExportPatchModal(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // Resolve the draft from the active session; cloning it keeps the read
    // guard from living into the render below.
    let draft: Option<ExportPatchDraft> =
        app_handle.read().active().and_then(|s| match &s.ui.mode {
            SessionMode::ExportPatch { draft } => Some(*draft.clone()),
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

            // The modal owns `Enter` and `Esc` (via the keymap and the
            // dynamic rule in `keys`); an unowned key stays unclaimed here
            // so the destination `Input` in the same layer still gets it.
            if dispatch_export_patch_key(key) {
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

    let input = tui_input::Input::new(draft.destination.clone())
        .with_cursor(draft.cursor);
    let error_line = draft.error.as_ref().map(|e| {
        Line::from(Span::styled(
            e.clone(),
            Style::new()
                .fg(theme.status.different)
                .add_modifier(Modifier::BOLD),
        ))
    });
    // Two border rows plus the padding, the label, and the input.
    let height = 6 + u16::from(error_line.is_some());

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
                top_title: Line::from(" Export patch ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&[
                    ("Enter", "export"),
                    ("Esc", "cancel"),
                ])
                .style(theme.dim)
                .centered(),
                padding: Padding::uniform(1),
            ) {
                Text(text: Line::from("Destination"))
                Input(input: input, placeholder: "patch.diff".to_string())
                if let Some(line) = error_line {
                    Text(text: line)
                }
            }
        }
    )
    .into_any()
}
