// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Welcome screen rendered when no sessions are open.

use ratatui_kit::{
    crossterm::event::{Event, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction, Flex},
        style::Styled,
        text::Line,
    },
};

use super::{frame::hint_line, theme::CocomoTheme};
use crate::controller::dispatch_welcome_key;

/// Welcome screen rendered when no sessions are open.
///
/// Displays the application name, a short description, and the entry
/// points for starting work: `n` opens the new-comparison prompt, the
/// Session menu opens saved sessions. Uses ratatui-kit layout components
/// (`Center`, `Border`, `Text`) instead of legacy Frame-based rendering.
#[component]
pub(super) fn WelcomeScreen(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // The `n` entry point for the new-comparison prompt. The App shell's
    // global handler runs first (parent before child in the same layer)
    // and claims the global keys (`q`, the menu accelerators); every
    // other key reaches this handler, which claims only the welcome
    // scope's keys and lets the rest fall through.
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
            if dispatch_welcome_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let title_line = Line::from("cocomo \u{2014} COmpare, COpy & MOve")
        .set_style(theme.brand)
        .centered();
    let hint_line_1 = Line::from(
        "Provide a left and a right directory or URL to start a comparison.",
    )
    .set_style(theme.dim)
    .centered();
    let keys_line = hint_line(&[("n", "new comparison"), ("q", "quit")])
        .style(theme.dim)
        .centered();
    let welcome_title =
        Line::from(" Welcome ").set_style(theme.title).centered();

    element!(
        Center(width: Constraint::Length(58), height: Constraint::Length(16)) {
            Border(
                flex_direction: Direction::Vertical,
                justify_content: Flex::Center,
                gap: 1,
                border_style: theme.border,
                top_title: welcome_title,
            ) {
                Text(text: title_line)
                Text(text: hint_line_1)
                Text(text: keys_line)
            }
        }
    )
}
