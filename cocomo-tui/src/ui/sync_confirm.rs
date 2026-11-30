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
//! [`SessionMode::SyncConfirm`]; this component turns that mode into an
//! [`OptionList`] with the two decisions of the whole planned batch: `[y]`
//! executes, `[n]`/`Esc` rejects. The cursor starts on Cancel, so a bare
//! `Enter` cannot execute by accident. Above the decisions the
//! [`change_summary`] of the planned items lists the full change the
//! approval would apply (per-action totals and affected paths); rejecting
//! discards the plan and leaves the comparison table untouched.
//!
//! The modal grows with the plan up to 9/10 of the terminal height. A
//! longer plan clips its list into a `ScrollView` with a scrollbar that
//! `PageUp`/`PageDown` and the mouse wheel scroll; the deletes lead the
//! list, so the irreversible entries are visible on open without
//! scrolling.
//!
//! Like `TransferDialog` the component lives in the App shell and reads the
//! active session, so one implementation serves every dir tab. It owns an
//! exclusive input layer while open: its handler runs in that layer with
//! `EventPriority::High` and owns `y`/`n`/`Esc` (the `KeyScope::SyncConfirm`
//! bindings) plus the scroll keys while the list is clipped, while
//! `j`/`k`/`Enter` reach the `OptionList` child in the same layer. That
//! exclusivity is what keeps the table and the shell from reacting behind
//! the modal.

use ratatui_kit::{
    crossterm::event::{Event, KeyCode, KeyEventKind, MouseEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        text::{Line, Text as RataText},
        widgets::Padding,
    },
};

use super::{
    frame::hint_line,
    option_list::{OptionItem, OptionList},
    summary::change_summary,
    theme::CocomoTheme,
};
use crate::{
    controller::{confirm_sync, dispatch_sync_confirm_key, reject_sync},
    state::{APP_STATE, SessionMode},
};

/// The terminal height from which the reported size is trusted to cap the
/// modal at 9/10 of the screen. Smaller (or unavailable) sizes — offscreen
/// test renders, degenerate terminals — skip the cap; the `Modal` layout
/// then clamps an over-tall box at the screen edge on its own.
const MIN_CAPPED_ROWS: u16 = 20;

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
    // runs with `active: false`, so this state is the only scroll driver;
    // it lives across frames and is reset whenever the modal opens.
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
                "{}: {} transfer{} planned.",
                dir.sync_operation.label(),
                count,
                if count == 1 { "" } else { "s" }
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

    // Two border rows plus the padding around the content: the plan
    // summary and the two decision rows. The modal shows the whole plan
    // until it would reach 9/10 of the terminal height; from there the
    // list clips into the scroll view.
    let desired_height = content.as_ref().map_or(0, |c| c.len() as u16) + 6;
    // Only a realistically tall terminal is trusted for the cap. A zero
    // size means "unavailable" (offscreen tests, a closed stdout), and
    // offscreen renders may also see a leftover controlling-terminal size;
    // in both cases the `Modal` layout clamps an over-tall box at the
    // screen edge and the scroll view still drives the list — only the
    // 9/10 margin is skipped. Ignoring small sizes also keeps the
    // offscreen render tests deterministic regardless of the terminal the
    // test run happens to sit in.
    let max_height = if term_rows >= MIN_CAPPED_ROWS {
        (term_rows * 9 / 10).max(7)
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
            // While the plan list is clipped the modal owns the scroll
            // keys and the mouse wheel; the `ScrollView` itself is
            // inactive because `j`/`k` drive the `OptionList` cursor and
            // `l`/`r`/`b` are dialog accelerators elsewhere.
            if clipped {
                let mut state = scroll_state.write();
                let scrolled = match event {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        match key.code {
                            KeyCode::PageUp => {
                                state.scroll_page_up();
                                true
                            }
                            KeyCode::PageDown => {
                                state.scroll_page_down();
                                true
                            }
                            _ => false,
                        }
                    }
                    Event::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            state.scroll_up();
                            true
                        }
                        MouseEventKind::ScrollDown => {
                            state.scroll_down();
                            true
                        }
                        _ => false,
                    },
                    _ => false,
                };
                if scrolled {
                    return EventResult::Consumed;
                }
            }

            // The modal owns `y`/`n`/`Esc` (via the keymap); an unowned key
            // stays unclaimed here, so the `OptionList` child in the same
            // layer gets `j`/`k`/`Enter`.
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
        // `Fill(1)` height would steal the main view's rows. Returning early
        // also unmounts the option list, so every open starts on Cancel.
        return element!(Modal(open: false)).into_any();
    };

    let mut hints =
        vec![("j/k", "select"), ("Enter", "confirm"), ("Esc", "cancel")];
    if clipped {
        hints.push(("PgUp/PgDn", "scroll"));
    }

    element!(
        Modal(
            open: true,
            // Reuse this component's layer instead of letting `Modal` mint
            // its own, which would deafen the handler above.
            layer: Some(layer),
            // Wide enough for the summary's action label and path columns.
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
                // The plan list fills the space above the decision rows;
                // it only scrolls (and only shows its scrollbar) while
                // clipped, driven externally from the handler above.
                ScrollView(
                    state: scroll_state,
                    active: false,
                    height: Constraint::Fill(1),
                ) {
                    Text(text: RataText::from(content))
                }
                OptionList<bool>(
                    items: vec![
                        OptionItem::new(true, "Execute").key("y"),
                        OptionItem::new(false, "Cancel").key("n"),
                    ],
                    on_select: Handler::from(move |execute: bool| {
                        if execute {
                            confirm_sync();
                        } else {
                            reject_sync();
                        }
                    }),
                    // Highlighting Cancel keeps an accidental `Enter` from
                    // running the batch.
                    default_index: Some(1),
                    // The two decision rows; the plan list above fills
                    // the remaining rows of the modal.
                    height: Constraint::Length(2),
                )
            }
        }
    )
    .into_any()
}
