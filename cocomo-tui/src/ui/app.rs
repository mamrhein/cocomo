// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Root `App` component: menu bar with its dropdown, tab bar, active view,
//! shortcut overlay, and error modal.

use std::time::{Duration, Instant};

use ratatui_kit::{
    crossterm::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
        MouseEventKind,
    },
    prelude::*,
    ratatui::{
        layout::{Constraint, Direction, Position, Rect},
        text::Line,
    },
};

use super::{
    apply_patch::ApplyPatchModal,
    dir_compare::DirCompareView,
    export_patch::ExportPatchModal,
    filter_panel::FilterPanel,
    frame::{hint_line, tabs_hit_item},
    menu_bar::{
        DIVIDER_WIDTH, MenuBar, MenuDropdown, MenuFlyout, dropdown_hit_item,
        dropdown_rect, flyout_rect, menu_title,
    },
    new_session::NewSessionModal,
    profiles::ProfilesModal,
    report_modal::ReportModal,
    save_overwrite::SaveOverwriteModal,
    session_browser::SessionBrowser,
    session_info::SessionInfoModal,
    settings_modal::SettingsModal,
    snapshot_browser::SnapshotBrowser,
    snapshot_diff::SnapshotDiffModal,
    sync_confirm::SyncConfirmModal,
    tab_bar::TabBar,
    text_confirm::TextConfirmModal,
    text_diff::TextCompareView,
    theme::CocomoTheme,
    transfer_dialog::TransferDialog,
    welcome::WelcomeScreen,
};
use crate::{
    controller,
    keys::{self, Cmd, KeyScope},
    menu::{self, MenuState},
    state::{APP_STATE, SessionContent, TransferMenuState},
};

/// Screen position of the menu bar's first cell.
///
/// The bar is the first child of the borderless root view, so it starts at
/// the terminal origin; both the dropdown geometry and the click hit-test
/// are anchored here.
const BAR_ORIGIN: Position = Position { x: 0, y: 0 };

/// Window in which a key press after `Esc` counts as an `Esc`-prefixed
/// menu accelerator (`Esc s` instead of `Alt+S`). One second, matching
/// vim's default `timeoutlen`, so a deliberate two-key gesture never
/// falls out of the window.
const ESC_ACCEL_WINDOW: Duration = Duration::from_millis(1000);

/// What the shell does with the pending-`Esc` state after one key press.
#[derive(Debug, PartialEq)]
enum EscPrefix {
    /// An unmodified menu accel pressed within [`ESC_ACCEL_WINDOW`] of an
    /// `Esc` press: open the menu at this bar index.
    Open(usize),
    /// A bare `Esc`; remember this instant as the pending prefix.
    Pending(Instant),
    /// Anything else; drop the pending prefix.
    None,
}

/// Pure decision of the `Esc`-prefix menu fallback, so the timing rule is
/// unit-testable without a terminal.
///
/// Terminals that cannot report the Alt modifier (macOS Option without
/// Option-as-Meta, and without the kitty keyboard protocol) deliver
/// `Alt+<letter>` as a layout-dependent composed character, which no
/// portable binding can match. `Esc` is the one key that always arrives
/// intact, so `Esc` followed quickly by a menu accelerator opens the same
/// menu. The `Esc` itself is never claimed here: it keeps flowing to its
/// normal handler (`Cancel`, `MenuClose`, …).
fn esc_prefix(
    key: KeyEvent,
    esc_at: Option<Instant>,
    now: Instant,
) -> EscPrefix {
    if key.modifiers != KeyModifiers::NONE {
        return EscPrefix::None;
    }
    match key.code {
        KeyCode::Esc => EscPrefix::Pending(now),
        KeyCode::Char(c)
            if esc_at.is_some_and(|at| {
                now.saturating_duration_since(at) < ESC_ACCEL_WINDOW
            }) =>
        {
            match crate::menu::menu_index_by_accel(c) {
                Some(index) => EscPrefix::Open(index),
                None => EscPrefix::None,
            }
        }
        _ => EscPrefix::None,
    }
}

/// What the caller must do after a menu command was run.
///
/// Quit and close-tab are decided by the controller ([`MenuOutcome`]); the
/// shell owns the actual exit call, since only it holds the exit handle.
fn apply_menu_outcome(
    outcome: controller::MenuOutcome,
    exit: &mut impl FnMut(),
) {
    match outcome {
        controller::MenuOutcome::Handled => {}
        controller::MenuOutcome::CloseTab => {
            if controller::close_active_tab() {
                exit();
            }
        }
        controller::MenuOutcome::Quit => exit(),
    }
}

/// Run a menu-navigation command, returning whether `cmd` was one.
///
/// Both the shell handler and the menu layer dispatch through here, so the
/// bar cannot end up in two different states depending on which handler saw
/// the key first.
fn run_menu_command(cmd: Cmd, exit: &mut impl FnMut()) -> bool {
    match cmd {
        Cmd::MenuPrev => controller::menu_prev(),
        Cmd::MenuNext => controller::menu_next(),
        // `Alt+<accel>` and a click on the bar toggle, so the same title
        // closes the dropdown it just opened.
        Cmd::MenuOpen(index) => controller::toggle_menu(index),
        Cmd::MenuUp => controller::move_menu_item(-1),
        Cmd::MenuDown => controller::move_menu_item(1),
        Cmd::MenuConfirm => {
            apply_menu_outcome(controller::confirm_menu_item(), exit)
        }
        Cmd::MenuClose => controller::close_menu(),
        _ => return false,
    }
    true
}

/// Handle a left click while a dropdown owns the menu input layer.
///
/// A click on a bar title toggles its dropdown (a click on the open title
/// closes it), a click on a dropdown or flyout row picks that row, and
/// anything else dismisses the dropdown without running an item. `bar`
/// maps visible bar positions (the active view may show a subset of the
/// menus) onto their indices in [`menu::MENUS`].
fn menu_mouse(
    pos: Position,
    titles: &[Line<'static>],
    bar: &[usize],
    dropdown: &Option<(MenuState, Rect, Option<Rect>)>,
    exit: &mut impl FnMut(),
) {
    if pos.y == BAR_ORIGIN.y {
        match tabs_hit_item(
            pos.x.saturating_sub(BAR_ORIGIN.x),
            titles,
            DIVIDER_WIDTH,
        )
        .and_then(|item| bar.get(item))
        {
            Some(&index) => controller::toggle_menu(index),
            None => controller::close_menu(),
        }
        return;
    }
    let Some((menu, rect, flyout)) = dropdown else {
        controller::close_menu();
        return;
    };
    // The flyout paints over the dropdown's right border, so its rows
    // claim the click first.
    if let Some(flyout) = flyout
        && let Some(item) = dropdown_hit_item(*flyout, pos)
    {
        apply_menu_outcome(controller::pick_submenu_item(item), exit);
        return;
    }
    // Rows the open menu does not have (below its last entry, on the
    // border) only close the dropdown.
    let item = dropdown_hit_item(*rect, pos).filter(|item| {
        menu.menu().is_some_and(|def| *item < def.entries.len())
    });
    match item {
        Some(item) => {
            apply_menu_outcome(controller::pick_menu_item(item), exit)
        }
        None => controller::close_menu(),
    }
}

/// Which view the main content area renders, derived from the active
/// session's [`SessionContent`] (the enum is the single source of truth for
/// the session type).
#[derive(Clone, Copy)]
enum ActiveView {
    Dir,
    Text,
    Welcome,
}

/// Root component: subscribes to global state, registers global key handlers,
/// and renders the menu bar, tab bar, and main content.
#[component]
pub(crate) fn App(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let app_state = hooks.use_atom(&APP_STATE);
    let mut exit = hooks.use_exit();
    let theme = hooks.use_component_theme::<CocomoTheme>();
    // Timestamp of the last bare `Esc`, for the `Esc <accel>` menu
    // fallback (see `esc_prefix`).
    let mut esc_at = hooks.use_state(|| Option::<Instant>::None);
    // The error dialog grows with its message, so its box is derived from
    // the terminal width; subscribing here re-renders the dialog on resize.
    let (cols, _rows) = hooks.use_terminal_size();

    // The framework's automatic `Ctrl+C` exit would end the session
    // without warning, so it is disabled in favour of a double-press
    // confirmation. `SystemContext` is shared by the whole tree; release
    // its borrow before registering handlers or rendering children.
    {
        let mut system = hooks.use_context_mut::<SystemContext>();
        system.set_auto_quit_on_ctrl_c(false);
    }
    // First press arms the confirmation prompt, the second one exits.
    // `Global` + `High` runs before every input layer, so the confirming
    // press quits even while a modal or an open dropdown owns input.
    {
        let mut quit_exit = hooks.use_exit();
        hooks.use_event_handler(
            EventScope::Global,
            EventPriority::High,
            move |event| {
                let Event::Key(key) = event else {
                    return EventResult::Ignored;
                };
                if key.kind != KeyEventKind::Press
                    || key.code != KeyCode::Char('c')
                    || !key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    return EventResult::Ignored;
                }
                if controller::request_quit() {
                    quit_exit();
                }
                EventResult::Consumed
            },
        );
    }

    // While a dropdown is open its input layer blocks every handler below
    // (keys and mouse), exactly like a modal blocks the shell. Read the
    // state the layer and its handler need before registering them.
    let (open_menu, menu_view, display, chunks, copy, transfers) = {
        let app = app_state.read();
        let dir = app.active().and_then(|s| s.dir());
        (
            app.menu,
            app.menu_view(),
            dir.map(|d| d.display.clone()),
            // The text view's chunk toggles read their state the same way
            // the folder toggles read the display filters.
            app.active().and_then(|s| s.text()).map(|t| t.show_chunks),
            // The menu's copy toggles show the session's effective
            // options: its overrides resolved against the global defaults.
            dir.map_or(app.copy_options, |d| {
                d.resolved_copy_options(&app.copy_options)
            }),
            // Which per-entry transfer commands the current selection can
            // run. Without a session the deny-all default dims every
            // transfer row, as on the welcome screen.
            app.active()
                .map(|s| {
                    TransferMenuState::from_targets(&s.transfer_targets())
                })
                .unwrap_or_default(),
        )
    };
    // Titles with their accelerator letter underlined, one per menu the
    // active view shows. The dropdown geometry and the click hit-test are
    // derived from these very lines, so bar, dropdown and mouse mapping
    // cannot drift apart.
    let bar = menu::bar_indices(menu_view);
    let menu_titles: Vec<Line<'static>> = bar
        .iter()
        .map(|&index| menu_title(&menu::MENUS[index]))
        .collect();
    let dropdown = open_menu.and_then(|menu| {
        let def = menu.menu()?;
        let bar_pos = bar.iter().position(|&i| i == menu.bar_index)?;
        let rect = dropdown_rect(
            &menu_titles,
            def,
            bar_pos,
            BAR_ORIGIN,
            display.as_ref(),
            chunks,
            &copy,
        );
        let flyout = menu
            .sub
            .is_some()
            .then(|| {
                menu.sub_entries().map(|children| {
                    flyout_rect(
                        children,
                        menu.item,
                        rect,
                        display.as_ref(),
                        chunks,
                        &copy,
                    )
                })
            })
            .flatten();
        Some((menu, rect, flyout))
    });
    let menu_layer = hooks.use_input_layer(open_menu.is_some(), true);
    {
        let titles = menu_titles.clone();
        let bar = bar.clone();
        let mut menu_exit = hooks.use_exit();
        hooks.use_event_handler(
            EventScope::Layer(menu_layer),
            EventPriority::High,
            move |event| match event {
                Event::Key(key) => {
                    if key.kind != KeyEventKind::Press {
                        return EventResult::Ignored;
                    }
                    // The Menu scope owns navigation, the Global scope the
                    // shell keys that stay useful with an open dropdown
                    // (`Alt+<accel>` switches menus, `?` still toggles the
                    // help bar, `F1` opens the shortcut overlay). Anything
                    // else is swallowed, so table and session commands
                    // cannot fire behind the dropdown.
                    let cmd = keys::lookup(KeyScope::Menu, key)
                        .or_else(|| keys::lookup(KeyScope::Global, key));
                    if let Some(cmd) = cmd
                        && !run_menu_command(cmd, &mut menu_exit)
                    {
                        match cmd {
                            Cmd::CloseTab => {
                                if controller::close_active_tab() {
                                    menu_exit();
                                }
                            }
                            Cmd::Quit => menu_exit(),
                            Cmd::ToggleHelp => controller::toggle_help(),
                            Cmd::ToggleShortcuts => {
                                controller::toggle_shortcuts()
                            }
                            Cmd::SaveWorkspace => controller::save_workspace(),
                            Cmd::RestoreWorkspace => {
                                controller::restore_workspace()
                            }
                            _ => {}
                        }
                    }
                    EventResult::Consumed
                }
                Event::Mouse(mouse) => {
                    if matches!(
                        mouse.kind,
                        MouseEventKind::Down(MouseButton::Left)
                    ) {
                        menu_mouse(
                            Position {
                                x: mouse.column,
                                y: mouse.row,
                            },
                            &titles,
                            &bar,
                            &dropdown,
                            &mut menu_exit,
                        );
                    }
                    EventResult::Consumed
                }
                _ => EventResult::Ignored,
            },
        );
    }

    // Register the shell key handler. Which keys the shell owns is defined
    // by the `Global` scope of the keymap (`keys::KEYMAP`); the help bar is
    // generated from the same table. All state mutations go through the
    // controller; the atom handle is only used for reads. While a dropdown
    // is open its blocking layer already claimed the key, so only the keys
    // the shell itself owns reach this handler.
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
            // `Esc <accel>` menu fallback (see `esc_prefix`): claim only
            // the accel; the `Esc` itself keeps flowing to the handlers
            // below so `Cancel` and friends stay intact.
            match esc_prefix(key, esc_at.get(), Instant::now()) {
                EscPrefix::Open(index) => {
                    esc_at.set(None);
                    controller::toggle_menu(index);
                    return EventResult::Consumed;
                }
                EscPrefix::Pending(at) => esc_at.set(Some(at)),
                EscPrefix::None => esc_at.set(None),
            }
            let Some(cmd) = keys::lookup(KeyScope::Global, key) else {
                return EventResult::Ignored;
            };
            if run_menu_command(cmd, &mut exit) {
                return EventResult::Consumed;
            }

            match cmd {
                // Close active tab; quit when it was the last one.
                Cmd::CloseTab => {
                    if controller::close_active_tab() {
                        exit();
                    }
                }
                // Switch tabs (Shift reverses direction).
                Cmd::SwitchTab => {
                    let is_shift = key.modifiers.contains(KeyModifiers::SHIFT);
                    controller::switch_tab(if is_shift { -1 } else { 1 });
                }
                Cmd::Quit => {
                    // Text-entry modes own `q` for their input fields;
                    // their input layers normally block this handler
                    // already, so the guard is belt and braces.
                    if app_state
                        .read()
                        .active()
                        .is_some_and(|s| s.ui.mode.is_editing())
                    {
                        return EventResult::Ignored;
                    }
                    exit();
                }
                Cmd::ToggleHelp => {
                    controller::toggle_help();
                }
                Cmd::ToggleShortcuts => {
                    controller::toggle_shortcuts();
                }
                Cmd::SaveWorkspace => {
                    // Text-entry modes own the keyboard; while one is
                    // open, `W` types into its field instead of saving
                    // (same belt-and-braces guard as `q` for Quit).
                    if app_state
                        .read()
                        .active()
                        .is_some_and(|s| s.ui.mode.is_editing())
                    {
                        return EventResult::Ignored;
                    }
                    controller::save_workspace();
                }
                Cmd::RestoreWorkspace => {
                    controller::restore_workspace();
                }
                // Session keys are owned by the session view components.
                _ => return EventResult::Ignored,
            }

            EventResult::Consumed
        },
    );

    // Register the global paste handler. `Global` scope runs before the
    // input-layer cutoff, so pastes reach it even while a `SearchInput`
    // owns an exclusive layer (the framework's text fields do not consume
    // `Event::Paste` themselves). With bracketed paste mode enabled at the
    // entry point, a clipboard paste arrives as one event instead of a
    // burst of key presses.
    hooks.use_event_handler(
        EventScope::Global,
        EventPriority::Normal,
        move |event| {
            let Event::Paste(text) = event else {
                return EventResult::Ignored;
            };
            if controller::paste_into_mode(text.as_str()) {
                EventResult::Consumed
            } else {
                EventResult::Ignored
            }
        },
    );

    // Read current state for rendering the menu and tab bars.
    let app = app_state.read();
    // Only the title of the open dropdown is highlighted; the highlight is
    // addressed by visible-bar position, since the bar may be a subset of
    // `menu::MENUS`.
    let menu_selected = app
        .menu
        .and_then(|m| bar.iter().position(|&i| i == m.bar_index));
    let active_index = app.active_index();
    let active_view = match app.active().map(|s| &s.content) {
        Some(SessionContent::Dir(_)) => ActiveView::Dir,
        Some(SessionContent::Text(_)) => ActiveView::Text,
        None => ActiveView::Welcome,
    };

    // Extract error message for the AlertModal (cloned to avoid holding the
    // read guard across element! rendering).
    let error_message = app.error_message.clone();
    // `AlertModal` is a fixed-size box, so the app sizes it to the wrapped
    // message (see `error_dialog_size`).
    let (error_width, error_height) =
        error_dialog_size(error_message.as_ref(), cols);
    let show_shortcuts = app.show_shortcuts;
    let quit_armed = app.quit_armed;

    // Build session tab titles.
    let tab_titles: Vec<Line<'static>> = app
        .sessions
        .iter()
        .map(|s| Line::from(s.tab_title().to_string()))
        .collect();

    drop(app);

    element!(
        View(flex_direction: Direction::Vertical) {
            MenuBar(
                menu_titles: menu_titles,
                selected: menu_selected,
                on_select: Handler::from(move |index| {
                    if let Some(&bar_index) = bar.get(index) {
                        controller::toggle_menu(bar_index);
                    }
                }),
            )
            TabBar(
                tab_titles: tab_titles,
                active_index: active_index,
                on_select: Handler::from(move |index| {
                    controller::set_active_tab(index);
                }),
            )
            View(height: Constraint::Min(1)) {
                match active_view {
                    ActiveView::Dir => { DirCompareView() }
                    ActiveView::Text => { TextCompareView() }
                    ActiveView::Welcome => { WelcomeScreen() }
                }
            }
            // New-comparison prompt, driven by the app-level draft. It sits
            // below the error `AlertModal` on purpose: a failed submission
            // reports through that modal, which must stack over the prompt
            // so its `Enter`/`Esc` close the error first and the prompt —
            // buffers and all — stays underneath.
            NewSessionModal()
            AlertModal(
                open: error_message.is_some(),
                width: Constraint::Length(error_width),
                height: Constraint::Length(error_height),
                title: Line::from(" Error "),
                message: error_message.unwrap_or_default(),
                close_hint: Line::from("Enter / Esc").centered(),
                on_close: move |_: ()| {
                    controller::dismiss_error();
                },
            )
            // Double-press `Ctrl+C` confirmation: the shell's `Global`
            // handler armed the prompt on the first press; a second press
            // exits (the handler runs above this modal's layer), while
            // `Esc`, `Enter` or a click dismiss it without quitting.
            AlertModal(
                open: quit_armed,
                title: Line::from(" Quit? "),
                message: "Press Ctrl+C again to quit.",
                close_hint: hint_line(&[
                    ("Ctrl+C", "quit"),
                    ("Esc / Enter", "cancel"),
                ])
                .style(theme.dim)
                .centered(),
                on_close: move |_: ()| {
                    controller::cancel_quit();
                },
            )
            // Copy/delete confirmation, driven by the active session's
            // transfer mode.
            TransferDialog()
            // Sync execution approval, driven by the active session's
            // sync-confirm mode.
            SyncConfirmModal()
            // Content-edit approval, driven by the active session's
            // text-confirm mode (issue #114).
            TextConfirmModal()
            // Save-overwrite prompt, driven by the active session's
            // save-overwrite mode (a save whose name clashed).
            SaveOverwriteModal()
            // Filter panel, session browser, settings, and report modal,
            // each driven by the active session's mode (at most one is
            // open at a time).
            FilterPanel()
            SessionBrowser()
            // Connection-profile manager (issue #178), driven by the
            // app-level profile state so it also works on the welcome
            // screen.
            ProfilesModal()
            // Snapshot browser (issue #170) and the snapshot diff modal
            // (issue #171), both driven by app-level slots so they also
            // work on the welcome screen. The browser closes itself on
            // selection; the diff modal opens once the comparison task
            // lands its result.
            SnapshotBrowser()
            SnapshotDiffModal()
            SettingsModal()
            ReportModal()
            ExportPatchModal()
            ApplyPatchModal()
            SessionInfoModal()
            // Full keymap reference behind F1 (idea d3). The framework
            // modal owns an exclusive input layer while open and closes on
            // its close keys or any click; `j`/`k` scroll its body. The
            // sections are generated from the keymap, so the reference
            // cannot drift from the actual bindings.
            ShortcutInfoModal(
                open: show_shortcuts,
                width: Constraint::Percentage(66),
                height: Constraint::Percentage(80),
                title: Line::from(" Keyboard shortcuts "),
                sections: keys::shortcut_sections(),
                close_hint: hint_line(&[
                    ("j/k", "scroll"),
                    ("Esc / F1", "close"),
                ])
                .style(theme.dim)
                .centered(),
                close_keys: vec![KeyCode::Esc, KeyCode::F(1)],
                on_close: move |_: ()| {
                    controller::close_shortcuts();
                },
            )
            // Dropdown of the open menu (and its submenu flyout). Last in
            // the tree so the overlays paint over everything else, and
            // positioned in absolute coordinates so they cost the main view
            // no rows.
            if let Some((menu, rect, flyout)) = dropdown {
                MenuDropdown(
                    menu: Some(menu),
                    rect: rect,
                    view: menu_view,
                    display: display.clone(),
                    chunks: chunks,
                    copy: copy,
                    transfers: transfers,
                )
                // Only mounted while a submenu flyout is actually open, so
                // a closed dropdown never adds a layout child below.
                if let Some(flyout) = flyout {
                    MenuFlyout(
                        menu: Some(menu),
                        rect: flyout,
                        view: menu_view,
                        display: display.clone(),
                        chunks: chunks,
                        copy: copy,
                        transfers: transfers,
                    )
                }
            }
        }
    )
}

/// Border (2 rows) plus vertical padding (2 rows) of the `AlertModal` frame.
const ALERT_FRAME_ROWS: u16 = 4;
/// Border (2 columns) plus horizontal padding (2 columns) of the
/// `AlertModal` frame.
const ALERT_FRAME_COLS: u16 = 4;

/// Dialog box that shows the whole error message.
///
/// The framework's `AlertModal` never measures its content (default height
/// fits only two body rows), so the app derives the box from the message:
/// 60 % of the terminal width (at least 50 columns when available), tall
/// enough for the wrapped message.
///
/// The height is deliberately not clamped to the terminal: `Modal` splits
/// its box against the full screen, so ratatui's layout solver already caps
/// an over-tall dialog at the screen edge, and leaving the row count
/// terminal-independent keeps offscreen rendering deterministic.
fn error_dialog_size(message: Option<&String>, cols: u16) -> (u16, u16) {
    // `use_terminal_size` reports `0` where the size is unavailable
    // (offscreen tests, a closed stdout); assume a modest terminal then.
    let cols = if cols == 0 { 80 } else { cols };
    // Keep a 2-column margin around the frame so it never touches the edges.
    let max_width = cols.saturating_sub(ALERT_FRAME_COLS + 2).max(24);
    let width = ((cols as u32 * 6 / 10) as u16).max(50).min(max_width);
    let body_width =
        usize::from(width.saturating_sub(ALERT_FRAME_COLS)).max(20);
    // Greedy word wrap with the same shape as the modal's paragraph wrap
    // (`break_words` splits over-long tokens such as joined error lists).
    // The extra body row absorbs small wrap differences between `textwrap`
    // and ratatui's paragraph wrapper.
    let body = message.map(String::as_str).unwrap_or_default();
    let body_rows = textwrap::wrap(
        body,
        textwrap::Options::new(body_width).break_words(true),
    )
    .len()
    .saturating_add(1)
    .max(2) as u16;
    let height = body_rows.saturating_add(ALERT_FRAME_ROWS).max(6);
    (width, height)
}

#[cfg(test)]
mod esc_prefix_tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn esc_then_accel_opens_the_matching_menu() {
        let now = Instant::now();
        assert_eq!(
            esc_prefix(
                key(KeyCode::Char('s'), KeyModifiers::NONE),
                Some(now),
                now
            ),
            EscPrefix::Open(0)
        );
    }

    #[test]
    fn esc_then_non_accel_clears_the_prefix() {
        let now = Instant::now();
        assert_eq!(
            esc_prefix(
                key(KeyCode::Char('x'), KeyModifiers::NONE),
                Some(now),
                now
            ),
            EscPrefix::None
        );
    }

    #[test]
    fn accel_outside_the_window_is_a_plain_key() {
        let now = Instant::now();
        let late = now - (ESC_ACCEL_WINDOW + Duration::from_millis(1));
        assert_eq!(
            esc_prefix(
                key(KeyCode::Char('s'), KeyModifiers::NONE),
                Some(late),
                now
            ),
            EscPrefix::None
        );
    }

    #[test]
    fn bare_esc_becomes_the_pending_prefix() {
        let now = Instant::now();
        assert_eq!(
            esc_prefix(key(KeyCode::Esc, KeyModifiers::NONE), None, now),
            EscPrefix::Pending(now)
        );
    }

    #[test]
    fn modified_keys_never_touch_the_prefix() {
        let now = Instant::now();
        assert_eq!(
            esc_prefix(
                key(KeyCode::Esc, KeyModifiers::CONTROL),
                Some(now),
                now
            ),
            EscPrefix::None
        );
        assert_eq!(
            esc_prefix(
                key(KeyCode::Char('s'), KeyModifiers::ALT),
                Some(now),
                now
            ),
            EscPrefix::None
        );
    }
}

#[cfg(test)]
mod error_dialog_size_tests {
    use super::*;

    #[test]
    fn short_messages_keep_the_compact_box() {
        let (width, height) =
            error_dialog_size(Some(&"bad thing".into()), 100);
        assert_eq!(width, 60);
        assert_eq!(height, 6);
    }

    #[test]
    fn long_messages_grow_the_dialog() {
        // 168 chars split into exactly three body rows of 56 columns; the
        // box adds one slack row plus the frame.
        let message = Some("x".repeat(56 * 3));
        let (width, height) = error_dialog_size(message.as_ref(), 100);
        assert_eq!(width, 60);
        assert_eq!(height, 3 + 1 + ALERT_FRAME_ROWS);
    }

    #[test]
    fn huge_messages_keep_their_full_height() {
        // The helper does not clamp to the screen; the modal's layout
        // solver caps the drawn box at the screen edge instead. This keeps
        // the computed height independent of the ambient terminal.
        let message = Some("x".repeat(56 * 40));
        let (_, height) = error_dialog_size(message.as_ref(), 100);
        assert_eq!(height, 40 + 1 + ALERT_FRAME_ROWS);
    }

    #[test]
    fn unknown_terminal_size_falls_back_to_a_modest_box() {
        // Offscreen rendering has no terminal size; the helper must still
        // return a usable box instead of collapsing to zero.
        let (width, height) = error_dialog_size(None, 0);
        assert_eq!(width, 50);
        assert_eq!(height, 6);
    }
}

#[cfg(test)]
mod render_tests {
    use cocomo_lib::{
        CopyOptions, DirComparison, DirEntry, DirEntryStatus, EntryInfo,
        Grammar, LocalEndpoints, ScanWarning, SyncResult, TransferAction,
        TransferItem, compare_texts, filter::FileTypeFilter,
    };
    use ratatui_kit::{ratatui::buffer::Buffer, test_util::render_frames};

    use super::*;
    use crate::{
        menu::{MenuEntry, MenuView},
        state::{
            APP_STATE, AppState, ApplyPatchDraft, ChunkFilter,
            ExportPatchDraft, FilterDef, NewSessionDraft, SessionMode,
            SessionView, TextRules, TextSide, TextSource, TransferOp,
        },
        ui::{frame::SPINNER_FRAMES, theme::cocomo_palette},
    };

    /// Render the full `App` offscreen and hand out the raw buffer, so
    /// style-sensitive assertions can inspect cell colors.
    ///
    /// Three frames: the session table windows its rows against the draw
    /// area measured in the previous frame, so a single frame would render
    /// the first-frame placeholder instead of the settled layout.
    fn render_buf(app: AppState) -> Buffer {
        APP_STATE.set(app);
        render_frames(
            element!(PaletteProvider(palette: cocomo_palette()) {
                App()
            }),
            100,
            30,
            3,
        )
    }

    /// Flatten a rendered buffer to text.
    fn buf_text(buf: &Buffer) -> String {
        let mut out = String::new();
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    /// Render the full `App` offscreen and flatten the buffer to text.
    fn render(app: AppState) -> String {
        buf_text(&render_buf(app))
    }

    fn dir_session_state() -> AppState {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        app.add_session(SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        ));
        app
    }

    #[test]
    fn dir_session_renders_the_table_panel() {
        // Regression: the closed filter panel and report modal used to
        // return a childless `Fragment`, whose default `Fill(1)` height
        // stole the main view's rows and left the content area blank.
        let text = render(dir_session_state());
        assert!(
            text.contains("Loading comparison"),
            "table panel missing from the main view:\n{text}"
        );
        assert!(
            text.contains('┌'),
            "table border missing from the main view:\n{text}"
        );
    }

    #[test]
    fn welcome_screen_renders_the_full_panel() {
        let text = render(AppState::new());
        assert!(
            text.contains("Welcome") && text.contains('└'),
            "welcome panel not rendered at full height:\n{text}"
        );
    }

    #[test]
    fn new_session_prompt_renders_above_the_welcome_screen() {
        // The prompt is app-level, so it renders over the welcome screen
        // where no session could carry it.
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: "/left".into(),
            right: "/right".into(),
            ..Default::default()
        });
        let text = render(app);
        assert!(
            text.contains("New comparison") && text.contains("/left"),
            "prompt missing from the welcome screen:\n{text}"
        );
        // The welcome panel keeps rendering behind the prompt.
        assert!(text.contains("Welcome"), "\n{text}");
    }

    #[test]
    fn extra_filter_criteria_tag_the_status_bar() {
        // The status glyphs only report the name filter, so any extra
        // criterion (type, size, dates, system files, content) shows as
        // a funnel tag on the filter line (issue #97, phase 5).
        let tagged = |def: FilterDef| {
            let mut app = dir_session_state();
            app.active_mut().unwrap().ui.name_filter =
                Some(def.compile().expect("token compiles"));
            buf_text(&render_buf(app))
        };
        let plain = buf_text(&render_buf(dir_session_state()));
        assert!(
            tagged(FilterDef {
                size_min: Some(1),
                ..Default::default()
            })
            .contains('\u{25bd}'),
            "size criterion missing the funnel tag"
        );
        assert!(
            !plain.contains('\u{25bd}'),
            "funnel tag rendered without criteria:\n{plain}"
        );
    }

    #[test]
    fn operation_notice_leads_the_status_bar() {
        // The skipped-newer notice of the last sync run must be visible
        // on the status bar; the skipped entries are absent from the
        // table, so the bar is the only place reporting them.
        let mut app = dir_session_state();
        app.active_mut()
            .unwrap()
            .dir_mut()
            .unwrap()
            .operation_notice =
            Some("sync skipped: 2 newer on target".to_string());
        let text = render(app);
        assert!(
            text.contains("sync skipped: 2 newer on target  |  "),
            "status bar missing the sync skip notice:\n{text}"
        );
        // Without a notice the bar shows only the plain content.
        let calm = render(dir_session_state());
        assert!(
            !calm.contains("sync skipped:"),
            "stale sync notice rendered:\n{calm}"
        );
    }

    #[test]
    fn scan_warnings_lead_the_status_bar_without_a_modal() {
        let mut app = dir_session_state();
        app.active_mut()
            .unwrap()
            .dir_mut()
            .unwrap()
            .add_warnings(vec![
                ScanWarning {
                    provider: "zip `a.zip`".to_string(),
                    entry: "../evil.txt".to_string(),
                },
                ScanWarning {
                    provider: "zip `a.zip`".to_string(),
                    entry: "/etc/passwd".to_string(),
                },
            ]);
        let text = render(app);
        assert!(
            text.contains(
                "warnings (2): provider `zip `a.zip`` skipped rejected entry \
                 `../evil.txt`  |  "
            ),
            "status bar missing the scan warning notice:\n{text}"
        );
        // The warning stays a status-bar notice, not a blocking error
        // dialog.
        assert!(
            !text.contains("Error"),
            "scan warning must not open a modal:\n{text}"
        );
        // A fresh comparison clears the stale warning notice.
        let mut reloaded = dir_session_state();
        reloaded
            .active_mut()
            .unwrap()
            .dir_mut()
            .unwrap()
            .add_warnings(vec![ScanWarning {
                provider: "zip `a.zip`".to_string(),
                entry: "../evil.txt".to_string(),
            }]);
        reloaded.active_mut().unwrap().set_comparison(None);
        let calm = render(reloaded);
        assert!(
            !calm.contains("rejected entry") && !calm.contains("warnings"),
            "stale warning notice rendered:\n{calm}"
        );
    }

    #[test]
    fn quit_armed_renders_the_confirmation_prompt() {
        let mut app = dir_session_state();
        app.quit_armed = true;
        let text = render(app);
        assert!(
            text.contains("Quit?")
                && text.contains("Press Ctrl+C again to quit"),
            "quit prompt missing while a Ctrl+C press is pending:\n{text}"
        );
        // Without a pending press the prompt is gone.
        let calm = render(dir_session_state());
        assert!(
            !calm.contains("Press Ctrl+C again to quit"),
            "quit prompt rendered while disarmed:\n{calm}"
        );
    }

    #[test]
    fn error_modal_shows_the_whole_long_message() {
        // Regression: the error `AlertModal` used the framework default of
        // a fixed six-row box, so a long message was clipped after its two
        // body rows. The dialog now grows with the wrapped message, so its
        // tail stays visible.
        let mut app = dir_session_state();
        app.error_message = Some(format!(
            "Transfer failed: {}code 4711",
            "could not copy file_0123456789 ".repeat(5)
        ));
        let text = render(app);
        assert!(
            text.contains("Error") && text.contains("code 4711"),
            "the tail of the long error message is clipped:\n{text}"
        );
    }

    #[test]
    fn pending_task_renders_the_busy_indicator_in_the_status_bar() {
        let mut app = dir_session_state();
        app.pending_tasks.push("Planning sync");
        let text = render(app);
        // The indicator leads the status bar; the tick stays on its first
        // frame because offscreen rendering has no tokio runtime.
        assert!(
            text.contains(&format!(
                "{} Planning sync\u{2026}",
                SPINNER_FRAMES[0]
            )),
            "busy indicator missing from the status bar:\n{text}"
        );
        // Without a pending task the indicator is gone.
        let idle = render(dir_session_state());
        assert!(
            !idle.contains("Planning sync"),
            "busy indicator rendered without pending work:\n{idle}"
        );
    }

    #[test]
    fn open_menu_renders_the_dropdown_under_its_title() {
        let mut app = dir_session_state();
        app.menu = MenuState::open(0);
        let screen = render(app);
        let rows: Vec<&str> = screen.lines().collect();
        // Row 0 keeps the bar, row 1 is the top border of the box anchored
        // under the "Session" title, row 2 its first item (the
        // new-comparison prompt; "Open…" follows on row 3).
        assert!(rows[0].contains("Session"), "{rows:?}");
        assert!(rows[1].contains('┌'), "{}", rows[1]);
        assert!(rows[2].contains("New comparison\u{2026}"), "{}", rows[2]);
        assert!(rows[2].contains('\u{25b8}'), "{}", rows[2]);
        assert!(rows[3].contains("Open\u{2026}"), "{}", rows[3]);
        // With no open menu the overlay is gone and the view below it shows
        // through again.
        let closed = render(dir_session_state());
        assert!(!closed.contains("Open\u{2026}"), "{closed}");
        assert!(closed.contains("Loading comparison"), "{closed}");
    }

    #[test]
    fn every_open_dropdown_keeps_the_table_panel_visible() {
        // Regression: the closed submenu flyout used to render a childless
        // `Fragment` next to the dropdown, whose default `Fill(1)` height
        // collapsed the main view to a single row while any menu was open.
        // Assert on the panel's bottom border and the status bar row: the
        // top-centered empty message may legitimately sit under a
        // dropdown, rows below it must not.
        for bar_index in 0..menu::MENUS.len() {
            let mut app = dir_session_state();
            app.menu = MenuState::open(bar_index);
            let text = render(app);
            let title = menu::MENUS[bar_index].title;
            assert!(
                text.contains('└') && text.contains("No data"),
                "table panel collapsed with the {title} dropdown \
                 open:\n{text}",
            );
        }
    }

    /// Dir session whose single entry exists on both sides, so the transfer
    /// dialog has a target and every option key applies to it.
    fn sides_state(op: TransferOp) -> AppState {
        let local = LocalEndpoints::new();
        let info = |name: &str| EntryInfo {
            name: name.into(),
            path: name.into(),
            is_dir: false,
            ..Default::default()
        };
        let mut session = SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        );
        session.set_comparison(Some(DirComparison {
            entries: vec![DirEntry {
                name: "both.txt".into(),
                status: DirEntryStatus::LeftNewer,
                left: Some(info("both.txt")),
                right: Some(info("both.txt")),
                center: None,
                sub_entries: None,
                name_conflict: false,
            }],
            ..Default::default()
        }));
        session.ui.table_state.select(Some(0));
        session.ui.mode = SessionMode::Transfer { op };
        let mut app = AppState::new();
        app.add_session(session);
        app
    }

    /// The row of the rendered screen containing `needle`.
    fn row_with<'a>(screen: &'a str, needle: &str) -> &'a str {
        screen
            .lines()
            .find(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} not on screen:\n{screen}"))
    }

    /// Dir session whose single entry is a left-only orphan, selected,
    /// with the File menu open on submenu parent `parent` and its flyout
    /// showing. Also returns the flyout's screen rect, computed exactly
    /// like the App shell computes it for the directory view bar.
    fn orphan_file_menu_state(parent: &str) -> (AppState, Rect) {
        let local = LocalEndpoints::new();
        let info = |name: &str| EntryInfo {
            name: name.into(),
            path: name.into(),
            is_dir: false,
            ..Default::default()
        };
        let mut session = SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        );
        session.set_comparison(Some(DirComparison {
            entries: vec![DirEntry {
                name: "left.txt".into(),
                status: DirEntryStatus::LeftOrphan,
                left: Some(info("left.txt")),
                right: None,
                center: None,
                sub_entries: None,
                name_conflict: false,
            }],
            ..Default::default()
        }));
        session.ui.table_state.select(Some(0));
        let mut app = AppState::new();
        app.add_session(session);
        let item = menu::MENUS[1]
            .entries
            .iter()
            .position(|entry| {
                matches!(entry,
                    MenuEntry::SubMenu { label, .. } if *label == parent)
            })
            .expect("File submenu parent");
        app.menu = Some(MenuState {
            bar_index: 1,
            item,
            sub: Some(0),
        });
        let bar = menu::bar_indices(Some(MenuView::Dir));
        let titles: Vec<Line<'static>> =
            bar.iter().map(|&i| menu_title(&menu::MENUS[i])).collect();
        let bar_pos = bar.iter().position(|&i| i == 1).expect("File on bar");
        let def = &menu::MENUS[1];
        let rect = dropdown_rect(
            &titles,
            def,
            bar_pos,
            BAR_ORIGIN,
            None,
            None,
            &CopyOptions::default(),
        );
        let children = def.entries[item].children().expect("submenu children");
        let fly = flyout_rect(
            children,
            item,
            rect,
            None,
            None,
            &CopyOptions::default(),
        );
        (app, fly)
    }

    #[test]
    fn transfer_submenu_rows_dim_choices_the_selection_denies() {
        let palette = cocomo_palette();
        // A left-only orphan has no right side, so every File transfer
        // choice that reads from or deletes the right side must render
        // dimmed, exactly like the `c`/`d`/`v` dialog dims its options.
        // `(submenu parent, flyout child row, first label cell)`.
        for (parent, child, first) in [
            ("Copy", 1_u16, "R"),
            ("Move", 1, "R"),
            ("Delete", 1, "R"),
            ("Delete", 2, "B"),
        ] {
            let (app, fly) = orphan_file_menu_state(parent);
            let buf = render_buf(app);
            let (x, y) = (fly.x + 3, fly.y + 1 + child);
            assert_eq!(
                buf[(x, y)].symbol(),
                first,
                "unexpected {parent} flyout row:\n{}",
                buf_text(&buf)
            );
            assert_eq!(
                buf[(x, y)].style().fg,
                Some(palette.fg_dim),
                "{parent} offers a choice the left-only selection cannot run \
                 without dimming it:\n{}",
                buf_text(&buf)
            );
        }
        // The choices the orphan does support stay lit; the first child
        // row is the highlighted current one, so only its fg is checked.
        for parent in ["Copy", "Move", "Delete"] {
            let (app, fly) = orphan_file_menu_state(parent);
            let buf = render_buf(app);
            let (x, y) = (fly.x + 3, fly.y + 1);
            assert_eq!(buf[(x, y)].symbol(), "L");
            assert_ne!(
                buf[(x, y)].style().fg,
                Some(palette.fg_dim),
                "the supported first choice of {parent} rendered dimmed:\n{}",
                buf_text(&buf)
            );
        }
    }

    #[test]
    fn welcome_screen_dims_every_transfer_choice() {
        let palette = cocomo_palette();
        // Without a session there is no selection, so every per-entry
        // transfer command is denied and its row dims: both children of
        // `File ▸ Copy` and, with all children dimmed, the parent row.
        let item = menu::MENUS[1]
            .entries
            .iter()
            .position(|entry| {
                matches!(entry,
                    MenuEntry::SubMenu { label, .. } if *label == "Copy")
            })
            .expect("File submenu parent");
        let mut app = AppState::new();
        app.menu = Some(MenuState {
            bar_index: 1,
            item,
            sub: Some(0),
        });
        // Geometry as the App shell computes it for the welcome bar.
        let bar = menu::bar_indices(None);
        let titles: Vec<Line<'static>> =
            bar.iter().map(|&i| menu_title(&menu::MENUS[i])).collect();
        let bar_pos = bar.iter().position(|&i| i == 1).expect("File on bar");
        let def = &menu::MENUS[1];
        let children = def.entries[item].children().expect("Copy children");
        let rect = dropdown_rect(
            &titles,
            def,
            bar_pos,
            BAR_ORIGIN,
            None,
            None,
            &CopyOptions::default(),
        );
        let fly = flyout_rect(
            children,
            item,
            rect,
            None,
            None,
            &CopyOptions::default(),
        );
        let buf = render_buf(app);
        let dimmed = |x: u16, y: u16| {
            assert_eq!(
                buf[(x, y)].style().fg,
                Some(palette.fg_dim),
                "the row at ({x}, {y}) is available without a session:\n{}",
                buf_text(&buf)
            );
        };
        assert_eq!(buf[(fly.x + 3, fly.y + 1)].symbol(), "L");
        dimmed(fly.x + 3, fly.y + 1);
        assert_eq!(buf[(fly.x + 3, fly.y + 2)].symbol(), "R");
        dimmed(fly.x + 3, fly.y + 2);
        let parent = (rect.x + 3, rect.y + 1 + item as u16);
        assert_eq!(buf[parent].symbol(), "C");
        dimmed(parent.0, parent.1);
    }

    #[test]
    fn transfer_dialog_lists_every_option_with_its_key_code() {
        let screen = render(sides_state(TransferOp::Copy));
        // All four options are listed, each labelled with its bracketed
        // accelerator, and the shared hint line explains the navigation.
        assert!(screen.contains("Copy"), "{screen}");
        for key in ["[l]", "[r]", "[b]", "[Esc]"] {
            assert!(screen.contains(key), "missing {key:?}:\n{screen}");
        }
        assert!(screen.contains("left \u{2192} right"), "{screen}");
        assert!(screen.contains("j/k select"), "{screen}");
        assert!(screen.contains("Enter confirm"), "{screen}");
        // The first option the selection activates carries the cursor and
        // previews its effect; the change summary of that option is listed
        // below the options.
        let cursor_row = row_with(&screen, "left \u{2192} right");
        assert!(cursor_row.contains('\u{25b8}'), "{cursor_row}");
        assert!(cursor_row.contains("(1 file)"), "{cursor_row}");
        assert!(
            screen.contains("copy left \u{2192} right: 1 file"),
            "{screen}"
        );
        assert!(screen.contains("both.txt"), "{screen}");
        // A delete offers `both` under the same key code.
        let deleted = render(sides_state(TransferOp::Delete));
        assert!(deleted.contains("Delete") && deleted.contains("[b]"));
        // A move offers the same arrows and previews the move as its
        // effect.
        let moved = render(sides_state(TransferOp::Move));
        assert!(moved.contains("Move"), "{moved}");
        assert!(moved.contains("left \u{2192} right"), "{moved}");
        assert!(
            moved.contains("move left \u{2192} right: 1 file"),
            "{moved}"
        );
    }

    #[test]
    fn sync_confirm_modal_offers_the_two_decisions() {
        let mut app = dir_session_state();
        {
            let session = app.active_mut().unwrap();
            session.dir_mut().unwrap().pending_sync =
                Some(SyncResult::default());
            session.ui.mode = SessionMode::SyncConfirm;
        }
        let screen = render(app);
        assert!(screen.contains("node"), "{screen}");
        assert!(screen.contains("y/Enter confirm"), "{screen}");
        assert!(screen.contains("n/Esc cancel"), "{screen}");
        // Rejecting leaves the modal rendered nowhere.
        let closed = render(dir_session_state());
        assert!(!closed.contains("y/Enter"), "{closed}");
    }

    #[test]
    fn sync_confirm_modal_lists_the_planned_changes() {
        let mut app = dir_session_state();
        {
            let session = app.active_mut().unwrap();
            session.dir_mut().unwrap().pending_sync = Some(SyncResult {
                planned: vec![
                    TransferItem::new(
                        TransferAction::CopyRight,
                        "a.txt".into(),
                        false,
                        "a.txt".into(),
                    ),
                    TransferItem::new(
                        TransferAction::DeleteRight,
                        "b.txt".into(),
                        false,
                        "b.txt".into(),
                    ),
                ],
                ..Default::default()
            });
            session.ui.mode = SessionMode::SyncConfirm;
        }
        let screen = render(app);
        // The grouped summary names the concrete change once per group,
        // with the delete group leading the copy group.
        assert!(
            screen.contains("copy left \u{2192} right: 1 file"),
            "{screen}"
        );
        assert!(screen.contains("delete right: 1 file"), "{screen}");
        // The path rows sit indented under their own group: the `b.txt`
        // delete row directly below the delete summary, the `a.txt` copy
        // row directly below the copy summary.
        let delete_row = row_with(&screen, "delete right: 1 file");
        let copy_row = row_with(&screen, "copy left \u{2192} right: 1 file");
        let rows: Vec<&str> = screen.lines().collect();
        let delete_idx = rows.iter().position(|r| *r == delete_row).unwrap();
        let copy_idx = rows.iter().position(|r| *r == copy_row).unwrap();
        assert!(
            delete_idx < copy_idx,
            "delete group must lead the copy group:\n{screen}"
        );
        assert!(rows[delete_idx + 1].contains("b.txt"), "{screen}");
        assert!(rows[copy_idx + 1].contains("a.txt"), "{screen}");
        assert!(screen.contains("y/Enter confirm"), "{screen}");
    }

    #[test]
    fn session_browser_lists_the_saved_sessions() {
        let mut app = dir_session_state();
        app.session_browser = Some(vec!["alpha".into(), "beta".into()]);
        let screen = render(app);
        assert!(screen.contains("alpha"), "{screen}");
        assert!(screen.contains("beta"), "{screen}");
        assert!(screen.contains("Enter load"), "{screen}");
        assert!(screen.contains("n new"), "{screen}");
        assert!(row_with(&screen, "alpha").contains('\u{25b8}'));
    }

    #[test]
    fn session_browser_placeholders_while_the_list_is_empty() {
        // The browser is app-level: it renders without any session, too.
        let mut app = AppState::new();
        app.session_browser = Some(Vec::new());
        let screen = render(app);
        assert!(screen.contains("No saved sessions yet."), "{screen}");
        assert!(!screen.contains('\u{25b8}'), "{screen}");
    }

    /// A listing with a fixed timestamp for render assertions.
    fn snapshot_listing(root: &str) -> crate::snapshot_model::SnapshotListing {
        use chrono::{Local, TimeZone};
        crate::snapshot_model::SnapshotListing {
            path: format!("/snaps/{root}.snap").into(),
            id: "11111111-2222-4333-8444-555555555555".into(),
            created_at: Local
                .with_ymd_and_hms(2026, 12, 20, 9, 30, 0)
                .unwrap(),
            provider: "file".into(),
            root: root.into(),
            labels: vec!["before-deploy".into()],
            entry_count: 7,
        }
    }

    #[test]
    fn snapshot_browser_lists_the_snapshots_newest_first() {
        let mut app = AppState::new();
        let mut older = snapshot_listing("/srv/older");
        older.created_at -= chrono::Duration::hours(24);
        app.snapshot_browser =
            Some(vec![snapshot_listing("/srv/newer"), older]);
        let screen = render(app);
        assert!(screen.contains("Snapshots"), "{screen}");
        assert!(screen.contains("/srv/newer"), "{screen}");
        assert!(screen.contains("/srv/older"), "{screen}");
        // The rows carry the short id and the hint column; the first row
        // is the newest, seeded with the cursor.
        let newer_row = row_with(&screen, "/srv/newer");
        assert!(newer_row.contains("11111111"), "{newer_row}");
        assert!(newer_row.contains('\u{25b8}'), "{newer_row}");
        assert!(newer_row.contains("file \u{b7} 7 items"), "{newer_row}");
        assert!(screen.contains("Enter compare"), "{screen}");
        assert!(screen.contains("Esc cancel"), "{screen}");
    }

    #[test]
    fn snapshot_browser_placeholders_while_the_list_is_empty() {
        // Like the session browser the listing arrives asynchronously, so
        // the modal opens with a placeholder and no cursor row.
        let mut app = AppState::new();
        app.snapshot_browser = Some(Vec::new());
        let screen = render(app);
        assert!(screen.contains("No snapshots yet"), "{screen}");
        assert!(!screen.contains('\u{25b8}'), "{screen}");
    }

    #[test]
    fn snapshot_diff_modal_shows_the_change_rows_and_summary() {
        use cocomo_lib::SnapshotEntryStatus;

        use crate::snapshot_model::{
            SnapshotDiff, SnapshotDiffCounts, SnapshotDiffRow,
            SnapshotDiffView,
        };
        let mut app = AppState::new();
        app.snapshot_diff = Some(SnapshotDiffView::new(
            snapshot_listing("/srv/data"),
            SnapshotDiff {
                rows: vec![
                    SnapshotDiffRow {
                        status: SnapshotEntryStatus::Modified,
                        path: "notes.txt".into(),
                        snapshot_size: Some(1024),
                        live_size: Some(2048),
                    },
                    SnapshotDiffRow {
                        status: SnapshotEntryStatus::Deleted,
                        path: "gone.txt".into(),
                        snapshot_size: Some(7),
                        live_size: None,
                    },
                ],
                counts: SnapshotDiffCounts {
                    modified: 1,
                    deleted: 1,
                    unchanged: 5,
                    ..Default::default()
                },
            },
        ));
        let screen = render(app);
        assert!(screen.contains("Snapshot Comparison"), "{screen}");
        // The header names the compared snapshot's provider and root.
        assert!(screen.contains("file:/srv/data"), "{screen}");
        assert!(screen.contains("notes.txt"), "{screen}");
        assert!(screen.contains("modified"), "{screen}");
        assert!(screen.contains("deleted"), "{screen}");
        // A deleted entry shows an em-dash-style placeholder on the live
        // side; the sizes render human-readable.
        assert!(screen.contains("1.0K"), "{screen}");
        assert!(screen.contains("2.0K"), "{screen}");
        // The footer summarizes the classes; the first row is selected.
        assert!(
            screen.contains("1 modified \u{b7} 1 deleted \u{b7} 5 unchanged"),
            "{screen}"
        );
        assert!(screen.contains("Esc close"), "{screen}");
    }

    #[test]
    fn snapshot_diff_modal_placeholders_without_changes() {
        use crate::snapshot_model::{SnapshotDiff, SnapshotDiffView};
        let mut app = AppState::new();
        app.snapshot_diff = Some(SnapshotDiffView::new(
            snapshot_listing("/srv/data"),
            SnapshotDiff::default(),
        ));
        let screen = render(app);
        assert!(
            screen.contains("The snapshot matches the live tree."),
            "{screen}"
        );
        assert!(screen.contains("No changes."), "{screen}");
    }

    #[test]
    fn settings_modal_shows_the_values_and_toggle_keys() {
        let mut app = dir_session_state();
        app.active_mut().unwrap().ui.mode = SessionMode::Settings;
        let screen = render(app);
        assert!(screen.contains("Compare content"), "{screen}");
        assert!(screen.contains("Hide identical"), "{screen}");
        assert!(screen.contains("Enter toggle"), "{screen}");
        assert!(row_with(&screen, "Compare content").contains('\u{25b8}'));
    }

    #[test]
    fn shortcuts_overlay_lists_the_generated_sections() {
        let mut app = dir_session_state();
        app.show_shortcuts = true;
        let screen = render(app);
        // The first section is visible at the top of the scrollable body:
        // title, section header, and one of its key labels.
        assert!(screen.contains("Keyboard shortcuts"), "{screen}");
        assert!(screen.contains("General"), "{screen}");
        assert!(screen.contains("Ctrl+W"), "{screen}");
        assert!(screen.contains("Esc / F1 close"), "{screen}");
        // Closed by default: the same session without the flag shows no
        // overlay and the view below it stays visible.
        let closed = render(dir_session_state());
        assert!(!closed.contains("Keyboard shortcuts"), "{closed}");
        assert!(closed.contains("Loading comparison"), "{closed}");
    }

    #[test]
    fn info_modal_lists_the_folder_summary() {
        let mut app = dir_session_state();
        {
            let session = app.active_mut().unwrap();
            let info = |name: &str| EntryInfo {
                name: name.into(),
                path: name.into(),
                ..Default::default()
            };
            let entry =
                |name: &str, status, left: bool, right: bool| DirEntry {
                    name: name.into(),
                    status,
                    left: left.then(|| info(name)),
                    right: right.then(|| info(name)),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                };
            session.set_comparison(Some(DirComparison {
                entries: vec![
                    entry("same.txt", DirEntryStatus::Equal, true, true),
                    entry("newer.txt", DirEntryStatus::LeftNewer, true, true),
                    entry(
                        "extra.txt",
                        DirEntryStatus::RightOrphan,
                        false,
                        true,
                    ),
                ],
                ..Default::default()
            }));
            session.ui.mode = SessionMode::Info;
        }
        let screen = render(app);
        assert!(screen.contains("Session info"), "{screen}");
        assert!(
            row_with(&screen, "Left:").contains("/left"),
            "pair paths missing:\n{screen}"
        );
        assert!(
            screen.contains("Entries: 3 (3 files, 0 directories)"),
            "{screen}"
        );
        assert!(screen.contains("Identical: 1"), "{screen}");
        assert!(screen.contains("Different: 1"), "{screen}");
        assert!(screen.contains("Orphans: 1"), "{screen}");
        assert!(
            screen.contains("Filters: same, different, orphans"),
            "{screen}"
        );
        assert!(screen.contains("Hidden items: shown"), "{screen}");
        assert!(!screen.contains("Name filter"), "{screen}");
        assert!(
            screen.contains("Enter close") && screen.contains("Esc close"),
            "closing hints missing:\n{screen}"
        );
        // Closed by default: the main view shows through again.
        let closed = render(dir_session_state());
        assert!(!closed.contains("Session info"), "{closed}");
        assert!(closed.contains("Loading comparison"), "{closed}");
    }

    #[test]
    fn info_modal_reports_the_unloaded_state_and_active_filters() {
        let mut app = dir_session_state();
        {
            let session = app.active_mut().unwrap();
            let dir = session.dir_mut().unwrap();
            // `Unresolvable` is part of the different umbrella, so it
            // must be in the mask for the group to read as shown.
            dir.display.show_statuses = DirEntryStatus::DIFFERENT
                | DirEntryStatus::Unresolvable
                | DirEntryStatus::ORPHAN;
            dir.display.show_hidden = false;
            session.ui.name_filter = Some(
                FilterDef {
                    pattern: "re:^log".into(),
                    file_type: FileTypeFilter::Files,
                    size_min: Some(1024),
                    content: Some("TODO".into()),
                    ..Default::default()
                }
                .compile()
                .expect("token compiles"),
            );
            session.ui.mode = SessionMode::Info;
        }
        let screen = render(app);
        assert!(screen.contains("Comparison: not loaded yet"), "{screen}");
        assert!(screen.contains("Filters: different, orphans"), "{screen}");
        assert!(screen.contains("Hidden items: hidden"), "{screen}");
        assert!(screen.contains("Name: re:^log"), "{screen}");
        assert!(screen.contains("Type: files"), "{screen}");
        assert!(screen.contains("Size: 1.0K.."), "{screen}");
        assert!(screen.contains("Content: /TODO/"), "{screen}");
    }

    /// Text session over a diff with one changed and one inserted line,
    /// surrounded by identical context lines.
    fn text_session_state() -> AppState {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        let left = "alpha\nbeta\ngamma\ndelta".to_string();
        let right = "alpha\nBETA\ngamma\ndelta\nepsilon".to_string();
        let rules = TextRules::default();
        let diff = compare_texts(
            &left,
            &right,
            &rules.compare_settings(&Grammar::plain_text()),
        );
        app.add_session(SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/b.txt"),
            diff,
            Grammar::plain_text(),
            TextSource { left, right, rules },
        ));
        app
    }

    #[test]
    fn hidden_chunk_groups_leave_the_viewport() {
        // Unfiltered, every chunk group reaches the rendered list.
        let all = render(text_session_state());
        for line in ["alpha", "BETA", "gamma", "epsilon"] {
            assert!(all.contains(line), "{line} missing:\n{all}");
        }

        // Hiding the identical chunks drops their rows from the list while
        // the differences stay put.
        let mut app = text_session_state();
        app.active_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Equal);
        let screen = render(app);
        assert!(!screen.contains("alpha"), "{screen}");
        assert!(!screen.contains("gamma"), "{screen}");
        assert!(
            screen.contains("BETA") && screen.contains("epsilon"),
            "{screen}"
        );

        // Hiding the changed chunks as well takes the changed line out and
        // keeps the inserted one, whose own group is still shown. The row
        // memo has to notice the mask change, otherwise the rows built for
        // the previous mask would keep rendering.
        let mut app = text_session_state();
        app.active_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Equal);
        app.active_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Different);
        let screen = render(app);
        assert!(!screen.contains("BETA"), "{screen}");
        assert!(screen.contains("epsilon"), "{screen}");
    }

    #[test]
    fn info_modal_lists_the_text_stats() {
        let mut app = text_session_state();
        app.active_mut().unwrap().ui.mode = SessionMode::Info;
        let screen = render(app);
        assert!(screen.contains("Left lines:  4"), "{screen}");
        assert!(screen.contains("Right lines: 5"), "{screen}");
        assert!(screen.contains("Difference sections: 2"), "{screen}");
        assert!(screen.contains("Inserted lines: 1"), "{screen}");
        assert!(screen.contains("Deleted lines: 0"), "{screen}");
        assert!(screen.contains("Changed lines: 1"), "{screen}");
        // The folder-only rows stay away from a text session.
        assert!(!screen.contains("Identical:"), "{screen}");
    }

    #[test]
    fn export_patch_modal_shows_the_destination_input() {
        let mut app = text_session_state();
        app.active_mut().unwrap().ui.mode = SessionMode::ExportPatch {
            draft: Box::new(ExportPatchDraft {
                destination: "out.patch".to_string(),
                cursor: 9,
                error: Some("Enter an output path.".to_string()),
            }),
        };
        let screen = render(app);
        assert!(screen.contains("Export patch"), "{screen}");
        assert!(screen.contains("out.patch"), "{screen}");
        assert!(screen.contains("Enter an output path."), "{screen}");
        assert!(screen.contains("Enter"), "{screen}");
    }

    #[test]
    fn apply_patch_modal_shows_the_side_and_path_inputs() {
        let mut app = text_session_state();
        app.active_mut().unwrap().ui.mode = SessionMode::ApplyPatch {
            draft: Box::new(ApplyPatchDraft {
                patch_path: "fix.patch".to_string(),
                cursor: 9,
                side: TextSide::Right,
                focus_path: true,
                error: Some("Enter a patch file path.".to_string()),
            }),
        };
        let screen = render(app);
        assert!(screen.contains("Apply patch"), "{screen}");
        assert!(screen.contains("fix.patch"), "{screen}");
        // The side selector renders both options with the right side
        // selected.
        assert!(screen.contains("left"), "{screen}");
        assert!(screen.contains("right"), "{screen}");
        assert!(screen.contains("Enter a patch file path."), "{screen}");
        assert!(screen.contains("Esc"), "{screen}");
    }
}

#[cfg(test)]
mod menu_mouse_tests {
    use cocomo_lib::CopyOptions;

    use super::*;
    use crate::{menu::MENUS, state::AppState};

    fn titles() -> Vec<Line<'static>> {
        MENUS.iter().map(menu_title).collect()
    }

    /// The visible bar for the welcome screen (the full table).
    fn bar() -> Vec<usize> {
        menu::bar_indices(None)
    }

    #[test]
    fn a_click_on_a_title_toggles_its_dropdown() {
        let titles = titles();
        let bar = bar();
        let mut exits = 0;
        let mut exit = || exits += 1;
        APP_STATE.set(AppState::new());
        // Tabs pad each title by one cell, so "File" (index 1) spans
        // x=12..=17 and the bar ends (after "Help") at x=67.
        menu_mouse(Position { x: 14, y: 0 }, &titles, &bar, &None, &mut exit);
        assert_eq!(
            APP_STATE.state().read().menu.map(|m| m.bar_index),
            Some(1)
        );
        // A second click on the same title closes the dropdown...
        menu_mouse(Position { x: 14, y: 0 }, &titles, &bar, &None, &mut exit);
        assert_eq!(APP_STATE.state().read().menu, None);
        // ...and so does a click on the rest of the bar.
        menu_mouse(Position { x: 14, y: 0 }, &titles, &bar, &None, &mut exit);
        menu_mouse(Position { x: 80, y: 0 }, &titles, &bar, &None, &mut exit);
        assert_eq!(APP_STATE.state().read().menu, None);
        assert_eq!(exits, 0);
    }

    #[test]
    fn a_click_on_a_row_confirms_it() {
        let titles = titles();
        let bar = bar();
        let mut exits = 0;
        let mut exit = || exits += 1;
        APP_STATE.set(AppState::new());
        // "Help" is the last menu and its first item toggles the help bar.
        let help = MENUS.len() - 1;
        let menu = MenuState::open(help).unwrap();
        let rect = dropdown_rect(
            &titles,
            &MENUS[menu.bar_index],
            menu.bar_index,
            BAR_ORIGIN,
            None,
            None,
            &CopyOptions::default(),
        );
        let dropdown = Some((menu, rect, None));
        APP_STATE.state().write().menu = Some(menu);
        menu_mouse(
            Position {
                x: rect.x + 2,
                y: rect.y + 1,
            },
            &titles,
            &bar,
            &dropdown,
            &mut exit,
        );
        {
            let state = APP_STATE.state();
            let app = state.read();
            assert!(app.show_help, "the help item did not run");
            assert_eq!(app.menu, None);
        }
        // The quit row of the Session menu hands the exit request to the
        // shell instead of running a command.
        let menu = MenuState::open(0).unwrap();
        let rect = dropdown_rect(
            &titles,
            &MENUS[menu.bar_index],
            menu.bar_index,
            BAR_ORIGIN,
            None,
            None,
            &CopyOptions::default(),
        );
        let dropdown = Some((menu, rect, None));
        APP_STATE.set(AppState::new());
        APP_STATE.state().write().menu = Some(menu);
        // The quit row is the last entry of the Session menu; address it
        // by its position in the table (each entry, separators included,
        // occupies one content row below the box's top border) so menu
        // changes cannot silently shift the click.
        let quit_row = MENUS[0]
            .entries
            .iter()
            .position(|e| e.cmd() == Some(Cmd::Quit))
            .unwrap();
        menu_mouse(
            Position {
                x: rect.x + 2,
                y: rect.y + 1 + quit_row as u16,
            },
            &titles,
            &bar,
            &dropdown,
            &mut exit,
        );
        assert_eq!(exits, 1);
        assert_eq!(APP_STATE.state().read().menu, None);
    }

    #[test]
    fn a_click_outside_the_rows_only_closes_the_dropdown() {
        let titles = titles();
        let bar = bar();
        let mut exits = 0;
        let mut exit = || exits += 1;
        APP_STATE.set(AppState::new());
        let menu = MenuState::open(0).unwrap();
        let rect = dropdown_rect(
            &titles,
            &MENUS[menu.bar_index],
            menu.bar_index,
            BAR_ORIGIN,
            None,
            None,
            &CopyOptions::default(),
        );
        let dropdown = Some((menu, rect, None));
        APP_STATE.state().write().menu = Some(menu);
        // The top border row is not an item, and neither is the area right
        // of the box.
        for pos in [
            Position {
                x: rect.x + 2,
                y: rect.y,
            },
            Position {
                x: rect.x + rect.width + 1,
                y: rect.y + 1,
            },
        ] {
            menu_mouse(pos, &titles, &bar, &dropdown, &mut exit);
            assert_eq!(APP_STATE.state().read().menu, None);
            APP_STATE.state().write().menu = Some(menu);
        }
        // The help bar stayed untouched, i.e. no item ran.
        assert!(!APP_STATE.state().read().show_help);
        assert_eq!(exits, 0);
    }
}
