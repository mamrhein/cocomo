// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Content-edit confirmation modal: the approval step of the text-view
//! content operations (issue #114).
//!
//! Once a content command has staged its rewrite, the session enters
//! [`SessionMode::TextConfirm`]; this component turns that mode into a
//! confirmation dialog showing the staged [`TextContentEdit::summary`]
//! and the target file the approval would write. `y`/`Enter` run the
//! write-back through the controller, `n`/`Esc` discard the staged edit
//! and leave the view untouched.
//!
//! Like `SyncConfirmModal` the component lives in the App shell and reads
//! the active session, so one implementation serves every text tab. It
//! owns an exclusive input layer while open: its handler runs in that
//! layer with `EventPriority::High` and owns `y`/`Enter`/`n`/`Esc` (the
//! `KeyScope::TextConfirm` bindings), keeping the shell and the diff view
//! from reacting behind the modal.

use ratatui_kit::{
    crossterm::event::{Event, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        text::{Line, Text as RataText},
        widgets::Padding,
    },
};

use super::{frame::hint_line, theme::CocomoTheme};
use crate::{
    controller::dispatch_text_confirm_key,
    state::{APP_STATE, SessionMode},
};

/// Content-edit confirmation modal rendered above the active session.
#[component]
pub(super) fn TextConfirmModal(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // Resolve the staged edit from the active session; the modal only
    // opens while an edit awaits approval. The first line names the
    // operation; the second names the file the approval would rewrite.
    let content = app_handle
        .read()
        .active()
        .filter(|s| matches!(s.ui.mode, SessionMode::TextConfirm))
        .and_then(|s| {
            let text = s.text()?;
            let edit = text.pending_text_op.as_ref()?;
            let mut lines = vec![Line::from(edit.summary())];
            for (side, endpoint) in
                [(true, &s.core.left), (false, &s.core.right)]
            {
                let rewritten = (side && edit.left.is_some())
                    || (!side && edit.right.is_some());
                if rewritten {
                    lines.push(Line::from(format!(
                        "write {}",
                        endpoint.path().display()
                    )));
                }
            }
            Some(lines)
        });
    let open = content.is_some();

    // All hooks must run on every frame, open or not, so the layer is
    // minted unconditionally and simply inactive while `open` is false.
    let layer = hooks.use_input_layer(open, true);
    hooks.use_event_handler(
        EventScope::Layer(layer),
        EventPriority::High,
        move |event| {
            // The modal owns `y`/`Enter`/`n`/`Esc` (via the keymap);
            // every other key stays unclaimed.
            let Event::Key(key) = event else {
                return EventResult::Ignored;
            };
            if key.kind != KeyEventKind::Press {
                return EventResult::Ignored;
            }
            if dispatch_text_confirm_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some(content) = content else {
        // Closed: a zero-sized `Modal` instead of a `Fragment` whose
        // default `Fill(1)` height would steal the main view's rows.
        return element!(Modal(open: false)).into_any();
    };

    // Two border rows plus the padding around the edit summary.
    let height = content.len() as u16 + 4;

    element!(
        Modal(
            open: true,
            // Reuse this component's layer instead of letting `Modal`
            // mint its own, which would deafen the handler above.
            layer: Some(layer),
            // Wide enough for the summary and a typical file path.
            width: Constraint::Percentage(60),
            height: Constraint::Length(height),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(" Edit ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&[
                    ("y/Enter", "confirm"),
                    ("n/Esc", "cancel"),
                ])
                .style(theme.dim)
                .centered(),
                padding: Padding::uniform(1),
            ) {
                Text(text: RataText::from(content))
            }
        }
    )
    .into_any()
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{
        Grammar, LocalEndpoints, TextCompareSettings, TextContentEdit, TextOp,
        TextSide, compare_texts,
    };
    use ratatui_kit::test_util::render_frames;

    use super::*;
    use crate::{
        state::{AppState, SessionView, TextSource},
        ui::theme::cocomo_palette,
    };

    /// A text session with the given staged edit awaiting approval.
    fn app_with_edit(edit: TextContentEdit) -> AppState {
        let local = LocalEndpoints::new();
        let left = "alpha\nbeta\n";
        let right = "alpha\ngamma\n";
        let diff = compare_texts(left, right, &TextCompareSettings::new());
        let mut session = SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/a.txt"),
            diff,
            Grammar::plain_text(),
            TextSource {
                left: left.into(),
                right: right.into(),
                rules: Default::default(),
            },
        );
        let text = session.text_mut().unwrap();
        text.pending_text_op = Some(edit);
        session.ui.mode = SessionMode::TextConfirm;
        let mut app = AppState::new();
        app.add_session(session);
        app
    }

    /// The whole screen as text, row by row, for substring assertions.
    fn render(app: AppState) -> String {
        APP_STATE.set(app);
        let buf = render_frames(
            element!(PaletteProvider(palette: cocomo_palette()) {
                TextConfirmModal()
            }),
            70,
            9,
            1,
        );
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| {
                        buf[(x, y)].symbol().chars().next().unwrap_or(' ')
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn edit(op: TextOp, side: TextSide) -> TextContentEdit {
        // The rewrite mirrors what `apply_text_op` produces for the op:
        // Delete rewrites the source side only, Copy the target side,
        // Move both.
        let (left, right) = match op {
            TextOp::Delete => (
                (side == TextSide::Left).then(|| "x".to_string()),
                (side == TextSide::Right).then(|| "y".to_string()),
            ),
            TextOp::Copy => (
                (side == TextSide::Right).then(|| "x".to_string()),
                (side == TextSide::Left).then(|| "y".to_string()),
            ),
            TextOp::Move => (Some("x".to_string()), Some("y".to_string())),
        };
        TextContentEdit {
            op,
            side,
            line_count: 2,
            left,
            right,
        }
    }

    #[test]
    fn modal_shows_the_edit_and_its_targets() {
        let screen = render(app_with_edit(edit(TextOp::Move, TextSide::Left)));
        assert!(screen.contains("Edit"), "got:\n{screen}");
        assert!(
            screen.contains("Move 2 lines left \u{2192} right."),
            "got:\n{screen}"
        );
        assert!(screen.contains("write /left/a.txt"), "got:\n{screen}");
        assert!(screen.contains("write /right/a.txt"), "got:\n{screen}");
        assert!(screen.contains("y/Enter confirm"), "got:\n{screen}");
    }

    #[test]
    fn delete_only_names_its_own_side() {
        let screen =
            render(app_with_edit(edit(TextOp::Delete, TextSide::Right)));
        assert!(
            screen.contains("Delete 2 lines from the right file."),
            "got:\n{screen}"
        );
        assert!(screen.contains("write /right/a.txt"), "got:\n{screen}");
        assert!(!screen.contains("write /left"), "got:\n{screen}");
    }

    #[test]
    fn modal_is_closed_without_the_mode() {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        app.add_session(SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        ));
        let screen = render(app);
        // A closed `Modal` renders nothing; no hint of a prompt leaks
        // out.
        assert!(!screen.contains("y/Enter"), "got:\n{screen}");
    }
}
