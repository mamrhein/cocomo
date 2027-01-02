// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! cocomo_tui — Terminal UI for directory comparison.
//!
//! Provides a multi-tab folder comparison view with navigation, status
//! indicators, filtering, and session-based directory exploration. Each tab
//! is an independent comparison session; pressing Enter on a directory opens
//! a new tab comparing the subdirectories.
//!
//! The crate is split by layer: [`state`] owns the state types and the global
//! `APP_STATE` atom, [`controller`] is the single owner of all state
//! mutations and the bridge to `cocomo-lib`, [`error`] types the
//! service-layer failures, [`keys`] is the single source of truth for key
//! bindings, [`menu`] is the single source of truth for the nested menu
//! tree, [`ui`] holds the ratatui-kit components, [`cli`] turns the
//! command-line arguments into the [`cli::Startup`] decision, and [`run`]
//! wires everything together. The binary in `main.rs` only calls [`run`].
//!
//! The pure-logic modules ([`state`], [`keys`], [`menu`], [`diff_model`]) are
//! public so
//! the integration tests under `tests/` can drive the state machine directly,
//! without a terminal or the async runtime. Everything else stays
//! `pub(crate)`: it is wiring (CLI, UI, persistence) or mutates the global
//! atom and must not be reachable from outside the crate.

#![forbid(unsafe_code)]

pub mod diff_model;
pub mod keys;
pub mod menu;
pub mod snapshot_model;
pub mod state;

pub(crate) mod cli;
pub(crate) mod controller;
pub(crate) mod error;
pub(crate) mod profiles;
pub mod session_store;
pub(crate) mod ui;

use anyhow::Result;
use clap::Parser;
use cocomo_lib::LocalEndpoints;
use ratatui_kit::{
    crossterm::{
        event::{
            DisableBracketedPaste, EnableBracketedPaste,
            KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
            PushKeyboardEnhancementFlags,
        },
        execute,
        terminal::supports_keyboard_enhancement,
    },
    prelude::*,
};

use crate::{
    cli::{Cli, Startup},
    state::{APP_STATE, AppState},
    ui::{app::App, set_mouse_enabled, theme::cocomo_palette},
};

/// Disables bracketed paste mode again when it goes out of scope.
///
/// Disabling is best-effort: the mode was only ever enabled by [`run`],
/// and terminals that never entered it ignore the reset sequence.
struct BracketedPasteGuard;

impl Drop for BracketedPasteGuard {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    }
}

/// Pops the kitty keyboard enhancement flags again when it goes out of
/// scope.
///
/// Only ever constructed after the flags were pushed; popping is
/// best-effort: terminals that reset the protocol on exit ignore the
/// sequence.
struct KeyboardEnhancementGuard;

impl Drop for KeyboardEnhancementGuard {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
}

/// Parse the CLI arguments, seed the global [`APP_STATE`], and run the root
/// [`App`] component on the full screen.
///
/// Both sides are required positionals, so a missing one ends the process
/// with clap's usage error before any terminal mode is entered.
///
/// All startup policy lives in [`cli::Cli::startup`]; this function only
/// translates the resulting [`Startup`] decision into the initial
/// [`AppState`] and enters the render loop.
pub async fn run() -> Result<()> {
    let cli = Cli::parse();

    // Resolve and validate the configuration directory before reading any
    // defaults, sessions, or profiles: an unresolvable or unsafe location
    // must end the process instead of writing state into the working
    // directory.
    cocomo_lib::config_dir()?;

    let mut app = AppState::new();
    // Load the global copy defaults (the `[copy]` section of the shared
    // config, common with the GUI) and the global comparison defaults (the
    // `[compare]` section); an unreadable config falls back to the built-in
    // defaults instead of failing startup.
    app.copy_options = cocomo_lib::copy_defaults().unwrap_or_default();
    app.follow_links = cocomo_lib::compare_defaults().unwrap_or_default();
    match cli.startup(&LocalEndpoints::new()).await? {
        Startup::Session(session) => app.add_session(*session),
        Startup::ComparisonFailed(err) => {
            app.error_message = Some(format!("Comparison failed: {err}"));
        }
    }
    APP_STATE.set(app);

    // Enable mouse capture (click/drag selection, menu activation) and
    // bracketed paste (pastes arrive as a single `Event::Paste` instead of
    // a burst of key presses that would trigger commands). Bracketed paste
    // is best-effort: terminals without support keep delivering pastes as
    // keys, which the paste handler simply does not see.
    set_mouse_enabled();
    let _paste_guard = BracketedPasteGuard;
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);

    // Progressive keyboard enhancement: kitty-protocol terminals (kitty,
    // WezTerm, Ghostty, Zed's terminal, ...) then report Option/Alt as a
    // key modifier instead of the keyboard layout's composed character,
    // so the `Alt+<accel>` menu shortcuts work on every layout. The query
    // must run before the framework's `EventStream` starts reading stdin.
    // Terminals without support (Terminal.app, iTerm2) keep the legacy
    // encoding; there the shell's `Esc <accel>` fallback covers the menus.
    let _keyboard_guard = if supports_keyboard_enhancement().unwrap_or(false) {
        let _ = execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        );
        Some(KeyboardEnhancementGuard)
    } else {
        None
    };

    // Inject the app palette at the root so every component (framework
    // built-ins and `CocomoTheme` readers alike) resolves its styles from
    // the central scheme.
    element!(PaletteProvider(palette: cocomo_palette()) {
        App()
    })
    .fullscreen_with(RunOptions { mouse: true })
    .await?;

    Ok(())
}
