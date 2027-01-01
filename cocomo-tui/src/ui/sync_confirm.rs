// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Sync approval modal: the confirmation step of the sync commands (the
//! File menu entries and `S`).
//!
//! Once the dry-run plan is ready, the controller puts the session into
//! [`SessionMode::SyncConfirm`]; this component turns that mode into a
//! confirmation dialog for the whole planned batch: `y`/`Enter` execute,
//! `n`/`Esc` reject. The [`change_summary`] of the planned items lists the
//! full change the approval would apply as grouped blocks (one summary
//! line per action with the affected paths indented below it);
//! rejecting discards the plan and leaves the comparison table
//! untouched.
//!
//! The modal grows with the plan up to 9/10 of the terminal height. A
//! longer plan clips its list into a `ScrollView` with a scrollbar; the
//! view scrolls natively (`j`/`k`, the arrow keys, `PageUp`/`PageDown`,
//! `Home`/`End` and the mouse wheel), so the modal itself claims only the
//! decision keys. The delete groups lead the list, so the irreversible
//! entries are visible on open without scrolling.
//!
//! Like `TransferDialog` the component lives in the App shell and reads the
//! active session, so one implementation serves every dir tab. It owns an
//! exclusive input layer while open: its handler runs in that layer with
//! `EventPriority::High` and owns `y`/`Enter`/`n`/`Esc` (the
//! `KeyScope::SyncConfirm` bindings), while every other key falls through
//! to the `ScrollView` child in the same layer. That exclusivity is what
//! keeps the table and the shell from reacting behind the modal.

use ratatui_kit::{
    crossterm::event::{Event, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        text::{Line, Text as RataText},
        widgets::Padding,
    },
};

use super::{
    frame::{MIN_CAPPED_ROWS, hint_line},
    summary::change_summary,
    theme::CocomoTheme,
};
use crate::{
    controller::dispatch_sync_confirm_key,
    state::{APP_STATE, SessionMode},
};

/// Sync approval modal rendered above the active session.
#[component]
pub(super) fn SyncConfirmModal(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();
    // Terminal height caps the modal at 9/10 of the screen; the hook
    // re-renders on resize and must stay above the early return below
    // (stable hook order).
    let (_term_cols, term_rows) = hooks.use_terminal_size();
    // Scroll position of the (possibly clipped) plan list. The `ScrollView`
    // drives it natively; the external handle is kept so the modal can
    // reset to the top whenever it opens.
    let scroll_state = hooks.use_state(ScrollViewState::default);
    let mut was_open = hooks.use_state(|| false);

    // Resolve the pending plan from the active session; the modal only
    // opens while a plan awaits approval. The first content line names the
    // operation and the number of transfers the approval would run; the
    // [`change_summary`] below it spells out the concrete changes.
    let content = app_handle
        .read()
        .active()
        .filter(|s| matches!(s.ui.mode, SessionMode::SyncConfirm))
        .and_then(|s| {
            let dir = s.dir()?;
            let result = dir.pending_sync.as_ref()?;
            let count = result.planned_count();
            let mut lines = vec![Line::from(format!(
                "{}: {} node{}.",
                dir.sync_operation.label(),
                count,
                if count > 1 { "s" } else { "" }
            ))];
            // Name clashes are excluded from the plan; show them here so
            // the approval covers what will *not* happen, too.
            for conflict in &result.conflicts {
                lines.push(Line::from(format!("skipped: {conflict}")));
            }
            lines.extend(change_summary(&result.planned, &theme));
            Some(lines)
        });
    let open = content.is_some();

    // Every open starts at the top of the plan list, where the deletes are.
    if open != was_open.get() {
        was_open.set(open);
        if open {
            scroll_state.write().scroll_to_top();
        }
    }

    // Two border rows plus the padding around the plan summary. The modal
    // shows the whole plan until it would reach 9/10 of the terminal
    // height; from there the list clips into the scroll view.
    let desired_height = content.as_ref().map_or(0, |c| c.len() as u16) + 4;
    // Only a realistically tall terminal is trusted for the cap. A zero
    // size means "unavailable" (offscreen tests, a closed stdout), and
    // offscreen renders may also see a leftover controlling-terminal size;
    // in both cases the `Modal` layout clamps an over-tall box at the
    // screen edge and the scroll view still drives the list — only the
    // 9/10 margin is skipped. Ignoring small sizes also keeps the
    // offscreen render tests deterministic regardless of the terminal the
    // test run happens to sit in.
    let max_height = if term_rows >= MIN_CAPPED_ROWS {
        (term_rows * 9 / 10).max(5)
    } else {
        u16::MAX
    };
    let clipped = desired_height > max_height;
    let height = desired_height.min(max_height);

    // All hooks must run on every frame, open or not, so the layer is
    // minted unconditionally and simply inactive while `open` is false.
    let layer = hooks.use_input_layer(open, true);
    hooks.use_event_handler(
        EventScope::Layer(layer),
        EventPriority::High,
        move |event| {
            // The modal owns `y`/`Enter`/`n`/`Esc` (via the keymap). Every
            // other event stays unclaimed here: the scroll keys and the
            // mouse wheel fall through to the active `ScrollView` child in
            // the same layer, which scrolls the clipped plan list.
            let Event::Key(key) = event else {
                return EventResult::Ignored;
            };
            if key.kind != KeyEventKind::Press {
                return EventResult::Ignored;
            }
            if dispatch_sync_confirm_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some(content) = content else {
        // Closed: a zero-sized `Modal` instead of a `Fragment` whose default
        // `Fill(1)` height would steal the main view's rows.
        return element!(Modal(open: false)).into_any();
    };

    // The plan list's real row count; the scroll content must declare it
    // for the `ScrollView` to measure an overflow (see the view below).
    let content_rows = content.len() as u16;

    let mut hints = vec![("y/Enter", "confirm"), ("n/Esc", "cancel")];
    if clipped {
        hints.push(("PgUp/PgDn", "scroll"));
    }

    element!(
        Modal(
            open: true,
            // Reuse this component's layer instead of letting `Modal` mint
            // its own, which would deafen the handler above.
            layer: Some(layer),
            // Wide enough for the summary's group lines and indented
            // paths.
            width: Constraint::Percentage(60),
            height: Constraint::Length(height),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(" Sync ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&hints)
                    .style(theme.dim)
                    .centered(),
                padding: Padding::uniform(1),
            ) {
                // The plan list fills the dialog. Its native scroll keys
                // are harmless while the plan fits; they only take effect
                // (and the scrollbar appears) once the list is clipped.
                ScrollView(
                    state: scroll_state,
                    height: Constraint::Fill(1),
                ) {
                    // The content must state its real row count: the
                    // `ScrollView` measures the scrollable area from the
                    // child's height constraint, and a bare transparent
                    // `Text` (`Fill(1)`) would shrink-wrap to the
                    // viewport — no overflow, no scrollbar, and every
                    // scroll offset clamps back to zero.
                    View(height: Constraint::Length(content_rows)) {
                        Text(text: RataText::from(content))
                    }
                }
            }
        }
    )
    .into_any()
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{
        LocalEndpoints, SyncResult, TransferAction, TransferItem,
    };
    use ratatui_kit::test_util::render_frames;

    use super::*;
    use crate::{
        state::{AppState, SessionView},
        ui::theme::cocomo_palette,
    };

    /// A dir session whose active plan awaits approval, with one copy
    /// item per `count`.
    fn app_with_plan(count: usize) -> AppState {
        let local = LocalEndpoints::new();
        let mut session = SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        );
        let plan = SyncResult {
            planned: (0..count)
                .map(|i| {
                    TransferItem::new(
                        TransferAction::CopyRight,
                        format!("f{i}.txt"),
                        false,
                        format!("dir/f{i}.txt"),
                    )
                })
                .collect(),
            ..SyncResult::default()
        };
        session.dir_mut().unwrap().pending_sync = Some(plan);
        session.ui.mode = SessionMode::SyncConfirm;
        let mut app = AppState::new();
        app.add_session(session);
        app
    }

    /// The whole screen as text, row by row, for substring assertions.
    fn render(app: AppState, rows: u16) -> String {
        APP_STATE.set(app);
        let buf = render_frames(
            element!(PaletteProvider(palette: cocomo_palette()) {
                SyncConfirmModal()
            }),
            60,
            rows,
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

    #[test]
    fn a_clipped_plan_gains_a_scrollable_list() {
        // Regression test: the scroll content used to be a bare
        // transparent `Text` (`Fill(1)`), which the `ScrollView` measured
        // as exactly the viewport — no overflow, no scrollbar, and every
        // scroll offset clamped back to the top. A 40-row plan cannot
        // fit the 16-row screen, so the vertical scrollbar must render.
        let screen = render(app_with_plan(40), 16);
        assert!(screen.contains("mirror left → right: 40"), "got:\n{screen}");
        assert!(screen.contains('█'), "no scrollbar:\n{screen}");
        assert!(screen.contains('▲'), "no scrollbar head:\n{screen}");
    }

    #[test]
    fn a_fitting_plan_needs_no_scrollbar() {
        // A plan that fits the screen renders whole and stays free of
        // scrollbar furniture.
        let screen = render(app_with_plan(3), 16);
        assert!(screen.contains("dir/f0.txt"), "got:\n{screen}");
        assert!(screen.contains("dir/f2.txt"), "got:\n{screen}");
        assert!(!screen.contains('█'), "unexpected scrollbar:\n{screen}");
    }
}
