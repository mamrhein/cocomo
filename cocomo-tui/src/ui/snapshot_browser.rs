// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Snapshot browser modal: the `b` entry point for captured snapshots.
//!
//! The modal lists the `.snap` files in the default snapshot directory in
//! an [`OptionList`], newest first; `Enter` starts a comparison of the
//! highlighted snapshot against its live tree (issue #171), and `Esc`
//! closes the browser. The list is filled asynchronously by the
//! `OpenSnapshotBrowser` action dispatched on open, so the modal shows a
//! placeholder until the listing arrives.
//!
//! Like [`super::session_browser`] the browser is not a session mode: its
//! open state and list live in
//! [`snapshot_browser`](crate::state::AppState::snapshot_browser), so it
//! works on the welcome screen too. Its handler runs in the modal's
//! exclusive input layer with `EventPriority::High` and owns only `Esc`;
//! `j`/`k`/`Enter` are reported as unbound so the `OptionList` child in
//! the same layer navigates and confirms.

use ratatui_kit::{
    crossterm::event::{Event, KeyEventKind},
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction},
        text::Line,
        widgets::Padding,
    },
};

use super::{
    frame::hint_line,
    option_list::{OptionItem, OptionList},
    theme::CocomoTheme,
};
use crate::{
    controller::{compare_snapshot, dispatch_snapshot_browser_key},
    snapshot_model::SnapshotListing,
    state::APP_STATE,
};

/// Snapshot browser modal rendered above the active session.
#[component]
pub(super) fn SnapshotBrowser(
    mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
    let app_handle = hooks.use_atom(&APP_STATE);
    let theme = hooks.use_component_theme::<CocomoTheme>();

    // The browser is app-level: its open state and list live in
    // `AppState::snapshot_browser`, not in the active session.
    let listings: Option<Vec<SnapshotListing>> =
        app_handle.read().snapshot_browser.clone();
    let open = listings.is_some();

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

            // The browser owns `Esc` (via the keymap); an unowned key
            // stays unclaimed here, so the `OptionList` child in the same
            // layer gets `j`/`k`/`Enter`.
            if dispatch_snapshot_browser_key(key) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    let Some(listings) = listings else {
        // Closed: a zero-sized `Modal` instead of a `Fragment` whose
        // default `Fill(1)` height would steal the main view's rows.
        // Returning early also unmounts the option list, so every open
        // starts at the top.
        return element!(Modal(open: false)).into_any();
    };

    // Wide rows: the label carries timestamp, short id and root, the hint
    // provider, entry count and labels, so the modal gets a wider box than
    // the session browser's.
    let items: Vec<OptionItem<SnapshotListing>> = listings
        .into_iter()
        .map(|listing| {
            let label = listing.row_label();
            OptionItem::new(listing.clone(), label).hint(listing.row_hint())
        })
        .collect();

    element!(
        Modal(
            open: true,
            // Reuse this component's layer; see `FilterPanel`.
            layer: Some(layer),
            width: Constraint::Length(72),
            height: Constraint::Length(12),
        ) {
            Border(
                flex_direction: Direction::Vertical,
                border_style: theme.border,
                top_title: Line::from(" Snapshots ")
                    .style(theme.title)
                    .centered(),
                bottom_title: hint_line(&[
                    ("j/k", "select"),
                    ("Enter", "compare"),
                    ("Esc", "cancel"),
                ])
                .style(theme.dim)
                .centered(),
                padding: Padding::uniform(1),
            ) {
                OptionList<SnapshotListing>(
                    items: items,
                    on_select: Handler::from(move |listing| {
                        compare_snapshot(listing);
                    }),
                    default_index: Some(0),
                    empty_message: Line::from(
                        "No snapshots yet \u{2014} capture one with t.",
                    ),
                )
            }
        }
    )
    .into_any()
}
