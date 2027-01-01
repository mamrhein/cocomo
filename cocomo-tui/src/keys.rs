// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Single source of truth for key bindings.
//!
//! The [`KEYMAP`] table maps (key, scope) pairs to [`Cmd`] values and to
//! their help-bar labels, so dispatch and documentation cannot drift apart.
//! Scopes partition key ownership: [`KeyScope::Global`] bindings belong to
//! the App shell, [`KeyScope::DirNormal`] and [`KeyScope::TextNormal`]
//! bindings to the two session views, [`KeyScope::Menu`] to an open menu
//! dropdown, [`KeyScope::Dialog`] to the open
//! transfer dialog, [`KeyScope::FilterPanel`], [`KeyScope::SessionBrowser`],
//! [`KeyScope::SnapshotBrowser`],
//! [`KeyScope::Settings`] and [`KeyScope::Report`] to the modal panels,
//! [`KeyScope::SyncConfirm`] to the sync approval modal,
//! [`KeyScope::SaveOverwrite`] to the save-overwrite prompt,
//! and [`KeyScope::Editing`] is the root-layer fallback while a text-entry
//! mode is active.
//!
//! [`handle_session_key`] is pure with respect to the global state: it
//! mutates only the [`SessionView`] passed in and reports key ownership
//! through its return value — `None` means the key is unbound, so the
//! caller can return `EventResult::Ignored` instead of swallowing the key.
//! Rendering is done by the ratatui-kit components in `ui/`.

use std::path::PathBuf;

use cocomo_lib::{DirEntryStatus, SyncOperation, TextOp, apply_text_op};
use ratatui_kit::{
    components::{
        ShortcutInfo, ShortcutInfoSection,
        tui_input::{Input, InputRequest},
    },
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    ratatui::{
        style::{Modifier, Style},
        text::{Line, Span},
    },
};

use crate::{
    diff_model::diff_group_starts,
    state::{
        ApplyPatchDraft, ChunkFilter, ExportPatchDraft, FilterDef,
        FilterDraft, FilterFocus, FilterRow, NewSessionDraft, NewSessionFocus,
        ReportDraft, ReportFocus, ReportSelection, SessionAction,
        SessionContent, SessionMode, SessionView, StatusFilter, TextSide,
        TransferChoice, TransferOp, transferable_sides,
    },
};

/// Shorthand for an unmodified key binding.
const NONE: KeyModifiers = KeyModifiers::NONE;
/// Shorthand for a Ctrl binding.
const CTRL: KeyModifiers = KeyModifiers::CONTROL;
/// Shorthand for an Alt binding.
const ALT: KeyModifiers = KeyModifiers::ALT;

/// Which handler owns a binding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeyScope {
    /// The App shell: tab management, menu navigation, quit.
    Global,
    /// The welcome screen (no active session). `n` opens the
    /// new-comparison prompt; every other key falls through to the
    /// shell's global bindings.
    Welcome,
    /// A directory-comparison session in normal mode.
    DirNormal,
    /// A text-comparison session in normal mode.
    TextNormal,
    /// A menu dropdown is open. The App shell routes keys here first
    /// while [`crate::state::AppState::menu`] is `Some`; the navigation
    /// keys live in this table so they stay documented, and the shell
    /// claims every other key so lower handlers cannot react behind the
    /// dropdown.
    Menu,
    /// Any session while a text-entry mode is active. The input components
    /// capture keys in their own layers; this scope is only the root-layer
    /// fallback that cancels the mode.
    Editing,
    /// The transfer dialog is open. Its accelerators live here so they stay
    /// documented in the table; navigation and `Enter` are owned by the
    /// dialog's `OptionList` component and deliberately not listed.
    Dialog,
    /// The filter panel modal is open. `Enter` applies, `Tab` moves the
    /// focus; keys the focused child widget owns (text editing, `Space` on
    /// the status list) are deliberately not listed.
    FilterPanel,
    /// The session browser modal is open. `j`/`k`/`Enter` are owned by its
    /// `OptionList` child and deliberately not listed.
    SessionBrowser,
    /// The snapshot browser modal is open. `j`/`k`/`Enter` are owned by
    /// its `OptionList` child and deliberately not listed.
    SnapshotBrowser,
    /// The connection profile manager is open (issue #178). Its list and
    /// editor rows share the navigation keys; text editing belongs to the
    /// focused field and is deliberately not listed.
    Profiles,
    /// A snapshot comparison result is displayed full-screen. This scope
    /// owns `Esc`/`q` (close) and the row and page moves over the change
    /// rows (`j`/`k`, the arrows, `Home`/`End`, `PageUp`/`PageDown`).
    SnapshotDiff,
    /// The new-comparison prompt is open. `Tab` switches the focused
    /// buffer; the editing keys belong to the focused `Input` and are
    /// deliberately not listed.
    NewSession,
    /// The settings modal is open. `Enter` toggles the highlighted entry
    /// through its `OptionList` child and is deliberately not listed.
    Settings,
    /// The session info modal is open. `Enter` and `Esc` both close it;
    /// neither is labelled in the keymap, as the modal's own hint line
    /// documents them.
    SessionInfo,
    /// The sync approval modal is open. `y`/`Enter` execute the planned
    /// batch, `n` and `Esc` reject it; the scroll keys (`j`/`k`, the arrow
    /// keys, `PageUp`/`PageDown`, `Home`/`End`) are owned by its
    /// `ScrollView` child and deliberately not listed.
    SyncConfirm,
    /// The content-edit confirmation modal is open. `y`/`Enter` write the
    /// staged edit back to the files, `n` and `Esc` discard it.
    TextConfirm,
    /// The save-overwrite prompt is open. `y` replaces the saved session,
    /// `n` and `Esc` take the name back to the input instead; `j`/`k`/
    /// `Enter` are owned by its `OptionList` child and deliberately not
    /// listed.
    SaveOverwrite,
    /// The report modal is open. `Enter` generates from every section but
    /// the format list (where the `Select` child owns it) and is handled
    /// dynamically, so it is deliberately not listed.
    Report,
    /// The export-patch modal is open (Phase 1 of issue #94). `Enter`
    /// exports to the destination path and is handled dynamically, so it
    /// is deliberately not listed.
    PatchModal,
}

/// The command a [`KeyBinding`] performs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    // -- Global scope: executed by the App shell. --
    /// Close the active tab (quit when it was the last one).
    CloseTab,
    /// Close every open tab, landing on the welcome screen (menu-only;
    /// never bound to a key, and explicitly not a quit).
    CloseAllSessions,
    /// Open the new-comparison prompt (`n` on the welcome screen; Session
    /// menu). App-level: the prompt works without an active session.
    StartNewSession,
    /// Save every open session as the persisted workspace (`W`).
    SaveWorkspace,
    /// Replace the open tabs with the persisted workspace (`Ctrl+R`).
    RestoreWorkspace,
    /// Switch to the next tab, or the previous one with Shift.
    SwitchTab,
    /// Open the menu at the given bar index (`Alt+<accel>`; a test keeps
    /// the bindings in sync with [`crate::menu::MENUS`]).
    MenuOpen(usize),
    /// Select the previous menu on the bar.
    MenuPrev,
    /// Select the next menu on the bar.
    MenuNext,
    /// Quit the application.
    Quit,
    /// Toggle the bottom help bar.
    ToggleHelp,
    /// Toggle the shortcut overlay (`F1`).
    ToggleShortcuts,
    // -- App-level Options menu toggles: executed by the controller's
    //    menu confirmation, never by a key binding or `execute`. They
    //    flip one entry of the global comparison or copy defaults and
    //    persist them to the shared `config.toml`.
    /// Toggle the global "Follow links" comparison default.
    ToggleFollowLinks,
    /// Toggle the global `preserve_links` copy default.
    ToggleCopyPreserveLinks,
    /// Toggle the global `preserve_mode` copy default.
    ToggleCopyPreserveMode,
    /// Toggle the global `preserve_timestamps` copy default.
    ToggleCopyPreserveTimestamps,
    // -- Session scopes: executed by `execute`. --
    /// Move the selection one row down.
    NextRow,
    /// Move the selection one row up.
    PrevRow,
    /// Move the selection one page down (modal row lists).
    NextPage,
    /// Move the selection one page up (modal row lists).
    PrevPage,
    /// Select the first row.
    FirstRow,
    /// Select the last row.
    LastRow,
    /// Open the filter panel modal (`f`).
    OpenFilterPanel,
    /// Toggle the visibility of hidden (dot-prefixed) entries.
    ToggleHidden,
    /// Show every status class and hidden entries (View menu "show
    /// all").
    ShowAllFilters,
    /// Toggle content comparison.
    ToggleCompareContent,
    /// Plan the sync (dry-run), then confirm its execution (`S`).
    Sync,
    /// Mirror the left panel onto the right (delete extras on the
    /// right), after a confirmation dialog.
    SyncLeftRight,
    /// Mirror the right panel onto the left (delete extras on the
    /// left), after a confirmation dialog.
    SyncRightLeft,
    /// Update both panels from each other (no deletions), after a
    /// confirmation dialog.
    SyncBoth,
    /// Update the left panel from the right (no deletions), after a
    /// confirmation dialog (menu-only; the Sync submenu).
    SyncUpdateLeft,
    /// Update the right panel from the left (no deletions), after a
    /// confirmation dialog (menu-only; the Sync submenu).
    SyncUpdateRight,
    /// Toggle the visibility of one entry-status class (dropdown item).
    ToggleStatusFilter(StatusFilter),
    /// Toggle one chunk group of the text view's show-mask (`2`–`5`).
    ///
    /// Display-only, like the dir status toggles: the hidden rows stay in
    /// the diff model, so transfers and the report keep seeing the full
    /// diff.
    ToggleChunkFilter(ChunkFilter),
    /// Enter save-session mode.
    StartSaveSession,
    /// Open the connection profile manager (Session menu; issue #178).
    /// App-level: the store works without an active session.
    OpenProfiles,
    /// Open the profile editor for a new profile (`n` in the profile
    /// manager; scoped to the manager).
    NewProfile,
    /// Validate and persist the profile editor's draft (`Enter` in the
    /// editor; scoped to the manager).
    SaveProfile,
    /// Ask for deletion of the highlighted profile (`x` in the profile
    /// list; scoped to the manager).
    DeleteProfile,
    /// Cycle the profile editor's provider to the previous kind (`\u{2190}`
    /// on the provider row; sets a Bool field false on a Bool row; scoped
    /// to the manager).
    ProviderPrev,
    /// Cycle the profile editor's provider to the next kind (`\u{2192}` on
    /// the provider row; sets a Bool field true on a Bool row; scoped to
    /// the manager).
    ProviderNext,
    /// Append a secret row to the profile editor (`Ctrl+a`; scoped to
    /// the manager).
    AddSecret,
    /// Remove the secret row the profile editor focuses (`Ctrl+x`;
    /// scoped to the manager).
    RemoveSecret,
    /// Open the session browser modal and list saved sessions (`O`).
    OpenSessionBrowser,
    /// Open the snapshot browser modal and list snapshot files (`b`).
    OpenSnapshotBrowser,
    /// Open the settings modal (`,`).
    OpenSettings,
    /// Open the report modal (`R`).
    OpenReport,
    /// Open the export-patch modal (`p`, text sessions; issue #94).
    ExportPatch,
    /// Open the apply-patch modal (`P`, text sessions; issue #94).
    ApplyPatch,
    /// Open the session info modal (`I`).
    OpenSessionInfo,
    /// Re-run the current comparison.
    Reload,
    /// Capture snapshots of both session endpoints into the default
    /// snapshot directory (`t`, Session menu; issue #95).
    CaptureSnapshot,
    /// Exchange the left and right sides of the session (`X`).
    SwapSides,
    /// Open the selected entry in a new session.
    OpenEntry,
    /// Open the parent directories in a new session.
    GoUp,
    /// Clear the name filter.
    Cancel,
    /// Execute the planned sync from the approval modal (`y`).
    SyncExecute,
    /// Replace the already saved session (save-overwrite prompt, `y`).
    SaveOverwriteConfirm,
    /// Take the clashed name back to the save-name input (save-overwrite
    /// prompt, `n`/`Esc`).
    SaveOverwriteChangeName,
    /// Jump to the next difference group.
    NextDiff,
    /// Jump to the previous difference group.
    PrevDiff,
    // -- Text content ops (issue #114): act on the selected line range of
    //    one side rather than on whole files. Execution arrives with
    //    phase 3; until then the commands are recognized no-ops. The
    //    payload is the source side the lines are read from, mirroring
    //    the source-side semantics of `TransferChoice`.
    /// Copy the selected lines of the payload side to the other side
    /// (`c` in the text view).
    TextCopy(TextSide),
    /// Move the selected lines of the payload side to the other side
    /// (`v` in the text view).
    TextMove(TextSide),
    /// Delete the selected lines of the payload side (`d` in the text
    /// view).
    TextDelete(TextSide),
    /// Approve the pending content-level edit in the confirmation modal
    /// (`y`/`Enter`).
    TextOpExecute,
    /// Expand the selected directory in place (`\u{2192}`).
    ExpandDir,
    /// Collapse the selected directory in place (`\u{2190}`).
    CollapseDir,
    /// Expand every directory recursively (View menu).
    ExpandAllDirs,
    /// Collapse every expanded directory (View menu).
    CollapseAllDirs,
    /// Open the copy dialog for the selected entry (`c`).
    CopyDialog,
    /// Open the delete dialog for the selected entry (`d`).
    DeleteDialog,
    /// Open the move dialog for the selected entry (`v`).
    MoveDialog,
    /// Confirm the given option of the open transfer dialog.
    DialogPick(TransferChoice),
    /// Close the transfer dialog without transferring.
    DialogAbort,
    /// Execute the given transfer choice on the current selection
    /// immediately (File menu submenu item), without opening
    /// the dialog.
    TransferExecute(TransferOp, TransferChoice),
    /// Enter search mode (`/`).
    StartSearch,
    /// Enter command mode (`:`).
    StartCommand,
    /// Leave a text-entry mode without applying it.
    CancelEdit,
    // -- Menu scope: executed by the App shell while a menu is open. --
    /// Highlight the previous item in the open dropdown (`k`).
    MenuUp,
    /// Highlight the next item in the open dropdown (`j`).
    MenuDown,
    /// Run the highlighted dropdown item (`Enter`).
    MenuConfirm,
    /// Close the open dropdown without running anything (`Esc`).
    MenuClose,
    // -- Modal panel scopes: executed by the panel handlers. --
    /// Close an open modal panel without applying it.
    PanelClose,
    /// Move a modal panel's focus to the next section (`Tab`).
    PanelFocusNext,
    /// Apply the open panel's draft (`Enter`; filter panel and
    /// new-comparison prompt).
    PanelApply,
    /// Toggle the selected checkbox of the filter panel's "Show items:"
    /// list (`Space`).
    PanelToggle,
    /// Close the session browser and enter save mode to create a new
    /// session (`n`).
    SessionNew,
}

/// A single key binding: which key in which scope runs which command, and
/// how it is documented in the help bar.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyBinding {
    /// Key code that triggers this binding.
    key: KeyCode,
    /// Modifiers that must be present. A `NONE` binding never fires for
    /// Ctrl or Alt combinations.
    modifiers: KeyModifiers,
    /// Handler that owns this binding.
    scope: KeyScope,
    /// Command to run.
    cmd: Cmd,
    /// Help-bar entry `(keys, description)`; `None` hides the binding
    /// (e.g. the `Down` alias of `j`, or the dialog accelerators, which the
    /// dialog labels itself).
    help: Option<(&'static str, &'static str)>,
}

/// The complete keymap. Array order determines help-bar order; bindings
/// without a help label are silent aliases.
const KEYMAP: &[KeyBinding] = &[
    // -- Directory comparison, normal mode. --
    KeyBinding {
        key: KeyCode::Char('j'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::NextRow,
        help: Some(("j/k", "navigate")),
    },
    KeyBinding {
        key: KeyCode::Down,
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::NextRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('k'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Up,
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('g'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::FirstRow,
        help: Some(("g/G", "top/bottom")),
    },
    KeyBinding {
        key: KeyCode::Char('G'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::LastRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::NextDiff,
        help: Some(("n/N", "next/prev diff")),
    },
    KeyBinding {
        key: KeyCode::Char('N'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::PrevDiff,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Right,
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ExpandDir,
        help: Some(("\u{2192}", "expand")),
    },
    KeyBinding {
        key: KeyCode::Left,
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::CollapseDir,
        help: Some(("\u{2190}", "collapse")),
    },
    KeyBinding {
        key: KeyCode::Char('f'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::OpenFilterPanel,
        help: Some(("f", "filter")),
    },
    KeyBinding {
        key: KeyCode::Char('1'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleHidden,
        help: Some(("1", "hidden")),
    },
    KeyBinding {
        key: KeyCode::Char('2'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleStatusFilter(StatusFilter::Equal),
        help: Some(("2", "equal")),
    },
    KeyBinding {
        key: KeyCode::Char('3'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleStatusFilter(StatusFilter::Different),
        help: Some(("3", "different")),
    },
    KeyBinding {
        key: KeyCode::Char('4'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleStatusFilter(StatusFilter::LeftNewer),
        help: Some(("4", "left newer")),
    },
    KeyBinding {
        key: KeyCode::Char('5'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleStatusFilter(StatusFilter::RightNewer),
        help: Some(("5", "right newer")),
    },
    KeyBinding {
        key: KeyCode::Char('6'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleStatusFilter(StatusFilter::Orphans),
        help: Some(("6", "orphans")),
    },
    KeyBinding {
        key: KeyCode::Char('7'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleStatusFilter(StatusFilter::LeftOnly),
        help: Some(("7", "left only")),
    },
    KeyBinding {
        key: KeyCode::Char('8'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleStatusFilter(StatusFilter::RightOnly),
        help: Some(("8", "right only")),
    },
    KeyBinding {
        key: KeyCode::Char('F'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ShowAllFilters,
        help: Some(("F", "show all")),
    },
    KeyBinding {
        key: KeyCode::Char('C'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::ToggleCompareContent,
        help: Some(("C", "cont. on/off")),
    },
    KeyBinding {
        // `S` runs the whole sync flow: the controller plans the sync and
        // opens the confirmation modal once the plan is ready.
        key: KeyCode::Char('S'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::Sync,
        help: Some(("S", "sync")),
    },
    KeyBinding {
        key: KeyCode::Char('c'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::CopyDialog,
        help: Some(("c", "copy")),
    },
    KeyBinding {
        key: KeyCode::Char('d'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::DeleteDialog,
        help: Some(("d", "delete")),
    },
    KeyBinding {
        key: KeyCode::Char('v'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::MoveDialog,
        help: Some(("v", "move")),
    },
    KeyBinding {
        key: KeyCode::Char('X'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::SwapSides,
        help: Some(("X", "swap")),
    },
    KeyBinding {
        key: KeyCode::Char('r'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::Reload,
        help: Some(("r", "reload")),
    },
    KeyBinding {
        key: KeyCode::Char('t'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::CaptureSnapshot,
        help: Some(("t", "snapshot")),
    },
    KeyBinding {
        key: KeyCode::Char('b'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::OpenSnapshotBrowser,
        help: Some(("b", "snapshots")),
    },
    KeyBinding {
        key: KeyCode::Char('s'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::StartSaveSession,
        help: Some(("s", "save")),
    },
    KeyBinding {
        key: KeyCode::Char('O'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::OpenSessionBrowser,
        help: Some(("O", "sessions")),
    },
    KeyBinding {
        key: KeyCode::Char(','),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::OpenSettings,
        help: Some((",", "settings")),
    },
    KeyBinding {
        key: KeyCode::Char('R'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::OpenReport,
        help: Some(("R", "report")),
    },
    KeyBinding {
        key: KeyCode::Char('I'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::OpenSessionInfo,
        help: Some(("I", "info")),
    },
    KeyBinding {
        key: KeyCode::Char('/'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::StartSearch,
        help: Some(("/", "search")),
    },
    KeyBinding {
        key: KeyCode::Char(':'),
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::StartCommand,
        help: Some((":", "command")),
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::OpenEntry,
        help: Some(("\u{21A5}", "open dir")),
    },
    KeyBinding {
        key: KeyCode::Backspace,
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::GoUp,
        help: Some(("\u{232B}", "up")),
    },
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::DirNormal,
        cmd: Cmd::Cancel,
        help: Some(("Esc", "cancel")),
    },
    // -- Text comparison, normal mode. --
    KeyBinding {
        key: KeyCode::Char('j'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::NextRow,
        help: Some(("j/k", "navigate")),
    },
    KeyBinding {
        key: KeyCode::Down,
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::NextRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('k'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Up,
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('g'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::FirstRow,
        help: Some(("g/G", "top/bottom")),
    },
    KeyBinding {
        key: KeyCode::Char('G'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::LastRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::NextDiff,
        help: Some(("n/N", "next/prev diff")),
    },
    KeyBinding {
        key: KeyCode::Char('N'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::PrevDiff,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('c'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        // The content keys address the default content side; the Edit
        // menu items carry the side explicitly.
        cmd: Cmd::TextCopy(TextSide::Right),
        help: Some(("c", "copy lines")),
    },
    KeyBinding {
        key: KeyCode::Char('d'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::TextDelete(TextSide::Right),
        help: Some(("d", "delete lines")),
    },
    KeyBinding {
        key: KeyCode::Char('v'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::TextMove(TextSide::Right),
        help: Some(("v", "move lines")),
    },
    KeyBinding {
        key: KeyCode::Char('X'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::SwapSides,
        help: Some(("X", "swap")),
    },
    KeyBinding {
        key: KeyCode::Char('r'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::Reload,
        help: Some(("r", "reload")),
    },
    KeyBinding {
        key: KeyCode::Char('/'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::StartSearch,
        help: Some(("/", "search")),
    },
    KeyBinding {
        key: KeyCode::Char(':'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::StartCommand,
        help: Some((":", "command")),
    },
    KeyBinding {
        key: KeyCode::Char('s'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::StartSaveSession,
        help: Some(("s", "save")),
    },
    KeyBinding {
        key: KeyCode::Char('O'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::OpenSessionBrowser,
        help: Some(("O", "sessions")),
    },
    KeyBinding {
        key: KeyCode::Char(','),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::OpenSettings,
        help: Some((",", "settings")),
    },
    KeyBinding {
        key: KeyCode::Char('I'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::OpenSessionInfo,
        help: Some(("I", "info")),
    },
    KeyBinding {
        key: KeyCode::Char('p'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::ExportPatch,
        help: Some(("p", "export patch")),
    },
    KeyBinding {
        key: KeyCode::Char('P'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::ApplyPatch,
        help: Some(("P", "apply patch")),
    },
    // The filter panel opens on a text tab as well, listing the chunk
    // groups instead of the folder statuses.
    KeyBinding {
        key: KeyCode::Char('f'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::OpenFilterPanel,
        help: Some(("f", "filter")),
    },
    // The chunk toggles mirror the dir scope's status digits: one digit per
    // row group of the text view, `F` restoring every group.
    KeyBinding {
        key: KeyCode::Char('2'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::ToggleChunkFilter(ChunkFilter::Equal),
        help: Some(("2", "identical")),
    },
    KeyBinding {
        key: KeyCode::Char('3'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::ToggleChunkFilter(ChunkFilter::Different),
        help: Some(("3", "changed")),
    },
    KeyBinding {
        key: KeyCode::Char('4'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::ToggleChunkFilter(ChunkFilter::LeftOnly),
        help: Some(("4", "left only")),
    },
    KeyBinding {
        key: KeyCode::Char('5'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::ToggleChunkFilter(ChunkFilter::RightOnly),
        help: Some(("5", "right only")),
    },
    KeyBinding {
        key: KeyCode::Char('F'),
        modifiers: NONE,
        scope: KeyScope::TextNormal,
        cmd: Cmd::ShowAllFilters,
        help: Some(("F", "show all")),
    },
    // -- Transfer dialog (its own input layer; the `OptionList` inside
    //    owns j/k/Enter, so only the accelerators are listed here). --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::Dialog,
        cmd: Cmd::DialogAbort,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('a'),
        modifiers: NONE,
        scope: KeyScope::Dialog,
        cmd: Cmd::DialogAbort,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('l'),
        modifiers: NONE,
        scope: KeyScope::Dialog,
        cmd: Cmd::DialogPick(TransferChoice::Left),
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('r'),
        modifiers: NONE,
        scope: KeyScope::Dialog,
        cmd: Cmd::DialogPick(TransferChoice::Right),
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('b'),
        modifiers: NONE,
        scope: KeyScope::Dialog,
        cmd: Cmd::DialogPick(TransferChoice::Both),
        help: None,
    },
    // -- Filter panel modal (its own input layer; the focused child widget
    //    owns the keys it needs, so only the panel-level keys are listed). --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::FilterPanel,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Tab,
        modifiers: NONE,
        scope: KeyScope::FilterPanel,
        cmd: Cmd::PanelFocusNext,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::FilterPanel,
        cmd: Cmd::PanelApply,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char(' '),
        modifiers: NONE,
        scope: KeyScope::FilterPanel,
        cmd: Cmd::PanelToggle,
        help: None,
    },
    // -- Session browser modal. --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::SessionBrowser,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::SessionBrowser,
        cmd: Cmd::SessionNew,
        help: None,
    },
    // -- Snapshot browser modal. --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::SnapshotBrowser,
        cmd: Cmd::PanelClose,
        help: None,
    },
    // -- Snapshot diff modal (owned by `dispatch_snapshot_diff_key`:
    //    close, plus the row and page moves over the change rows). --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('q'),
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('j'),
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::NextRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Down,
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::NextRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('k'),
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Up,
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Home,
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::FirstRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::End,
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::LastRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::PageDown,
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::NextPage,
        help: None,
    },
    KeyBinding {
        key: KeyCode::PageUp,
        modifiers: NONE,
        scope: KeyScope::SnapshotDiff,
        cmd: Cmd::PrevPage,
        help: None,
    },
    // -- New-comparison prompt (its own input layer; the focused `Input`
    //    owns the editing keys, so only the prompt-level keys are listed). --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::NewSession,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Tab,
        modifiers: NONE,
        scope: KeyScope::NewSession,
        cmd: Cmd::PanelFocusNext,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::NewSession,
        cmd: Cmd::PanelApply,
        help: None,
    },
    // -- Connection profile manager (issue #178; its own input layer).
    //    The list and the editor share the table: `dispatch_profiles_key`
    //    interprets each command per page, and text editing belongs to the
    //    focused field, so plain characters are deliberately not listed. --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Tab,
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::PanelFocusNext,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::PanelApply,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('s'),
        modifiers: CTRL,
        scope: KeyScope::Profiles,
        cmd: Cmd::SaveProfile,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('j'),
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::NextRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Down,
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::NextRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('k'),
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Up,
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::PrevRow,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('h'),
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::ProviderPrev,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Left,
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::ProviderPrev,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('l'),
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::ProviderNext,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Right,
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::ProviderNext,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::NewProfile,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('x'),
        modifiers: NONE,
        scope: KeyScope::Profiles,
        cmd: Cmd::DeleteProfile,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('a'),
        modifiers: CTRL,
        scope: KeyScope::Profiles,
        cmd: Cmd::AddSecret,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('x'),
        modifiers: CTRL,
        scope: KeyScope::Profiles,
        cmd: Cmd::RemoveSecret,
        help: None,
    },
    // -- Settings modal. --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::Settings,
        cmd: Cmd::PanelClose,
        help: None,
    },
    // -- Session info modal (its own input layer; both closing keys are
    //    documented by the modal's hint line, so they are unlabelled). --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::SessionInfo,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::SessionInfo,
        cmd: Cmd::PanelClose,
        help: None,
    },
    // -- Sync approval modal (its own input layer; the `ScrollView` inside
    //    owns the scroll keys, so only the decision keys are listed). --
    KeyBinding {
        key: KeyCode::Char('y'),
        modifiers: NONE,
        scope: KeyScope::SyncConfirm,
        cmd: Cmd::SyncExecute,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('Y'),
        modifiers: NONE,
        scope: KeyScope::SyncConfirm,
        cmd: Cmd::SyncExecute,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::SyncConfirm,
        cmd: Cmd::SyncExecute,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::SyncConfirm,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('N'),
        modifiers: NONE,
        scope: KeyScope::SyncConfirm,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::SyncConfirm,
        cmd: Cmd::PanelClose,
        help: None,
    },
    // -- Content-edit confirmation modal (issue #114; its own input
    //    layer owns every key while it is open). --
    KeyBinding {
        key: KeyCode::Char('y'),
        modifiers: NONE,
        scope: KeyScope::TextConfirm,
        cmd: Cmd::TextOpExecute,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('Y'),
        modifiers: NONE,
        scope: KeyScope::TextConfirm,
        cmd: Cmd::TextOpExecute,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::TextConfirm,
        cmd: Cmd::TextOpExecute,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::TextConfirm,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('N'),
        modifiers: NONE,
        scope: KeyScope::TextConfirm,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::TextConfirm,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('y'),
        modifiers: NONE,
        scope: KeyScope::SaveOverwrite,
        cmd: Cmd::SaveOverwriteConfirm,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('Y'),
        modifiers: NONE,
        scope: KeyScope::SaveOverwrite,
        cmd: Cmd::SaveOverwriteConfirm,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::SaveOverwrite,
        cmd: Cmd::SaveOverwriteChangeName,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('N'),
        modifiers: NONE,
        scope: KeyScope::SaveOverwrite,
        cmd: Cmd::SaveOverwriteChangeName,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::SaveOverwrite,
        cmd: Cmd::SaveOverwriteChangeName,
        help: None,
    },
    // -- Report modal. --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::Report,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Tab,
        modifiers: NONE,
        scope: KeyScope::Report,
        cmd: Cmd::PanelFocusNext,
        help: None,
    },
    // -- Export-patch modal (its own input layer; the destination `Input`
    //    owns the editing keys, so only the modal-level keys are listed). --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::PatchModal,
        cmd: Cmd::PanelClose,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Tab,
        modifiers: NONE,
        scope: KeyScope::PatchModal,
        cmd: Cmd::PanelFocusNext,
        help: None,
    },
    // -- Menu dropdown (open; the App shell routes keys here first and
    //    claims everything else, so only the navigation keys are listed). --
    KeyBinding {
        key: KeyCode::Char('j'),
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuDown,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Down,
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuDown,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('k'),
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuUp,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Up,
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuUp,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Enter,
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuConfirm,
        help: None,
    },
    // `\u{2190}`/`\u{2192}` switch menus while a dropdown is open; with a
    // closed bar they belong to the dir view's expand/collapse.
    KeyBinding {
        key: KeyCode::Left,
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuPrev,
        help: Some(("\u{2190}/\u{2192}", "menu")),
    },
    KeyBinding {
        key: KeyCode::Right,
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuNext,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::Menu,
        cmd: Cmd::MenuClose,
        help: None,
    },
    // -- Text-entry modes (root-layer fallback; the input layers normally
    //    capture keys exclusively). --
    KeyBinding {
        key: KeyCode::Esc,
        modifiers: NONE,
        scope: KeyScope::Editing,
        cmd: Cmd::CancelEdit,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('q'),
        modifiers: NONE,
        scope: KeyScope::Editing,
        cmd: Cmd::CancelEdit,
        help: None,
    },
    // -- Welcome screen (no active session). --
    KeyBinding {
        key: KeyCode::Char('n'),
        modifiers: NONE,
        scope: KeyScope::Welcome,
        cmd: Cmd::StartNewSession,
        // Unlabelled: the welcome screen's own hint line documents `n`,
        // and a help label would surface it on menu rows and the shortcut
        // overlay, where the session views do not bind it.
        help: None,
    },
    // -- App shell. --
    KeyBinding {
        key: KeyCode::Char('w'),
        modifiers: CTRL,
        scope: KeyScope::Global,
        cmd: Cmd::CloseTab,
        help: Some(("Ctrl+W", "close")),
    },
    KeyBinding {
        key: KeyCode::Tab,
        modifiers: NONE,
        scope: KeyScope::Global,
        cmd: Cmd::SwitchTab,
        help: Some(("Tab", "tabs")),
    },
    KeyBinding {
        key: KeyCode::Tab,
        modifiers: CTRL,
        scope: KeyScope::Global,
        cmd: Cmd::SwitchTab,
        help: None,
    },
    // -- Alt accelerators: one per menu, opening its dropdown directly.
    //    A test keeps these in sync with `menu::MENUS`. macOS terminals
    //    frequently deliver Option+letter as a composed character, so the
    //    help labels advertise the portable `Esc <accel>` fallback (see
    //    `ui::app::esc_prefix`); the menu bar renders the same accels. --
    KeyBinding {
        key: KeyCode::Char('s'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(0),
        help: Some(("Esc s", "sessions menu")),
    },
    KeyBinding {
        key: KeyCode::Char('f'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(1),
        help: Some(("Esc f", "file menu")),
    },
    KeyBinding {
        key: KeyCode::Char('e'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(2),
        help: Some(("Esc e", "edit menu")),
    },
    KeyBinding {
        key: KeyCode::Char('y'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(3),
        help: Some(("Esc y", "sync menu")),
    },
    KeyBinding {
        key: KeyCode::Char('/'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(4),
        help: Some(("Esc /", "search menu")),
    },
    KeyBinding {
        key: KeyCode::Char('v'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(5),
        help: Some(("Esc v", "view menu")),
    },
    KeyBinding {
        key: KeyCode::Char('o'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(6),
        help: Some(("Esc o", "options menu")),
    },
    KeyBinding {
        key: KeyCode::Char('h'),
        modifiers: ALT,
        scope: KeyScope::Global,
        cmd: Cmd::MenuOpen(7),
        help: Some(("Esc h", "help menu")),
    },
    KeyBinding {
        key: KeyCode::Char('q'),
        modifiers: NONE,
        scope: KeyScope::Global,
        cmd: Cmd::Quit,
        help: Some(("q", "quit")),
    },
    KeyBinding {
        key: KeyCode::Char('Q'),
        modifiers: NONE,
        scope: KeyScope::Global,
        cmd: Cmd::Quit,
        help: None,
    },
    KeyBinding {
        key: KeyCode::Char('?'),
        modifiers: NONE,
        scope: KeyScope::Global,
        cmd: Cmd::ToggleHelp,
        help: Some(("?", "help")),
    },
    KeyBinding {
        // F1 opens the full keymap reference; unlike the help bar the
        // overlay works without an active session.
        key: KeyCode::F(1),
        modifiers: NONE,
        scope: KeyScope::Global,
        cmd: Cmd::ToggleShortcuts,
        help: Some(("F1", "shortcuts")),
    },
    KeyBinding {
        // Capital W keeps the workspace commands out of the way of the
        // lowercase session keys (`w` writes files in editor modes).
        key: KeyCode::Char('W'),
        modifiers: NONE,
        scope: KeyScope::Global,
        cmd: Cmd::SaveWorkspace,
        help: Some(("W", "save workspace")),
    },
    KeyBinding {
        key: KeyCode::Char('r'),
        modifiers: CTRL,
        scope: KeyScope::Global,
        cmd: Cmd::RestoreWorkspace,
        help: Some(("Ctrl+R", "restore workspace")),
    },
];

/// Return the command bound to `key` in `scope`, if any.
///
/// A binding matches when the key code is equal, the required modifiers are
/// present, and — for unmodified bindings — no Ctrl/Alt modifier is set, so
/// `Ctrl+Tab` never fires the plain `Tab` binding.
pub fn lookup(scope: KeyScope, key: KeyEvent) -> Option<Cmd> {
    KEYMAP
        .iter()
        .find(|b| {
            b.scope == scope
                && b.key == key.code
                && key.modifiers.contains(b.modifiers)
                && (b.modifiers != NONE
                    || !key.modifiers.intersects(CTRL | KeyModifiers::ALT))
        })
        .map(|b| b.cmd)
}

/// Return the help-bar key label of `cmd`, if a labelled binding runs it.
///
/// Menu items use this to display the keyboard counterpart of their
/// command, so the dropdown never carries a second label table that could
/// drift from the keymap.
pub fn key_hint(cmd: Cmd) -> Option<&'static str> {
    KEYMAP
        .iter()
        .find(|b| b.cmd == cmd && b.help.is_some())?
        .help
        .map(|(keys, _)| keys)
}

/// Sections of the shortcut overlay, in display order: a human-readable
/// title paired with the scope whose labelled bindings it documents.
const SHORTCUT_SECTIONS: &[(&str, KeyScope)] = &[
    ("General", KeyScope::Global),
    ("Directory compare", KeyScope::DirNormal),
    ("Text compare", KeyScope::TextNormal),
];

/// Build the sections of the shortcut overlay from the keymap.
///
/// Every labelled binding appears in the section of its scope, in
/// [`KEYMAP`] order, so the overlay cannot drift from the dispatch table
/// or the help bar. Bindings without a help label are deliberately left
/// out: they are context chrome (dialog accelerators, menu navigation)
/// that the owning UI labels itself.
pub fn shortcut_sections() -> Vec<ShortcutInfoSection> {
    SHORTCUT_SECTIONS
        .iter()
        .map(|(title, scope)| {
            ShortcutInfoSection::new(
                title.to_string(),
                KEYMAP.iter().filter_map(|b| {
                    let (keys, description) = b.help?;
                    (b.scope == *scope)
                        .then(|| ShortcutInfo::new(description, keys))
                }),
            )
        })
        .collect()
}

/// Build the help bar lines for the given scopes from the keymap.
///
/// Bindings appear in [`KEYMAP`] order; aliases without a help label are
/// skipped. Items are packed greedily into lines of at most `width` cells
/// (an item wider than `width` gets a line of its own instead of being
/// split), so every labelled binding stays visible at any terminal width.
/// Because the labels come from the same table that drives dispatch, the
/// help bar cannot drift from the actual bindings.
pub fn help_lines(scopes: &[KeyScope], width: u16) -> Vec<Line<'static>> {
    /// Cells separating two items on the same line.
    const SEP_WIDTH: usize = 2;

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut line_width = 0usize;
    for binding in KEYMAP {
        let Some((keys, description)) = binding.help else {
            continue;
        };
        if !scopes.contains(&binding.scope) {
            continue;
        }
        let key_span =
            Span::styled(keys, Style::new().add_modifier(Modifier::BOLD));
        let desc_span = Span::raw(format!(" {description}"));
        let item_width = key_span.width() + desc_span.width();
        if !spans.is_empty()
            && line_width + SEP_WIDTH + item_width > usize::from(width)
        {
            lines.push(Line::from(std::mem::take(&mut spans)));
            line_width = 0;
        }
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
            line_width += SEP_WIDTH;
        }
        line_width += item_width;
        spans.push(key_span);
        spans.push(desc_span);
    }
    if !spans.is_empty() {
        lines.push(Line::from(spans));
    }
    lines
}

/// Handle key input for a session.
///
/// Returns `None` when the key is unbound in the session's current scope,
/// so the caller can report `EventResult::Ignored` and let sibling handlers
/// see the key. Otherwise returns the [`SessionAction`] the controller must
/// dispatch.
///
/// While the transfer dialog is open its scope owns the keys, which keeps
/// the dialog accelerators in the same table as every other binding even
/// though the dialog renders in its own input layer. The modal panels
/// (`FilterPanel`, `Settings`, `Report`) route to dedicated handlers
/// because their key ownership depends on which panel section currently
/// has focus. The session browser is not a session mode; its keys are
/// dispatched at app level by `controller::dispatch_browser_key`.
pub fn handle_session_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    match session.ui.mode {
        SessionMode::FilterPanel { .. } => {
            return handle_filter_panel_key(session, key);
        }
        SessionMode::Settings => return handle_settings_key(session, key),
        SessionMode::Info => return handle_session_info_key(session, key),
        SessionMode::Report { .. } => return handle_report_key(session, key),
        SessionMode::ExportPatch { .. } => {
            return handle_export_patch_key(session, key);
        }
        SessionMode::ApplyPatch { .. } => {
            return handle_apply_patch_key(session, key);
        }
        SessionMode::SyncConfirm => {
            return handle_sync_confirm_key(session, key);
        }
        SessionMode::TextConfirm => {
            return handle_text_confirm_key(session, key);
        }
        SessionMode::SaveOverwrite { .. } => {
            return handle_save_overwrite_key(session, key);
        }
        _ => {}
    }
    let scope = if session.ui.mode.is_editing() {
        KeyScope::Editing
    } else if matches!(session.ui.mode, SessionMode::Transfer { .. }) {
        KeyScope::Dialog
    } else {
        match &session.content {
            SessionContent::Dir(_) => KeyScope::DirNormal,
            SessionContent::Text(_) => KeyScope::TextNormal,
        }
    };
    Some(execute(lookup(scope, key)?, session))
}

/// Run a session-scoped [`Cmd`], mutating the session and returning the
/// action the controller must dispatch.
fn execute(cmd: Cmd, session: &mut SessionView) -> SessionAction {
    match cmd {
        Cmd::NextRow => {
            navigate(session, 1);
            SessionAction::None
        }
        Cmd::PrevRow => {
            navigate(session, -1);
            SessionAction::None
        }
        Cmd::FirstRow => {
            session.set_cursor(Some(0));
            SessionAction::None
        }
        Cmd::LastRow => {
            let count = session.row_count();
            if count > 0 {
                session.set_cursor(Some(count - 1));
            }
            SessionAction::None
        }
        Cmd::OpenFilterPanel => {
            // Seed the draft from the session's current filters so the
            // panel always shows the effective state.
            let mut draft = FilterDraft::default();
            if let Some(dir) = session.dir() {
                draft.statuses = dir.display.show_statuses;
                draft.show_hidden = dir.display.show_hidden;
                match &session.ui.name_filter {
                    Some(filter) => {
                        let def = &filter.def;
                        draft.pattern = def.tokens();
                        draft.cursor = draft.pattern.chars().count();
                        draft.file_type = def.file_type;
                        draft.size = def.size_text();
                        draft.size_cursor = draft.size.chars().count();
                        draft.date = def.date_text();
                        draft.date_cursor = draft.date.chars().count();
                        draft.content = def.content_text();
                        draft.content_cursor = draft.content.chars().count();
                        draft.show_system = !def.ignore_system;
                    }
                    None => draft.show_system = true,
                }
            } else if let Some(text) = session.text() {
                // The text variant has no name pattern — a pattern over
                // diff rows has no meaning — so the checkbox list owns the
                // keys from the start.
                draft.chunks = text.show_chunks;
                draft.focus = FilterFocus::Checks;
            }
            session.ui.mode = SessionMode::FilterPanel {
                draft: Box::new(draft),
            };
            SessionAction::None
        }
        Cmd::ToggleHidden => {
            if let Some(dir) = session.dir_mut() {
                dir.display.show_hidden = !dir.display.show_hidden;
            }
            session.set_cursor(Some(0));
            SessionAction::None
        }
        Cmd::ShowAllFilters => {
            if let Some(dir) = session.dir_mut() {
                dir.display.show_statuses = DirEntryStatus::all();
                dir.display.show_hidden = true;
                session.set_cursor(Some(0));
            } else {
                // A text session has no hidden-entry or status filter; the
                // same key restores every chunk group and leaves the cursor
                // on the row it already addressed.
                session.show_all_chunk_filters();
            }
            SessionAction::None
        }
        Cmd::ToggleCompareContent => {
            if let Some(dir) = session.dir_mut() {
                dir.compare_content = !dir.compare_content;
            }
            SessionAction::None
        }
        Cmd::Sync => {
            // Plan the sync with the current operation (dry-run); the
            // controller opens the confirmation modal once the plan
            // arrives. Bound in the dir scope only, so the dir state is
            // present.
            SessionAction::PlanSync {
                operation: session
                    .dir()
                    .map(|d| d.sync_operation)
                    .unwrap_or_default(),
            }
        }
        Cmd::SyncLeftRight
        | Cmd::SyncRightLeft
        | Cmd::SyncBoth
        | Cmd::SyncUpdateLeft
        | Cmd::SyncUpdateRight => {
            // Remember the operation (the confirm modal and the execute
            // snapshot read it), then plan the sync with it (dry-run);
            // the controller opens the confirmation modal once the plan
            // arrives.
            let Some(dir) = session.dir_mut() else {
                return SessionAction::None;
            };
            let operation = match cmd {
                Cmd::SyncLeftRight => SyncOperation::MirrorLeft,
                Cmd::SyncRightLeft => SyncOperation::MirrorRight,
                Cmd::SyncUpdateLeft => SyncOperation::CopyLeft,
                Cmd::SyncUpdateRight => SyncOperation::CopyRight,
                _ => SyncOperation::UpdateBoth,
            };
            dir.sync_operation = operation;
            SessionAction::PlanSync { operation }
        }
        Cmd::ToggleStatusFilter(status) => {
            if let Some(dir) = session.dir_mut() {
                // Menu items behave exactly like the panel checkboxes:
                // umbrella toggles flip both sub-bits, sub toggles flip
                // one and the umbrella state falls out of the AND rule.
                dir.display.show_statuses =
                    status.toggle(dir.display.show_statuses);
            }
            session.set_cursor(Some(0));
            SessionAction::None
        }
        Cmd::ToggleChunkFilter(chunk) => {
            // `toggle_chunk_filter` keeps the cursor on a visible row, so
            // unlike the dir toggles it must not reset it to the top.
            session.toggle_chunk_filter(chunk);
            SessionAction::None
        }
        Cmd::StartSaveSession => {
            // Enter input mode; the name buffer lives in the mode itself,
            // preset with the tab title so the user can accept or edit it
            // (issue #2).
            let name = session.tab_title().to_string();
            let cursor = name.chars().count();
            session.ui.mode = SessionMode::SaveSession { name, cursor };
            SessionAction::None
        }
        Cmd::OpenSessionBrowser => {
            // The browser lives at app level, so opening it leaves the
            // session untouched; the controller opens it and lists the
            // saved sessions.
            SessionAction::OpenSessionBrowser
        }
        Cmd::OpenSnapshotBrowser => {
            // The snapshot browser lives at app level too; the controller
            // opens it and lists the snapshot files.
            SessionAction::OpenSnapshotBrowser
        }
        Cmd::OpenSettings => {
            session.ui.mode = SessionMode::Settings;
            SessionAction::None
        }
        Cmd::OpenReport => {
            session.ui.mode = SessionMode::Report {
                draft: Box::new(ReportDraft::default()),
            };
            SessionAction::None
        }
        Cmd::ExportPatch => {
            session.ui.mode = SessionMode::ExportPatch {
                draft: Box::new(ExportPatchDraft::default()),
            };
            SessionAction::None
        }
        Cmd::ApplyPatch => {
            session.ui.mode = SessionMode::ApplyPatch {
                draft: Box::new(ApplyPatchDraft::default()),
            };
            SessionAction::None
        }
        Cmd::OpenSessionInfo => {
            session.ui.mode = SessionMode::Info;
            SessionAction::None
        }
        Cmd::Reload => SessionAction::Reload,
        Cmd::CaptureSnapshot => SessionAction::CaptureSnapshot,
        Cmd::SwapSides => {
            swap_sides(session);
            SessionAction::None
        }
        Cmd::OpenEntry => handle_enter(session),
        Cmd::GoUp => {
            // Inside an expanded subtree, Backspace collapses the
            // containing directory and lands on its row; at the top level
            // it still asks the controller to open the parent comparison.
            let parent = session.selected_row().and_then(|row| {
                row.rel_path
                    .rsplit_once('/')
                    .map(|(parent, _)| parent.to_string())
            });
            match parent {
                Some(parent) => {
                    collapse_dir(session, &parent);
                    SessionAction::None
                }
                None => SessionAction::GoUp,
            }
        }
        Cmd::Cancel => {
            session.ui.name_filter = None;
            session.set_cursor(Some(0));
            SessionAction::None
        }
        Cmd::SyncExecute => {
            // Approving the modal closes it and hands the plan to the
            // executor.
            session.ui.mode = SessionMode::Normal;
            SessionAction::ExecuteSync
        }
        Cmd::SaveOverwriteConfirm => {
            // Approving the prompt closes it and re-runs the save with the
            // name-clash check disabled, replacing the saved session.
            let SessionMode::SaveOverwrite { name } = &session.ui.mode else {
                return SessionAction::None;
            };
            let name = name.clone();
            session.ui.mode = SessionMode::Normal;
            SessionAction::SaveSession {
                name,
                overwrite: true,
            }
        }
        Cmd::SaveOverwriteChangeName => {
            // Changing the name reopens the focused name input with the
            // clashed name still in the buffer, caret at the end.
            let SessionMode::SaveOverwrite { name } = &session.ui.mode else {
                return SessionAction::None;
            };
            let name = name.clone();
            let cursor = name.chars().count();
            session.ui.mode = SessionMode::SaveSession { name, cursor };
            SessionAction::None
        }
        Cmd::NextDiff => {
            jump_diff(session, 1);
            SessionAction::None
        }
        Cmd::PrevDiff => {
            jump_diff(session, -1);
            SessionAction::None
        }
        // The content ops (issue #114) stage a full-content rewrite of
        // the involved sides from the current selection and open the
        // confirmation modal; the write-back only runs once the user
        // approves it. A selection that carries no source lines is a
        // silent no-op, like an empty transfer.
        Cmd::TextCopy(side) => stage_text_op(session, side, TextOp::Copy),
        Cmd::TextMove(side) => stage_text_op(session, side, TextOp::Move),
        Cmd::TextDelete(side) => stage_text_op(session, side, TextOp::Delete),
        Cmd::TextOpExecute => {
            // Approving the modal closes it and hands the staged edit to
            // the controller; the edit itself stays on the text view for
            // the write-back.
            session.ui.mode = SessionMode::Normal;
            SessionAction::ExecuteTextOp
        }
        Cmd::ExpandDir => {
            toggle_selected_dir(session, true);
            SessionAction::None
        }
        Cmd::CollapseDir => {
            toggle_selected_dir(session, false);
            SessionAction::None
        }
        Cmd::ExpandAllDirs => {
            session.expand_all_dirs();
            SessionAction::None
        }
        Cmd::CollapseAllDirs => {
            session.collapse_all_dirs();
            SessionAction::None
        }
        Cmd::CopyDialog => open_dialog(session, TransferOp::Copy),
        Cmd::DeleteDialog => open_dialog(session, TransferOp::Delete),
        Cmd::MoveDialog => open_dialog(session, TransferOp::Move),
        Cmd::DialogPick(choice) => dialog_choice(session, choice),
        Cmd::DialogAbort => {
            session.ui.mode = SessionMode::Normal;
            SessionAction::None
        }
        Cmd::TransferExecute(op, choice) => {
            // The menu counterpart of a dialog accelerator: apply the
            // choice to the current selection right away. Reusing the
            // dialog's preview logic keeps the enablement rules in one
            // place, so a choice no target supports is a silent no-op
            // instead of a partial transfer.
            let items = choice.preview(op, &session.transfer_targets());
            if items.is_empty() {
                SessionAction::None
            } else {
                SessionAction::Transfer { items }
            }
        }
        Cmd::StartSearch => {
            // Enter search mode; the query buffer lives in the mode itself.
            session.ui.mode = SessionMode::Search {
                query: String::new(),
            };
            SessionAction::None
        }
        Cmd::StartCommand => {
            // Enter command mode; the input buffer lives in the mode.
            session.ui.mode = SessionMode::Command {
                input: String::new(),
            };
            SessionAction::None
        }
        Cmd::CancelEdit => {
            session.ui.mode = SessionMode::Normal;
            SessionAction::None
        }
        Cmd::PanelClose => {
            session.ui.mode = SessionMode::Normal;
            SessionAction::None
        }
        // These depend on which panel draft is open and are executed by
        // the panel handlers, never through this match.
        Cmd::PanelFocusNext | Cmd::PanelApply | Cmd::PanelToggle => {
            SessionAction::None
        }
        // Global and menu commands are dispatched by the App shell, never
        // here. `SessionNew` is owned by the app-level session browser
        // (`controller::dispatch_browser_key`), `StartNewSession` by the
        // app-level new-comparison prompt and welcome screen, and
        // `CloseAllSessions`, the workspace commands and the copy-default
        // toggles by the controller's menu confirmation
        // (`confirm_menu_item`).
        Cmd::CloseTab
        | Cmd::CloseAllSessions
        | Cmd::StartNewSession
        | Cmd::OpenProfiles
        | Cmd::NewProfile
        | Cmd::SaveProfile
        | Cmd::DeleteProfile
        | Cmd::ProviderPrev
        | Cmd::ProviderNext
        | Cmd::AddSecret
        | Cmd::RemoveSecret
        | Cmd::SaveWorkspace
        | Cmd::RestoreWorkspace
        | Cmd::SessionNew
        | Cmd::SwitchTab
        | Cmd::MenuOpen(_)
        | Cmd::MenuPrev
        | Cmd::MenuNext
        | Cmd::MenuUp
        | Cmd::MenuDown
        | Cmd::MenuConfirm
        | Cmd::MenuClose
        | Cmd::Quit
        | Cmd::ToggleHelp
        | Cmd::ToggleShortcuts
        | Cmd::ToggleFollowLinks
        | Cmd::ToggleCopyPreserveLinks
        | Cmd::ToggleCopyPreserveMode
        | Cmd::ToggleCopyPreserveTimestamps
        | Cmd::NextPage
        | Cmd::PrevPage => SessionAction::None,
    }
}

/// Move the selection by `delta` rows, clamped to the session's row count.
///
/// `delta` is typically ±1 (j/k, arrow keys); the mouse wheel passes larger
/// magnitudes. Without a selection, a forward move starts at the first row
/// and a backward move stays a no-op (matching the single-step behavior).
pub(crate) fn navigate(session: &mut SessionView, delta: isize) {
    let rows = session.row_count();
    if rows == 0 {
        return;
    }
    match session.ui.table_state.selected() {
        Some(selected) => {
            let target =
                (selected as isize + delta).clamp(0, rows as isize - 1);
            if target as usize != selected {
                session.set_cursor(Some(target as usize));
            }
        }
        None => {
            if delta > 0 {
                session.set_cursor(Some(0));
            }
        }
    }
}

/// Jump to the next (`delta > 0`) or previous difference group.
///
/// Wraps around at both ends: forward wraps to the first group, backward
/// wraps to the last.
fn jump_diff(session: &mut SessionView, delta: isize) {
    let groups = diff_group_starts(session);
    if groups.is_empty() {
        return;
    }

    let current = session.ui.table_state.selected().unwrap_or(0);
    let target = if delta > 0 {
        // First group start after the cursor.
        groups.iter().copied().find(|&g| g > current)
    } else {
        // Last group start before the cursor.
        groups.iter().rev().copied().find(|&g| g < current)
    };

    // Wrap around at the ends: forward to the first group, backward to the
    // last.
    let fallback = if delta > 0 {
        groups[0]
    } else {
        *groups.last().expect("groups was checked to be non-empty")
    };
    session.set_cursor(Some(target.unwrap_or(fallback)));
}

/// Handle Enter key — open the selected entry in a new session, leaving
/// the tree of the current session in place.
fn handle_enter(session: &SessionView) -> SessionAction {
    let Some(row) = session.selected_row() else {
        return SessionAction::None;
    };
    let selected = row.entry;

    // Build the sub-endpoints for the new comparison. An entry's `path` is
    // relative to the current comparison root, so it must be joined onto the
    // endpoint's path rather than used as the endpoint path directly (which
    // would drop the root and resolve to a non-existent location). An entry
    // that only exists on one side falls back to the row's root-relative
    // path on the other side, which then reads as a non-existent file or
    // directory.
    let left_sub = selected
        .left
        .as_ref()
        .map(|l| session.core.left.join(&l.path))
        .or_else(|| Some(session.core.left.join(&row.rel_path)));
    let right_sub = selected
        .right
        .as_ref()
        .map(|r| session.core.right.join(&r.path))
        .or_else(|| Some(session.core.right.join(&row.rel_path)));

    let (left, right) = match (left_sub, right_sub) {
        (Some(l), Some(r)) => (l, r),
        _ => return SessionAction::None,
    };

    // Check if the selected entry is a directory.
    let is_dir = selected.left.as_ref().is_some_and(|l| l.is_dir)
        || selected.right.as_ref().is_some_and(|r| r.is_dir);

    if is_dir {
        SessionAction::OpenDir { left, right }
    } else {
        // It's a file — open a text diff session.
        SessionAction::OpenFile { left, right }
    }
}

/// Expand (`open`) or collapse the directory on the selected row.
///
/// A no-op on a file row, on a row that is already in the requested
/// state, or when nothing is selected.
fn toggle_selected_dir(session: &mut SessionView, open: bool) {
    let Some((rel_path, is_dir)) =
        session.selected_row().map(|row| (row.rel_path, row.is_dir))
    else {
        return;
    };
    if !is_dir {
        return;
    }
    let Some(dir) = session.dir_mut() else {
        return;
    };
    let changed = if open {
        dir.expanded.insert(rel_path)
    } else {
        dir.expanded.remove(&rel_path)
    };
    if changed {
        dir.tree_revision += 1;
    }
}

/// Collapse the expanded directory at `path` and move the selection onto
/// its row, so stepping out of a subtree lands on its parent.
fn collapse_dir(session: &mut SessionView, path: &str) {
    if let Some(dir) = session.dir_mut()
        && dir.expanded.remove(path)
    {
        dir.tree_revision += 1;
    }
    if let Some(index) = session.row_index_of(path) {
        session.set_cursor(Some(index));
    }
}

/// Open the transfer dialog for the current selection.
///
/// A no-op when nothing is selected (or no selected entry exists on
/// either side), so `c`/`d`/`v` on an empty table simply do nothing.
fn open_dialog(session: &mut SessionView, op: TransferOp) -> SessionAction {
    if !session.transfer_targets().is_empty() {
        session.ui.mode = SessionMode::Transfer { op };
    }
    SessionAction::None
}

/// Resolve a transfer-dialog option into the action the controller must
/// dispatch.
///
/// The targets are resolved here rather than trusted from the dialog's
/// render, so an accelerator for an option no target in the selection
/// activates is absorbed: the dialog stays open and nothing transfers.
/// An active option transfers it on every target that supports it. Only an
/// active option (or `abort`) closes the dialog.
pub fn dialog_choice(
    session: &mut SessionView,
    choice: TransferChoice,
) -> SessionAction {
    let SessionMode::Transfer { op } = session.ui.mode else {
        return SessionAction::None;
    };
    let targets = session.transfer_targets();
    if targets.is_empty() {
        // The dialog cannot render without a target; drop the stale mode.
        session.ui.mode = SessionMode::Normal;
        return SessionAction::None;
    }
    // The option activates when any target supports it; `items` then
    // contributes nothing for the targets that do not. Name clashes only
    // support deletes of their own halves.
    let (has_left, has_right) = transferable_sides(op, &targets);
    if !choice.is_enabled(op, has_left, has_right) {
        return SessionAction::None;
    }
    session.ui.mode = SessionMode::Normal;
    let items = choice.preview(op, &targets);
    if items.is_empty() {
        SessionAction::None
    } else {
        SessionAction::Transfer { items }
    }
}

// ---------------------------------------------------------------------------
// Modal panel handlers
// ---------------------------------------------------------------------------

/// Handle a key for the open filter panel modal.
///
/// The panel owns `Esc` (close), `Tab` (focus) and `Enter` (apply) through
/// the [`KeyScope::FilterPanel`] bindings; everything else reaches the
/// focused section: printable keys edit the buffer of the focused text
/// field (pattern, size, date, content), while the file-type row cycles
/// the value on `Space` and the arrow keys, and while the checkbox list
/// has focus the panel itself owns `Space` (toggle the selected row) and
/// `Up`/`Down`/`j`/`k` (move the row cursor).
///
/// On a text session the panel is the text variant: the checkbox list is
/// the only section, so `Tab` keeps it focused and the row cursor walks the
/// chunk rows ([`FilterRow::TEXT_ROWS`]).
fn handle_filter_panel_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    let text = session.content.is_text();
    let focus = match &session.ui.mode {
        SessionMode::FilterPanel { draft } => draft.focus,
        _ => return None,
    };
    if let Some(cmd) = lookup(KeyScope::FilterPanel, key) {
        return Some(match cmd {
            Cmd::PanelClose => {
                session.ui.mode = SessionMode::Normal;
                SessionAction::None
            }
            Cmd::PanelFocusNext => {
                if let SessionMode::FilterPanel { draft } =
                    &mut session.ui.mode
                {
                    draft.focus = next_filter_focus(draft.focus, text);
                }
                SessionAction::None
            }
            Cmd::PanelToggle => {
                // `Space` toggles the highlighted checkbox or cycles the
                // file type; in a text field it belongs to the editor.
                if let SessionMode::FilterPanel { draft } =
                    &mut session.ui.mode
                {
                    match focus {
                        FilterFocus::Checks => {
                            draft.toggle_row(
                                FilterRow::rows(text)[draft.selected],
                            );
                            draft.error = None;
                        }
                        FilterFocus::FileType => {
                            draft.cycle_file_type(1);
                            draft.error = None;
                        }
                        _ => {}
                    }
                }
                SessionAction::None
            }
            Cmd::PanelApply => apply_filter_draft(session),
            _ => SessionAction::None,
        });
    }
    // The file-type row and the checkbox list own their navigation keys.
    if matches!(focus, FilterFocus::FileType | FilterFocus::Checks) {
        return filter_list_key(session, focus, key, text);
    }
    // While a text field has focus, editing keys mutate its buffer.
    if let SessionMode::FilterPanel { draft } = &mut session.ui.mode {
        let (value, cursor) = match focus {
            FilterFocus::Pattern => (&mut draft.pattern, &mut draft.cursor),
            FilterFocus::Size => (&mut draft.size, &mut draft.size_cursor),
            FilterFocus::Date => (&mut draft.date, &mut draft.date_cursor),
            FilterFocus::Content => {
                (&mut draft.content, &mut draft.content_cursor)
            }
            FilterFocus::FileType | FilterFocus::Checks => {
                return None;
            }
        };
        if edit_text(value, cursor, key) {
            draft.error = None;
            return Some(SessionAction::None);
        }
    }
    None
}

/// Handle the navigation keys of the checkbox list and file-type row.
///
/// The checkbox list moves the row cursor with `Up`/`Down`/`j`/`k`; the
/// file-type row cycles the value with the arrow keys (`Left`/`Up` step
/// back, `Right`/`Down` step forward, mirroring the horizontal reading of
/// the value row).
fn filter_list_key(
    session: &mut SessionView,
    focus: FilterFocus,
    key: KeyEvent,
    text: bool,
) -> Option<SessionAction> {
    let SessionMode::FilterPanel { draft } = &mut session.ui.mode else {
        return None;
    };
    match focus {
        FilterFocus::Checks => {
            let delta = match key.code {
                KeyCode::Down | KeyCode::Char('j') => 1,
                KeyCode::Up | KeyCode::Char('k') => -1,
                _ => return None,
            };
            draft.move_cursor(delta, FilterRow::rows(text).len());
            Some(SessionAction::None)
        }
        FilterFocus::FileType => {
            let delta = match key.code {
                KeyCode::Right | KeyCode::Down => 1,
                KeyCode::Left | KeyCode::Up => -1,
                _ => return None,
            };
            draft.cycle_file_type(delta);
            draft.error = None;
            Some(SessionAction::None)
        }
        _ => None,
    }
}

/// Handle a key for the open settings modal.
///
/// The modal owns only `Esc`; `Enter` toggles the highlighted entry
/// through its `OptionList` child.
fn handle_settings_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    if !matches!(session.ui.mode, SessionMode::Settings) {
        return None;
    }
    let cmd = lookup(KeyScope::Settings, key)?;
    Some(execute(cmd, session))
}

/// Handle a key for the open session info modal.
///
/// The modal is a pure viewer: `Enter` and `Esc` both close it, every
/// other key is ignored (its exclusive input layer keeps the shell and
/// the table from seeing it).
fn handle_session_info_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    if !matches!(session.ui.mode, SessionMode::Info) {
        return None;
    }
    let cmd = lookup(KeyScope::SessionInfo, key)?;
    Some(execute(cmd, session))
}

/// Handle a key for the open sync approval modal.
///
/// The modal owns `y`/`Enter` (execute) and `n`/`Esc` (reject, i.e. close
/// and keep the preview); the scroll keys pass through to its `ScrollView`
/// child, which scrolls the plan list.
fn handle_sync_confirm_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    if !matches!(session.ui.mode, SessionMode::SyncConfirm) {
        return None;
    }
    let cmd = lookup(KeyScope::SyncConfirm, key)?;
    if matches!(cmd, Cmd::PanelClose) {
        // Rejecting discards the plan; the next sync command plans afresh
        // from the filesystem state.
        if let Some(dir) = session.dir_mut() {
            dir.pending_sync = None;
        }
    }
    Some(execute(cmd, session))
}

/// Handle a key for the open content-edit confirmation modal.
///
/// The modal owns `y`/`Enter` (write the staged edit back) and `n`/`Esc`
/// (discard it); every other key stays unclaimed by the session.
fn handle_text_confirm_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    if !matches!(session.ui.mode, SessionMode::TextConfirm) {
        return None;
    }
    let cmd = lookup(KeyScope::TextConfirm, key)?;
    if matches!(cmd, Cmd::PanelClose) {
        // Rejecting discards the staged edit; the next content command
        // stages a fresh one from the current selection.
        if let Some(text) = session.text_mut() {
            text.pending_text_op = None;
        }
    }
    Some(execute(cmd, session))
}

/// Stage a content-level edit (issue #114) for the current text
/// selection.
///
/// The rewrite is computed from the session's retained source contents
/// and staged as the pending edit of the text view; the confirmation
/// modal shows it and the controller performs the write-back on
/// approval. A selection that carries no source line is a silent no-op,
/// like an empty transfer.
fn stage_text_op(
    session: &mut SessionView,
    side: TextSide,
    op: TextOp,
) -> SessionAction {
    let Some(selection) = session.text_selection() else {
        return SessionAction::None;
    };
    let Some(text) = session.text_mut() else {
        return SessionAction::None;
    };
    // The command's side is the one the operation reads from; make it
    // the highlighted content side so the view matches what will run.
    text.content_side = side;
    let Some(edit) = apply_text_op(
        &text.source.left,
        &text.source.right,
        &text.merged_rows,
        selection.rows,
        side,
        op,
    ) else {
        return SessionAction::None;
    };
    text.pending_text_op = Some(edit);
    session.ui.mode = SessionMode::TextConfirm;
    SessionAction::None
}

/// Handle a key for the open save-overwrite prompt.
///
/// The prompt owns `y` (replace the saved session) and `n`/`Esc` (take
/// the name back to the input); `j`/`k`/`Enter` pass through to its
/// `OptionList` child, which confirms the highlighted option.
fn handle_save_overwrite_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    if !matches!(session.ui.mode, SessionMode::SaveOverwrite { .. }) {
        return None;
    }
    let cmd = lookup(KeyScope::SaveOverwrite, key)?;
    Some(execute(cmd, session))
}

/// Handle a key for the open report modal.
///
/// `Enter` generates the report from every section except the format list
/// (where the `Select` child owns it to confirm the highlighted format);
/// `Esc` closes and `Tab` moves the focus; printable keys edit the
/// destination path while it has focus.
fn handle_report_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    let focus = match &session.ui.mode {
        SessionMode::Report { draft } => draft.focus,
        _ => return None,
    };
    if key.code == KeyCode::Enter && focus != ReportFocus::Format {
        return Some(generate_report_action(session));
    }
    if let Some(cmd) = lookup(KeyScope::Report, key) {
        return Some(match cmd {
            Cmd::PanelClose => {
                session.ui.mode = SessionMode::Normal;
                SessionAction::None
            }
            Cmd::PanelFocusNext => {
                if let SessionMode::Report { draft } = &mut session.ui.mode {
                    draft.focus = next_report_focus(draft.focus);
                }
                SessionAction::None
            }
            _ => SessionAction::None,
        });
    }
    if focus == ReportFocus::Destination
        && let SessionMode::Report { draft } = &mut session.ui.mode
        && edit_text(&mut draft.destination, &mut draft.cursor, key)
    {
        draft.error = None;
        return Some(SessionAction::None);
    }
    None
}

/// Apply the filter panel draft to the session and close the panel.
///
/// An invalid criterion keeps the panel open and surfaces the message in
/// [`FilterDraft::error`](crate::state::FilterDraft::error) instead of
/// silently dropping the filter: unparsable size or date texts are
/// reported by the draft's parse helpers, and broken tokens or content
/// regexes through
/// [`compilation_errors`](cocomo_lib::filter::FilterSet::compilation_errors)
/// of the compiled set. The draft owns the complete criteria set — the
/// seed folded any persisted tokens and typed fields into it — so the
/// compiled [`FilterDef`] is built fresh from the draft, and a draft
/// without any criterion clears the filter entirely. On a text session
/// the draft carries only the chunk mask: the field sections are absent
/// there, so nothing is compiled and the mask lands on the text view
/// instead of the folder display filters.
fn apply_filter_draft(session: &mut SessionView) -> SessionAction {
    let text = session.content.is_text();
    let draft = match &session.ui.mode {
        SessionMode::FilterPanel { draft } => (**draft).clone(),
        _ => return SessionAction::None,
    };
    if text {
        session.ui.mode = SessionMode::Normal;
        // Snaps the text cursor back onto the new display list.
        session.set_chunk_filters(draft.chunks);
        return SessionAction::None;
    }
    let (size_min, size_max) = match FilterDef::parse_sizes(&draft.size) {
        Ok(bounds) => bounds,
        Err(message) => return keep_filter_panel_open(session, message),
    };
    let (date_after, date_before) = match FilterDef::parse_dates(&draft.date) {
        Ok(bounds) => bounds,
        Err(message) => return keep_filter_panel_open(session, message),
    };
    let def = FilterDef {
        // The draft owns the complete token list — the seed folded any
        // persisted `filter_rules` entries into it — so the separate
        // rule entries are replaced, not appended to.
        pattern: draft.pattern.clone(),
        rules: Vec::new(),
        file_type: draft.file_type,
        ignore_system: !draft.show_system,
        size_min,
        size_max,
        date_after,
        date_before,
        content: (!draft.content.trim().is_empty())
            .then(|| draft.content.trim().to_owned()),
    };
    let name_filter = def.compile();
    if let Some(filter) = &name_filter {
        let errors = filter.set.compilation_errors();
        if !errors.is_empty() {
            return keep_filter_panel_open(session, errors.join("; "));
        }
    }
    session.ui.mode = SessionMode::Normal;
    session.ui.name_filter = name_filter;
    let scan_content = session
        .ui
        .name_filter
        .as_ref()
        .is_some_and(|f| f.set.has_content_filter());
    if let Some(dir) = session.dir_mut() {
        dir.display.show_statuses = draft.statuses;
        dir.display.show_hidden = draft.show_hidden;
        // A new or cleared content criterion invalidates the previous
        // scan results; without a criterion the set stays cleared and
        // the rule simply does not apply (issue #97, phase 4).
        dir.set_content_matches(None);
    }
    session.set_cursor(Some(0));
    if scan_content {
        SessionAction::ScanContent
    } else {
        SessionAction::None
    }
}

/// Keep the filter panel open and surface `message` as its error line.
fn keep_filter_panel_open(
    session: &mut SessionView,
    message: String,
) -> SessionAction {
    if let SessionMode::FilterPanel { draft } = &mut session.ui.mode {
        draft.error = Some(message);
    }
    SessionAction::None
}

/// Exchange the two sides of the session and re-orient the loaded result.
///
/// The comparison is mirrored in place (no filesystem access), so the swap
/// is instant and involutive. While a compare or recompare is still in
/// flight the command is a no-op: the pending result would arrive built
/// for the old orientation.
fn swap_sides(session: &mut SessionView) {
    match &session.content {
        SessionContent::Dir(dir) if dir.comparison.is_none() => return,
        SessionContent::Text(text) if text.text_diff.is_none() => return,
        _ => {}
    }
    // The dir cursor follows the selected entry by path, mirroring how
    // the GUI keeps the selection across a swap.
    let selected = session.selected_row().map(|row| row.rel_path.clone());
    std::mem::swap(&mut session.core.left, &mut session.core.right);
    session.core.name = session.core.left.pair_title(&session.core.right);
    let is_dir = session.content.is_dir();
    match &mut session.content {
        SessionContent::Dir(dir) => {
            if let Some(comparison) = &mut dir.comparison {
                comparison.swap_sides();
            }
            dir.display.show_statuses = dir.display.show_statuses.swapped();
            // The staged sync plan refers to the old orientation.
            dir.pending_sync = None;
            // So does a content scan against the old comparison: the
            // controller re-derives the matches with the next scan
            // (issue #97, phase 4).
            dir.set_content_matches(None);
        }
        SessionContent::Text(text) => {
            std::mem::swap(&mut text.source.left, &mut text.source.right);
            text.recompare_with_rules();
            // The staged content edit refers to the old orientation.
            text.pending_text_op = None;
        }
    }
    if is_dir {
        let index = selected
            .as_deref()
            .and_then(|path| session.row_index_of(path));
        session.set_cursor(Some(index.unwrap_or(0)));
    } else {
        // The mirrored diff aligns the same rows; keep the cursor where
        // it is but drop the drag anchor, which belongs to the old
        // orientation (`set_cursor` clears it).
        let index = session.ui.table_state.selected();
        session.set_cursor(index);
    }
}

/// Run a session-scoped [`Cmd`] activated from the menu bar.
///
/// The menu items map onto the same commands the keybindings execute, so a
/// click and its keyboard shortcut cannot drift apart. The controller
/// dispatches the returned action like any key-derived one.
pub fn run_menu_command(session: &mut SessionView, cmd: Cmd) -> SessionAction {
    execute(cmd, session)
}

/// Build the report action from the modal draft.
///
/// An empty destination keeps the modal open with a validation message;
/// otherwise the draft converts to a `ReportConfig` and the controller
/// runs the generation.
fn generate_report_action(session: &mut SessionView) -> SessionAction {
    let (format, config, destination) = match &session.ui.mode {
        SessionMode::Report { draft } => (
            draft.format,
            draft.config(),
            draft.destination.trim().to_string(),
        ),
        _ => return SessionAction::None,
    };
    if destination.is_empty() {
        if let SessionMode::Report { draft } = &mut session.ui.mode {
            draft.error = Some("Enter an output path.".to_string());
        }
        return SessionAction::None;
    }
    SessionAction::GenerateReport {
        format,
        config: ReportSelection(config),
        destination: PathBuf::from(destination),
    }
}

/// Handle a key while the export-patch modal is open.
///
/// `Enter` exports (see [`export_patch_action`]), `Esc` closes the modal,
/// `Tab` is consumed as a focus no-op (the modal has a single section),
/// and every other editable key edits the destination buffer. Keys the
/// modal does not own fall through to the shell like in the report modal.
fn handle_export_patch_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    if key.code == KeyCode::Enter {
        return Some(export_patch_action(session));
    }
    if let Some(cmd) = lookup(KeyScope::PatchModal, key) {
        return Some(match cmd {
            Cmd::PanelClose => {
                session.ui.mode = SessionMode::Normal;
                SessionAction::None
            }
            Cmd::PanelFocusNext => SessionAction::None,
            _ => SessionAction::None,
        });
    }
    if let SessionMode::ExportPatch { draft } = &mut session.ui.mode
        && edit_text(&mut draft.destination, &mut draft.cursor, key)
    {
        draft.error = None;
        return Some(SessionAction::None);
    }
    None
}

/// Build the export action from the modal draft.
///
/// An empty destination keeps the modal open with a validation message;
/// otherwise the controller generates the patch and writes it.
fn export_patch_action(session: &mut SessionView) -> SessionAction {
    let destination = match &session.ui.mode {
        SessionMode::ExportPatch { draft } => {
            draft.destination.trim().to_string()
        }
        _ => return SessionAction::None,
    };
    if destination.is_empty() {
        if let SessionMode::ExportPatch { draft } = &mut session.ui.mode {
            draft.error = Some("Enter an output path.".to_string());
        }
        return SessionAction::None;
    }
    SessionAction::ExportPatch {
        destination: PathBuf::from(destination),
    }
}

/// Handle a key while the apply-patch modal is open.
///
/// `Enter` submits (see [`apply_patch_action`]), `Esc` closes the modal,
/// `Tab` cycles the focus between the side selector and the path input,
/// `Up`/`Down` while the selector is focused flip the target side, and
/// every other editable key edits the path buffer. Keys the modal does not
/// own fall through to the shell like in the export-patch modal.
fn handle_apply_patch_key(
    session: &mut SessionView,
    key: KeyEvent,
) -> Option<SessionAction> {
    if key.code == KeyCode::Enter {
        return Some(apply_patch_action(session));
    }
    if let Some(cmd) = lookup(KeyScope::PatchModal, key) {
        return Some(match cmd {
            Cmd::PanelClose => {
                session.ui.mode = SessionMode::Normal;
                SessionAction::None
            }
            Cmd::PanelFocusNext => {
                if let SessionMode::ApplyPatch { draft } = &mut session.ui.mode
                {
                    draft.focus_path = !draft.focus_path;
                }
                SessionAction::None
            }
            _ => SessionAction::None,
        });
    }
    if let SessionMode::ApplyPatch { draft } = &mut session.ui.mode {
        if !draft.focus_path && matches!(key.code, KeyCode::Up | KeyCode::Down)
        {
            draft.side = draft.side.other();
            return Some(SessionAction::None);
        }
        if draft.focus_path
            && edit_text(&mut draft.patch_path, &mut draft.cursor, key)
        {
            draft.error = None;
            return Some(SessionAction::None);
        }
    }
    None
}

/// Build the apply action from the modal draft.
///
/// An empty path keeps the modal open with a validation message; otherwise
/// the controller reads the patch file and applies it to the draft's side.
fn apply_patch_action(session: &mut SessionView) -> SessionAction {
    let (side, patch_path) = match &session.ui.mode {
        SessionMode::ApplyPatch { draft } => {
            (draft.side, draft.patch_path.trim().to_string())
        }
        _ => return SessionAction::None,
    };
    if patch_path.is_empty() {
        if let SessionMode::ApplyPatch { draft } = &mut session.ui.mode {
            draft.error = Some("Enter a patch file path.".to_string());
        }
        return SessionAction::None;
    }
    SessionAction::ApplyPatch {
        side,
        patch_path: PathBuf::from(patch_path),
    }
}

/// Move the filter panel focus to the next section.
///
/// The folder panel cycles through the five field sections in panel order
/// and ends on the checkbox list; the text variant has no field sections,
/// so its checkbox list is the only section and keeps the focus.
fn next_filter_focus(focus: FilterFocus, text: bool) -> FilterFocus {
    if text {
        return FilterFocus::Checks;
    }
    match focus {
        FilterFocus::Pattern => FilterFocus::FileType,
        FilterFocus::FileType => FilterFocus::Size,
        FilterFocus::Size => FilterFocus::Date,
        FilterFocus::Date => FilterFocus::Content,
        FilterFocus::Content => FilterFocus::Checks,
        FilterFocus::Checks => FilterFocus::Pattern,
    }
}

/// Move the report modal focus to the next section.
fn next_report_focus(focus: ReportFocus) -> ReportFocus {
    match focus {
        ReportFocus::Format => ReportFocus::Destination,
        ReportFocus::Destination => ReportFocus::Options,
        ReportFocus::Options => ReportFocus::Format,
    }
}

/// Forward `key` to a `tui_input`-style editor over `value`/`cursor`.
///
/// Returns `true` when the key is an editing key (so the caller reports it
/// as consumed); anything else leaves the buffer untouched and reports
/// `false` so the key can reach a child component in the same layer.
pub(crate) fn edit_text(
    value: &mut String,
    cursor: &mut usize,
    key: KeyEvent,
) -> bool {
    let mut input = Input::new(std::mem::take(value)).with_cursor(*cursor);
    let request = match key.code {
        KeyCode::Char(c)
            if key.modifiers.is_empty()
                || key.modifiers == KeyModifiers::SHIFT =>
        {
            InputRequest::InsertChar(c)
        }
        KeyCode::Backspace => InputRequest::DeletePrevChar,
        KeyCode::Delete => InputRequest::DeleteNextChar,
        KeyCode::Left => InputRequest::GoToPrevChar,
        KeyCode::Right => InputRequest::GoToNextChar,
        KeyCode::Home => InputRequest::GoToStart,
        KeyCode::End => InputRequest::GoToEnd,
        _ => {
            *value = input.value().to_string();
            return false;
        }
    };
    input.handle(request);
    *value = input.value().to_string();
    *cursor = input.cursor();
    true
}

/// Forward an editing key to the save-name buffer.
///
/// The save prompt's exclusive input layer dispatches every non-command
/// key here, so the prompt is editable from its first frame (the focus
/// fix for issue #2). Returns `true` when the key edited the buffer.
pub(crate) fn edit_save_name(
    session: &mut SessionView,
    key: KeyEvent,
) -> bool {
    let SessionMode::SaveSession { name, cursor } = &mut session.ui.mode
    else {
        return false;
    };
    edit_text(name, cursor, key)
}

/// Forward an editing key to the new-comparison prompt's focused buffer.
///
/// The prompt's exclusive input layer dispatches every non-command key
/// here, mirroring [`edit_save_name`]. Returns `true` when the key edited
/// the focused buffer; the profile picker rows take no editing keys (the
/// dispatcher cycles them with the arrow keys instead).
pub(crate) fn edit_new_session(
    draft: &mut NewSessionDraft,
    key: KeyEvent,
) -> bool {
    let (value, cursor) = match draft.focus {
        NewSessionFocus::Left => (&mut draft.left, &mut draft.left_cursor),
        NewSessionFocus::Right => (&mut draft.right, &mut draft.right_cursor),
        NewSessionFocus::LeftProfile | NewSessionFocus::RightProfile => {
            return false;
        }
    };
    edit_text(value, cursor, key)
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use cocomo_lib::{
        DirComparison, DirEntry, DirEntryStatus, EntryInfo, Grammar,
        LocalEndpoints, SyncResult, TextCompareSettings, TransferAction,
        compare_texts, filter::FileTypeFilter,
    };
    use ratatui_kit::crossterm::event::KeyEvent;

    use super::*;
    use crate::state::{ChunkStatus, FilterDef, TextRules, TextSource};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, NONE)
    }

    /// Text session with 10 merged rows and diff groups at rows 2 and 6.
    fn text_session() -> SessionView {
        let local = LocalEndpoints::new();
        let left = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let right = "a\nb\nC\nd\ne\nf\nG\nh\ni\nj\n";
        let diff = compare_texts(left, right, &TextCompareSettings::new());
        SessionView::new_text_compare(
            local.endpoint(PathBuf::from("/left")),
            local.endpoint(PathBuf::from("/right")),
            diff,
            Grammar::plain_text(),
            TextSource {
                left: left.to_string(),
                right: right.to_string(),
                rules: TextRules::default(),
            },
        )
    }

    /// Dir session with three entries.
    fn dir_session() -> SessionView {
        let local = LocalEndpoints::new();
        let entries = (0..3)
            .map(|i| DirEntry {
                name: format!("entry{i}"),
                status: DirEntryStatus::LeftNewer,
                left: None,
                right: None,
                center: None,
                sub_entries: None,
                name_conflict: false,
            })
            .collect();
        let mut session = SessionView::new_dir_compare(
            local.endpoint(PathBuf::from("/left")),
            local.endpoint(PathBuf::from("/right")),
            false,
        );
        session.set_comparison(Some(DirComparison {
            entries,
            ..Default::default()
        }));
        session
    }

    fn press(
        session: &mut SessionView,
        code: KeyCode,
    ) -> Option<SessionAction> {
        handle_session_key(session, key(code))
    }

    /// Dir session with one left-only, one right-only, and one differing
    /// entry, each present on exactly the sides its status implies.
    fn dir_session_with_sides() -> SessionView {
        let local = LocalEndpoints::new();
        let info = |name: &str| EntryInfo {
            name: name.into(),
            path: name.into(),
            is_dir: false,
            ..Default::default()
        };
        let entry = |name: &str, status, left: bool, right: bool| DirEntry {
            name: name.into(),
            status,
            left: left.then(|| info(name)),
            right: right.then(|| info(name)),
            center: None,
            sub_entries: None,
            name_conflict: false,
        };
        let mut session = SessionView::new_dir_compare(
            local.endpoint(std::path::PathBuf::from("/left")),
            local.endpoint(std::path::PathBuf::from("/right")),
            false,
        );
        session.set_comparison(Some(DirComparison {
            entries: vec![
                entry(
                    "left-only.txt",
                    DirEntryStatus::LeftOrphan,
                    true,
                    false,
                ),
                entry(
                    "right-only.txt",
                    DirEntryStatus::RightOrphan,
                    false,
                    true,
                ),
                entry("both.txt", DirEntryStatus::LeftNewer, true, true),
            ],
            ..Default::default()
        }));
        session
    }

    /// Dir session with one expandable directory (`sub/` with two files)
    /// and one top-level file.
    fn dir_session_with_tree() -> SessionView {
        let local = LocalEndpoints::new();
        let file = |name: &str, path: &str| DirEntry {
            name: name.into(),
            status: DirEntryStatus::LeftNewer,
            left: Some(EntryInfo {
                name: name.into(),
                path: path.into(),
                ..Default::default()
            }),
            right: Some(EntryInfo {
                name: name.into(),
                path: path.into(),
                ..Default::default()
            }),
            center: None,
            sub_entries: None,
            name_conflict: false,
        };
        let mut sub = file("sub", "sub");
        sub.left.as_mut().unwrap().is_dir = true;
        sub.right.as_mut().unwrap().is_dir = true;
        // Sub-entries carry bare names and root-relative paths, exactly as
        // the scanner produces them.
        sub.sub_entries = Some(Arc::new(DirComparison {
            entries: vec![
                file("a.txt", "sub/a.txt"),
                file("b.txt", "sub/b.txt"),
            ],
            ..Default::default()
        }));
        let mut session = SessionView::new_dir_compare(
            local.endpoint(PathBuf::from("/left")),
            local.endpoint(PathBuf::from("/right")),
            false,
        );
        session.set_comparison(Some(DirComparison {
            entries: vec![sub, file("top.txt", "top.txt")],
            ..Default::default()
        }));
        session
    }

    #[test]
    fn row_count_matches_session_type() {
        assert_eq!(dir_session().row_count(), 3);
        assert_eq!(text_session().row_count(), 10);
    }

    #[test]
    fn enter_joins_relative_entry_path_onto_root() {
        let local = LocalEndpoints::new();
        // Regression: an entry's `path` is relative to the comparison root,
        // so opening it must join onto the endpoint path, not replace it
        // (replacing dropped the root and produced a "not found" error).
        let mut session = SessionView::new_dir_compare(
            local.endpoint(PathBuf::from("/left")),
            local.endpoint(PathBuf::from("/right")),
            false,
        );
        session.set_comparison(Some(DirComparison {
            entries: vec![
                DirEntry {
                    name: "sub".into(),
                    status: DirEntryStatus::LeftNewer,
                    left: Some(EntryInfo {
                        name: "sub".into(),
                        path: "sub".into(),
                        is_dir: true,
                        ..Default::default()
                    }),
                    right: Some(EntryInfo {
                        name: "sub".into(),
                        path: "sub".into(),
                        is_dir: true,
                        ..Default::default()
                    }),
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "orphan.txt".into(),
                    status: DirEntryStatus::LeftOrphan,
                    left: Some(EntryInfo {
                        name: "orphan.txt".into(),
                        path: "orphan.txt".into(),
                        is_dir: false,
                        ..Default::default()
                    }),
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        }));

        // A directory present on both sides opens a dir comparison rooted at
        // `<root>/sub` on each side.
        session.ui.table_state.select(Some(0));
        match press(&mut session, KeyCode::Enter) {
            Some(SessionAction::OpenDir { left, right }) => {
                assert_eq!(left.path(), Path::new("/left/sub"));
                assert_eq!(right.path(), Path::new("/right/sub"));
            }
            other => panic!("expected OpenDir, got {other:?}"),
        }

        // A file present only on the left opens a text diff; the missing
        // right side falls back to `<root>/orphan.txt`.
        session.ui.table_state.select(Some(1));
        match press(&mut session, KeyCode::Enter) {
            Some(SessionAction::OpenFile { left, right }) => {
                assert_eq!(left.path(), Path::new("/left/orphan.txt"));
                assert_eq!(right.path(), Path::new("/right/orphan.txt"));
            }
            other => panic!("expected OpenFile, got {other:?}"),
        }
    }

    #[test]
    fn j_k_navigate_text_rows() {
        // Regression: j/k used to derive the row count from
        // `filtered_entries()`, which is empty for text sessions.
        let mut session = text_session();
        assert!(press(&mut session, KeyCode::Char('j')).is_some());
        assert_eq!(session.ui.table_state.selected(), Some(0));
        press(&mut session, KeyCode::Char('j'));
        assert_eq!(session.ui.table_state.selected(), Some(1));
        press(&mut session, KeyCode::Char('k'));
        assert_eq!(session.ui.table_state.selected(), Some(0));
        // Clamped at the top.
        press(&mut session, KeyCode::Char('k'));
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn shift_g_jumps_to_bounds() {
        let mut session = text_session();
        press(&mut session, KeyCode::Char('G'));
        assert_eq!(session.ui.table_state.selected(), Some(9));
        press(&mut session, KeyCode::Char('j'));
        // Clamped at the bottom.
        assert_eq!(session.ui.table_state.selected(), Some(9));
        press(&mut session, KeyCode::Char('g'));
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn navigate_moves_multiple_rows_and_clamps() {
        // The mouse wheel drives `navigate` with magnitudes > 1; the
        // selection clamps at both ends instead of wrapping.
        let mut session = text_session();
        navigate(&mut session, 3);
        assert_eq!(session.ui.table_state.selected(), Some(0));
        navigate(&mut session, 3);
        assert_eq!(session.ui.table_state.selected(), Some(3));
        navigate(&mut session, 3);
        assert_eq!(session.ui.table_state.selected(), Some(6));
        // Overshooting the last row clamps to it (the session has 10 rows).
        navigate(&mut session, 3);
        assert_eq!(session.ui.table_state.selected(), Some(9));
        navigate(&mut session, -5);
        assert_eq!(session.ui.table_state.selected(), Some(4));
        navigate(&mut session, -10);
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn n_jumps_to_next_diff_and_wraps() {
        let mut session = text_session();
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Char('n'));
        assert_eq!(session.ui.table_state.selected(), Some(2));
        press(&mut session, KeyCode::Char('n'));
        assert_eq!(session.ui.table_state.selected(), Some(6));
        // Wrap to the first group.
        press(&mut session, KeyCode::Char('n'));
        assert_eq!(session.ui.table_state.selected(), Some(2));
    }

    #[test]
    fn keyboard_navigation_clears_the_drag_anchor() {
        let mut session = dir_session();
        session.ui.table_state.select(Some(1));
        session.ui.selection_anchor = Some(0);

        press(&mut session, KeyCode::Char('j'));
        assert_eq!(session.ui.selection_anchor, None);

        session.ui.selection_anchor = Some(0);
        press(&mut session, KeyCode::Char('G'));
        assert_eq!(session.ui.selection_anchor, None);

        session.ui.selection_anchor = Some(0);
        press(&mut session, KeyCode::Esc);
        assert_eq!(session.ui.selection_anchor, None);
    }

    #[test]
    fn run_menu_command_executes_session_commands() {
        let mut session = dir_session();
        // `Filter`'s equal toggle hides identical entries and resets the
        // cursor.
        session.ui.table_state.select(Some(2));
        let action = run_menu_command(
            &mut session,
            Cmd::ToggleStatusFilter(StatusFilter::Equal),
        );
        assert!(matches!(action, SessionAction::None));
        assert!(!session.dir().unwrap().shows_equal());
        assert_eq!(session.ui.table_state.selected(), Some(0));

        // `Sessions` opens the app-level browser and asks for the saved
        // list; the session itself stays in normal mode.
        let action = run_menu_command(&mut session, Cmd::OpenSessionBrowser);
        assert!(matches!(action, SessionAction::OpenSessionBrowser));
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn sync_commands_plan_with_their_operation() {
        let mut session = dir_session();
        for (cmd, expected) in [
            (Cmd::SyncLeftRight, SyncOperation::MirrorLeft),
            (Cmd::SyncRightLeft, SyncOperation::MirrorRight),
            (Cmd::SyncBoth, SyncOperation::UpdateBoth),
            (Cmd::SyncUpdateLeft, SyncOperation::CopyLeft),
            (Cmd::SyncUpdateRight, SyncOperation::CopyRight),
        ] {
            let action = run_menu_command(&mut session, cmd);
            assert_eq!(
                action,
                SessionAction::PlanSync {
                    operation: expected
                }
            );
            // The operation is recorded so the confirm modal can label
            // itself and the execute snapshot can pick it up.
            assert_eq!(session.dir().unwrap().sync_operation, expected);
        }
    }

    #[test]
    fn toggle_status_filter_flips_display_flags() {
        let mut session = dir_session();
        session.ui.table_state.select(Some(2));
        run_menu_command(
            &mut session,
            Cmd::ToggleStatusFilter(StatusFilter::Equal),
        );
        assert!(!session.dir().unwrap().shows_equal());
        run_menu_command(
            &mut session,
            Cmd::ToggleStatusFilter(StatusFilter::Orphans),
        );
        let show = session.dir().unwrap().display.show_statuses;
        assert!(!StatusFilter::Orphans.is_shown(show));
        assert!(StatusFilter::Different.is_shown(show));
        // Like the other filter toggles, the cursor resets.
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn umbrella_toggle_flips_both_sub_bits() {
        let mut session = dir_session();
        // Toggling the different umbrella clears both direction bits.
        run_menu_command(
            &mut session,
            Cmd::ToggleStatusFilter(StatusFilter::Different),
        );
        let show = session.dir().unwrap().display.show_statuses;
        assert!(!show.intersects(DirEntryStatus::DIFFERENT));

        // A sub toggle flips one bit; its umbrella reads unchecked while
        // the sibling bit survives.
        run_menu_command(
            &mut session,
            Cmd::ToggleStatusFilter(StatusFilter::LeftNewer),
        );
        let show = session.dir().unwrap().display.show_statuses;
        assert!(StatusFilter::LeftNewer.is_shown(show));
        assert!(!StatusFilter::RightNewer.is_shown(show));
        assert!(!StatusFilter::Different.is_shown(show));
    }

    #[test]
    fn toggle_hidden_flips_the_hidden_group() {
        let mut session = dir_session();
        run_menu_command(&mut session, Cmd::ToggleHidden);
        assert!(!session.dir().unwrap().shows_hidden());
        run_menu_command(&mut session, Cmd::ToggleHidden);
        assert!(session.dir().unwrap().shows_hidden());
    }

    #[test]
    fn show_all_filters_restores_every_group() {
        let mut session = dir_session();
        run_menu_command(&mut session, Cmd::ToggleHidden);
        run_menu_command(
            &mut session,
            Cmd::ToggleStatusFilter(StatusFilter::Orphans),
        );
        run_menu_command(&mut session, Cmd::ShowAllFilters);
        let dir = session.dir().unwrap();
        assert_eq!(dir.display.show_statuses, DirEntryStatus::all());
        assert!(dir.display.show_hidden);
    }

    #[test]
    fn filter_toggle_digits_and_show_all_are_bound_in_dir_scope() {
        // The digit bindings mirror the panel and menu order exactly.
        let cases = [
            (KeyCode::Char('1'), Cmd::ToggleHidden),
            (
                KeyCode::Char('2'),
                Cmd::ToggleStatusFilter(StatusFilter::Equal),
            ),
            (
                KeyCode::Char('3'),
                Cmd::ToggleStatusFilter(StatusFilter::Different),
            ),
            (
                KeyCode::Char('4'),
                Cmd::ToggleStatusFilter(StatusFilter::LeftNewer),
            ),
            (
                KeyCode::Char('5'),
                Cmd::ToggleStatusFilter(StatusFilter::RightNewer),
            ),
            (
                KeyCode::Char('6'),
                Cmd::ToggleStatusFilter(StatusFilter::Orphans),
            ),
            (
                KeyCode::Char('7'),
                Cmd::ToggleStatusFilter(StatusFilter::LeftOnly),
            ),
            (
                KeyCode::Char('8'),
                Cmd::ToggleStatusFilter(StatusFilter::RightOnly),
            ),
            (KeyCode::Char('F'), Cmd::ShowAllFilters),
        ];
        for (code, cmd) in cases {
            assert_eq!(
                lookup(KeyScope::DirNormal, key(code)),
                Some(cmd),
                "key {code:?}",
            );
        }
    }

    /// Text session whose diff carries one row of every chunk group:
    /// identical, changed, left-only and right-only.
    fn text_session_with_every_chunk() -> SessionView {
        let local = LocalEndpoints::new();
        let left = "a\nb\nc\nd\ne\n";
        let right = "a\nB\nX\nd\ne\n";
        let diff = compare_texts(left, right, &TextCompareSettings::new());
        SessionView::new_text_compare(
            local.endpoint(PathBuf::from("/left")),
            local.endpoint(PathBuf::from("/right")),
            diff,
            Grammar::plain_text(),
            TextSource {
                left: left.to_string(),
                rules: TextRules::default(),
                right: right.to_string(),
            },
        )
    }

    #[test]
    fn chunk_filter_digits_and_show_all_are_bound_in_text_scope() {
        let cases = [
            (
                KeyCode::Char('2'),
                Cmd::ToggleChunkFilter(ChunkFilter::Equal),
            ),
            (
                KeyCode::Char('3'),
                Cmd::ToggleChunkFilter(ChunkFilter::Different),
            ),
            (
                KeyCode::Char('4'),
                Cmd::ToggleChunkFilter(ChunkFilter::LeftOnly),
            ),
            (
                KeyCode::Char('5'),
                Cmd::ToggleChunkFilter(ChunkFilter::RightOnly),
            ),
            (KeyCode::Char('F'), Cmd::ShowAllFilters),
        ];
        for (code, cmd) in cases {
            assert_eq!(
                lookup(KeyScope::TextNormal, key(code)),
                Some(cmd),
                "key {code:?}"
            );
        }
        // The dir scope keeps its own digits: the chunk keys exist only
        // where a text view can show chunks.
        assert_eq!(
            lookup(KeyScope::DirNormal, key(KeyCode::Char('2'))),
            Some(Cmd::ToggleStatusFilter(StatusFilter::Equal))
        );
    }

    #[test]
    fn each_chunk_key_flips_exactly_one_group() {
        let mut session = text_session_with_every_chunk();
        let bindings = [
            ('2', ChunkFilter::Equal),
            ('3', ChunkFilter::Different),
            ('4', ChunkFilter::LeftOnly),
            ('5', ChunkFilter::RightOnly),
        ];
        let model_rows = session.text().unwrap().merged_rows.len();
        for (code, filter) in bindings {
            assert_eq!(session.text().unwrap().show_chunks, ChunkStatus::ALL);
            press(&mut session, KeyCode::Char(code));
            assert_eq!(
                session.text().unwrap().show_chunks,
                ChunkStatus::ALL - filter.mask(),
                "key {code}"
            );
            // The rows stay in the model: filtering is display-only.
            assert_eq!(session.text().unwrap().merged_rows.len(), model_rows);
            // Pressing the key again restores the group.
            press(&mut session, KeyCode::Char(code));
            assert_eq!(session.text().unwrap().show_chunks, ChunkStatus::ALL);
        }
    }

    #[test]
    fn show_all_key_resets_the_chunk_mask_on_a_text_session() {
        let mut session = text_session_with_every_chunk();
        session.set_cursor(Some(2));
        let model_under_cursor = session.text().unwrap().model_row(2).unwrap();
        press(&mut session, KeyCode::Char('2'));
        press(&mut session, KeyCode::Char('4'));
        assert_eq!(
            session.text().unwrap().show_chunks,
            ChunkStatus::ALL - ChunkStatus::EQUAL - ChunkStatus::LEFT_ONLY
        );
        press(&mut session, KeyCode::Char('F'));
        assert_eq!(session.text().unwrap().show_chunks, ChunkStatus::ALL);
        // `F` restores the mask without sending the cursor to the top: it
        // still addresses the row it sat on before the first toggle.
        let cursor = session.ui.table_state.selected().unwrap();
        assert_eq!(
            session.text().unwrap().model_row(cursor),
            Some(model_under_cursor)
        );
    }

    #[test]
    fn dir_filter_keys_stay_untouched_by_the_chunk_bindings() {
        let mut session = dir_session();
        // `2` and `F` keep their dir meaning on a dir session.
        press(&mut session, KeyCode::Char('2'));
        assert!(
            !StatusFilter::Equal
                .is_shown(session.dir().unwrap().display.show_statuses)
        );
        press(&mut session, KeyCode::Char('F'));
        assert_eq!(
            session.dir().unwrap().display.show_statuses,
            DirEntryStatus::all()
        );
        // A dir session has no chunk mask at all.
        assert!(session.text().is_none());
    }

    #[test]
    fn welcome_scope_owns_the_new_comparison_key() {
        // `n` opens the new-comparison prompt on the welcome screen...
        assert_eq!(
            lookup(KeyScope::Welcome, key(KeyCode::Char('n'))),
            Some(Cmd::StartNewSession)
        );
        // ...and nothing else: every other key falls through to the
        // shell's global bindings.
        assert!(lookup(KeyScope::Welcome, key(KeyCode::Char('q'))).is_none());
        assert!(lookup(KeyScope::Welcome, key(KeyCode::Char('j'))).is_none());
        // The session views bind `n` to diff navigation instead, but the
        // scopes never meet at runtime: the welcome handler only exists
        // while no session is open.
        assert_eq!(
            lookup(KeyScope::DirNormal, key(KeyCode::Char('n'))),
            Some(Cmd::NextDiff)
        );
        assert_eq!(
            lookup(KeyScope::TextNormal, key(KeyCode::Char('n'))),
            Some(Cmd::NextDiff)
        );
    }

    #[test]
    fn new_session_scope_owns_submit_focus_and_cancel() {
        assert_eq!(
            lookup(KeyScope::NewSession, key(KeyCode::Esc)),
            Some(Cmd::PanelClose)
        );
        assert_eq!(
            lookup(KeyScope::NewSession, key(KeyCode::Tab)),
            Some(Cmd::PanelFocusNext)
        );
        assert_eq!(
            lookup(KeyScope::NewSession, key(KeyCode::Enter)),
            Some(Cmd::PanelApply)
        );
        // Editing keys belong to the focused `Input`, not this scope.
        assert!(
            lookup(KeyScope::NewSession, key(KeyCode::Char('x'))).is_none()
        );
    }

    #[test]
    fn edit_new_session_targets_the_focused_buffer() {
        let mut draft = NewSessionDraft::default();
        // The left buffer has focus by default...
        assert!(edit_new_session(&mut draft, key(KeyCode::Char('a'))));
        assert_eq!(draft.left, "a");
        assert_eq!(draft.left_cursor, 1);
        assert!(draft.right.is_empty());
        // ...until Tab moves the focus to the right buffer.
        draft.focus = NewSessionFocus::Right;
        assert!(edit_new_session(&mut draft, key(KeyCode::Char('b'))));
        assert_eq!(draft.right, "b");
        assert_eq!(draft.right_cursor, 1);
        assert_eq!(draft.left, "a");
        // Backspace edits the focused buffer too.
        assert!(edit_new_session(&mut draft, key(KeyCode::Backspace)));
        assert_eq!(draft.right, "");
        // Keys the editor does not claim leave the buffer untouched and
        // report unclaimed.
        assert!(!edit_new_session(&mut draft, key(KeyCode::Down)));
        assert_eq!(draft.right, "");
    }

    #[test]
    fn edit_new_session_ignores_the_profile_picker_rows() {
        // The pickers are cycled by the dispatcher, never edited, so no
        // key may touch the endpoint buffers while one is focused.
        let mut draft = NewSessionDraft {
            focus: NewSessionFocus::LeftProfile,
            ..Default::default()
        };
        assert!(!edit_new_session(&mut draft, key(KeyCode::Char('a'))));
        assert!(!edit_new_session(&mut draft, key(KeyCode::Backspace)));
        assert!(!edit_new_session(&mut draft, key(KeyCode::Left)));
        assert!(!edit_new_session(&mut draft, key(KeyCode::Right)));
        assert!(draft.left.is_empty());
        draft.focus = NewSessionFocus::RightProfile;
        assert!(!edit_new_session(&mut draft, key(KeyCode::Char('b'))));
        assert!(draft.right.is_empty());
    }

    #[test]
    fn menu_scope_owns_only_navigation_keys() {
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Char('j'))),
            Some(Cmd::MenuDown)
        );
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Down)),
            Some(Cmd::MenuDown)
        );
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Char('k'))),
            Some(Cmd::MenuUp)
        );
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Up)),
            Some(Cmd::MenuUp)
        );
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Enter)),
            Some(Cmd::MenuConfirm)
        );
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Esc)),
            Some(Cmd::MenuClose)
        );
        // The `←`/`→` menu switching lives in this scope, so the dir view
        // can use the cursor keys when no dropdown is open.
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Left)),
            Some(Cmd::MenuPrev)
        );
        assert_eq!(
            lookup(KeyScope::Menu, key(KeyCode::Right)),
            Some(Cmd::MenuNext)
        );
        // Plain session keys belong to the shell's swallow rule, not to
        // this scope.
        assert!(lookup(KeyScope::Menu, key(KeyCode::Char('x'))).is_none());
    }

    #[test]
    fn alt_accelerators_open_every_menu() {
        for (index, menu) in crate::menu::MENUS.iter().enumerate() {
            let key = KeyEvent::new(KeyCode::Char(menu.accel), ALT);
            assert_eq!(
                lookup(KeyScope::Global, key),
                Some(Cmd::MenuOpen(index)),
                "accel {} of menu {} is not bound",
                menu.accel,
                menu.title
            );
        }
    }

    #[test]
    fn alt_keys_never_fire_plain_bindings() {
        // Alt+S opens the Sessions menu instead of entering save mode.
        let alt_s = KeyEvent::new(KeyCode::Char('s'), ALT);
        assert!(lookup(KeyScope::DirNormal, alt_s).is_none());
        assert_eq!(lookup(KeyScope::Global, alt_s), Some(Cmd::MenuOpen(0)));
    }

    #[test]
    fn key_hint_returns_the_labelled_binding() {
        assert_eq!(key_hint(Cmd::OpenSessionBrowser), Some("O"));
        assert_eq!(key_hint(Cmd::ToggleHelp), Some("?"));
        // Dialog accelerators carry no help label, so no hint either.
        assert_eq!(key_hint(Cmd::DialogPick(TransferChoice::Left)), None);
        assert_eq!(key_hint(Cmd::MenuUp), None);
        // Labelled shell keys do report their hint.
        assert_eq!(key_hint(Cmd::MenuPrev), Some("←/→"));
    }

    #[test]
    fn shift_n_jumps_to_prev_diff_and_wraps() {
        // Regression: N used to search for groups *after* the cursor, so it
        // jumped forward instead of backward.
        let mut session = text_session();
        session.ui.table_state.select(Some(9));
        press(&mut session, KeyCode::Char('N'));
        assert_eq!(session.ui.table_state.selected(), Some(6));
        press(&mut session, KeyCode::Char('N'));
        assert_eq!(session.ui.table_state.selected(), Some(2));
        // Wrap to the last group.
        press(&mut session, KeyCode::Char('N'));
        assert_eq!(session.ui.table_state.selected(), Some(6));
    }

    #[test]
    fn unbound_keys_are_not_consumed() {
        let mut session = dir_session();
        // `x` is bound nowhere.
        assert_eq!(press(&mut session, KeyCode::Char('x')), None);
        // `q` is owned by the App shell, not the session handler.
        assert_eq!(press(&mut session, KeyCode::Char('q')), None);
        // The two-step sync keys `P`/`e` are gone; `S` is the only sync
        // entry point, and the operation is no longer cycled with `m`.
        // `P` now opens the apply-patch modal, but only in text sessions,
        // so it stays unbound here.
        assert_eq!(press(&mut session, KeyCode::Char('P')), None);
        assert_eq!(press(&mut session, KeyCode::Char('e')), None);
        assert_eq!(press(&mut session, KeyCode::Char('m')), None);
        assert_eq!(press(&mut session, KeyCode::Char('M')), None);
        // Dir-only keys are unbound in a text session (`1` toggles hidden
        // entries, which a text view has none of; `f` opens the panel on
        // both views).
        let mut session = text_session();
        assert_eq!(press(&mut session, KeyCode::Char('1')), None);
    }

    #[test]
    fn editing_mode_esc_cancels_and_other_keys_pass_through() {
        let mut session = dir_session();
        session.ui.mode = SessionMode::Search {
            query: "partial".into(),
        };
        let action = press(&mut session, KeyCode::Esc);
        assert_eq!(action, Some(SessionAction::None));
        assert_eq!(session.ui.mode, SessionMode::Normal);

        // While editing, printable keys are not owned by this handler.
        session.ui.mode = SessionMode::Search {
            query: String::new(),
        };
        assert_eq!(press(&mut session, KeyCode::Char('x')), None);
        // `q` cancels the mode instead of quitting.
        assert!(press(&mut session, KeyCode::Char('q')).is_some());
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn save_mode_carries_its_own_state() {
        let mut session = dir_session();
        session.ui.name_filter = Some(
            FilterDef {
                pattern: "keep*.txt".into(),
                ..Default::default()
            }
            .compile()
            .expect("token compiles"),
        );

        // Save mode owns its name buffer, preset with the tab title; the
        // name filter is untouched.
        assert_eq!(
            press(&mut session, KeyCode::Char('s')),
            Some(SessionAction::None)
        );
        assert!(matches!(&session.ui.mode,
            SessionMode::SaveSession { name, cursor }
                if name == "left vs right"
                    && *cursor == "left vs right".chars().count()
        ));
        assert_eq!(
            session.ui.name_filter.as_ref().unwrap().def.pattern,
            "keep*.txt"
        );

        // Cancelling drops the mode with it.
        assert!(press(&mut session, KeyCode::Char('q')).is_some());
        assert_eq!(session.ui.mode, SessionMode::Normal);

        // The browser is app-level: `O` only asks the controller to open
        // it, so the session mode is untouched.
        assert_eq!(
            press(&mut session, KeyCode::Char('O')),
            Some(SessionAction::OpenSessionBrowser)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn save_mode_presets_the_name_from_the_tab_title() {
        // Regression for issue #2 (defect 2): `s` entered SaveSession with
        // an empty name buffer in both the dir and the text normal scope,
        // instead of proposing the session's tab title as the preset.
        for mut session in [dir_session(), text_session()] {
            let title = session.tab_title().to_owned();
            assert_eq!(
                press(&mut session, KeyCode::Char('s')),
                Some(SessionAction::None)
            );
            assert!(
                matches!(&session.ui.mode,
                    SessionMode::SaveSession { name, .. } if *name == title),
                "expected the preset name {title:?}, got {:?}",
                session.ui.mode,
            );
        }
    }

    #[test]
    fn text_tabs_bind_save_sessions_and_settings() {
        let mut session = text_session();

        // The same session tools that the dir view offers are available on
        // a text tab in normal mode; the save prompt opens with the tab
        // title preset.
        assert_eq!(
            press(&mut session, KeyCode::Char('s')),
            Some(SessionAction::None)
        );
        assert!(matches!(
            &session.ui.mode,
            SessionMode::SaveSession { name, .. }
                if name == "left vs right"
        ));
        assert!(press(&mut session, KeyCode::Esc).is_some());
        assert_eq!(session.ui.mode, SessionMode::Normal);

        assert_eq!(
            press(&mut session, KeyCode::Char('O')),
            Some(SessionAction::OpenSessionBrowser)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);

        assert_eq!(
            press(&mut session, KeyCode::Char(',')),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Settings);
    }

    #[test]
    fn tab_switches_tabs_only_in_the_shell() {
        // Bare Tab and Ctrl+Tab belong to the shell; neither fires in the
        // session scopes, and a NONE-modifier binding never fires for a
        // Ctrl combination.
        assert_eq!(
            lookup(KeyScope::Global, key(KeyCode::Tab)),
            Some(Cmd::SwitchTab)
        );
        let ctrl_tab = KeyEvent::new(KeyCode::Tab, CTRL | KeyModifiers::SHIFT);
        assert_eq!(lookup(KeyScope::Global, ctrl_tab), Some(Cmd::SwitchTab));
        assert_eq!(lookup(KeyScope::DirNormal, ctrl_tab), None);
        assert_eq!(lookup(KeyScope::DirNormal, key(KeyCode::Tab)), None);
        assert_eq!(lookup(KeyScope::TextNormal, key(KeyCode::Tab)), None);
    }

    #[test]
    fn cursor_right_expands_and_cursor_left_collapses_the_selected_dir() {
        let mut session = dir_session_with_tree();
        assert_eq!(session.row_count(), 2);
        session.ui.table_state.select(Some(0));
        assert_eq!(
            press(&mut session, KeyCode::Right),
            Some(SessionAction::None)
        );
        assert_eq!(session.row_count(), 4);
        assert!(session.dir().unwrap().expanded.contains("sub"));
        // The children are visible and reachable by navigation.
        let rows = session.visible_rows();
        assert_eq!(rows[1].rel_path, "sub/a.txt");
        assert_eq!(rows[1].depth, 1);

        assert_eq!(
            press(&mut session, KeyCode::Left),
            Some(SessionAction::None)
        );
        assert_eq!(session.row_count(), 2);
        assert!(session.dir().unwrap().expanded.is_empty());
        // The selection stays on the directory row throughout.
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn cursor_right_on_a_file_row_is_a_noop() {
        let mut session = dir_session_with_tree();
        session.ui.table_state.select(Some(1));
        press(&mut session, KeyCode::Right);
        assert!(session.dir().unwrap().expanded.is_empty());
        assert_eq!(session.row_count(), 2);
    }

    #[test]
    fn expand_and_collapse_all_menu_commands_toggle_the_whole_tree() {
        let mut session = dir_session_with_tree();
        assert_eq!(session.row_count(), 2);
        assert!(matches!(
            run_menu_command(&mut session, Cmd::ExpandAllDirs),
            SessionAction::None
        ));
        assert_eq!(session.row_count(), 4);
        assert!(session.dir().unwrap().expanded.contains("sub"));

        assert!(matches!(
            run_menu_command(&mut session, Cmd::CollapseAllDirs),
            SessionAction::None
        ));
        assert_eq!(session.row_count(), 2);
        assert!(session.dir().unwrap().expanded.is_empty());
    }

    #[test]
    fn backspace_collapses_the_containing_directory() {
        let mut session = dir_session_with_tree();
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Right);
        // Select the second child (`sub/b.txt`, row 2).
        session.ui.table_state.select(Some(2));
        assert_eq!(
            press(&mut session, KeyCode::Backspace),
            Some(SessionAction::None)
        );
        // The subtree collapsed and the selection landed on the parent.
        assert_eq!(session.row_count(), 2);
        assert_eq!(session.ui.table_state.selected(), Some(0));
        assert!(session.dir().unwrap().expanded.is_empty());
    }

    #[test]
    fn backspace_at_the_root_still_steps_out() {
        let mut session = dir_session_with_tree();
        session.ui.table_state.select(Some(1));
        assert_eq!(
            press(&mut session, KeyCode::Backspace),
            Some(SessionAction::GoUp)
        );
    }

    #[test]
    fn enter_on_a_child_joins_its_root_relative_path() {
        // A nested entry's `path` is relative to the comparison root, so
        // opening it in a new tab must produce `<root>/sub/a.txt`.
        let mut session = dir_session_with_tree();
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Right);
        session.ui.table_state.select(Some(1));
        match press(&mut session, KeyCode::Enter) {
            Some(SessionAction::OpenFile { left, right }) => {
                assert_eq!(left.path(), Path::new("/left/sub/a.txt"));
                assert_eq!(right.path(), Path::new("/right/sub/a.txt"));
            }
            other => panic!("expected OpenFile, got {other:?}"),
        }
    }

    #[test]
    fn n_navigates_dir_differences() {
        // In the dir view, every non-identical entry is a difference group;
        // identical entries are skipped and the jump wraps.
        let mut session = dir_session();
        session.set_comparison(Some(DirComparison {
            entries: vec![
                DirEntry {
                    name: "a".into(),
                    status: DirEntryStatus::Equal,
                    left: None,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "b".into(),
                    status: DirEntryStatus::LeftNewer,
                    left: None,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "c".into(),
                    status: DirEntryStatus::Equal,
                    left: None,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                DirEntry {
                    name: "d".into(),
                    status: DirEntryStatus::LeftOrphan,
                    left: None,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        }));
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Char('n'));
        assert_eq!(session.ui.table_state.selected(), Some(1));
        press(&mut session, KeyCode::Char('n'));
        assert_eq!(session.ui.table_state.selected(), Some(3));
        // Wrap to the first difference.
        press(&mut session, KeyCode::Char('n'));
        assert_eq!(session.ui.table_state.selected(), Some(1));
        press(&mut session, KeyCode::Char('N'));
        assert_eq!(session.ui.table_state.selected(), Some(3));
    }

    #[test]
    fn c_d_and_v_open_the_transfer_dialog() {
        for (key, op) in [
            ('c', TransferOp::Copy),
            ('d', TransferOp::Delete),
            ('v', TransferOp::Move),
        ] {
            let mut session = dir_session_with_sides();
            session.ui.table_state.select(Some(0));
            assert_eq!(
                press(&mut session, KeyCode::Char(key)),
                Some(SessionAction::None)
            );
            assert_eq!(session.ui.mode, SessionMode::Transfer { op });
        }
    }

    #[test]
    fn c_d_v_run_text_content_ops_not_the_transfer_dialog() {
        // In a text session `c`/`d`/`v` address the selected line range
        // (issue #114), not the file-level transfer dialog: they claim
        // their keys but leave the mode alone.
        let mut session = text_session();
        for key in ['c', 'd', 'v'] {
            assert_eq!(
                press(&mut session, KeyCode::Char(key)),
                Some(SessionAction::None),
                "{key}"
            );
            assert_eq!(session.ui.mode, SessionMode::Normal, "{key}");
        }
    }

    #[test]
    fn dialog_needs_a_target_entry() {
        // The entries of `dir_session()` exist on neither side, so there is
        // nothing to copy or delete and the dialog stays closed.
        let mut session = dir_session();
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Char('c'));
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn dialog_accelerator_builds_the_transfer_items() {
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Char('c'));
        // `l` is the left → right accelerator of the copy dialog.
        match press(&mut session, KeyCode::Char('l')) {
            Some(SessionAction::Transfer { items }) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].action, TransferAction::CopyRight);
                assert_eq!(items[0].name, "left-only.txt");
                assert_eq!(items[0].rel_path, "left-only.txt");
                assert!(!items[0].is_dir);
            }
            other => panic!("expected Transfer, got {other:?}"),
        }
        // Confirming closes the dialog.
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn delete_both_transfers_one_item_per_side() {
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(2));
        press(&mut session, KeyCode::Char('d'));
        match press(&mut session, KeyCode::Char('b')) {
            Some(SessionAction::Transfer { items }) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].action, TransferAction::DeleteLeft);
                assert_eq!(items[1].action, TransferAction::DeleteRight);
            }
            other => panic!("expected Transfer, got {other:?}"),
        }
    }

    #[test]
    fn transfer_menu_command_executes_the_choice_directly() {
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(2));
        match run_menu_command(
            &mut session,
            Cmd::TransferExecute(TransferOp::Move, TransferChoice::Left),
        ) {
            SessionAction::Transfer { items } => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].action, TransferAction::MoveRight);
                assert_eq!(items[0].name, "both.txt");
            }
            other => panic!("expected Transfer, got {other:?}"),
        }
        // Unlike the `v` accelerator, the menu item never opens the dialog.
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn transfer_menu_command_ignores_choices_the_selection_lacks() {
        let mut session = dir_session_with_sides();
        // A right-only entry has no left side to move left → right.
        session.ui.table_state.select(Some(1));
        assert!(matches!(
            run_menu_command(
                &mut session,
                Cmd::TransferExecute(TransferOp::Move, TransferChoice::Left),
            ),
            SessionAction::None
        ));
        // "delete both" needs the entry on both sides; a left-only entry
        // contributes nothing.
        session.ui.table_state.select(Some(0));
        assert!(matches!(
            run_menu_command(
                &mut session,
                Cmd::TransferExecute(TransferOp::Delete, TransferChoice::Both),
            ),
            SessionAction::None
        ));
    }

    #[test]
    fn delete_both_menu_item_transfers_one_item_per_side() {
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(2));
        match run_menu_command(
            &mut session,
            Cmd::TransferExecute(TransferOp::Delete, TransferChoice::Both),
        ) {
            SessionAction::Transfer { items } => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].action, TransferAction::DeleteLeft);
                assert_eq!(items[1].action, TransferAction::DeleteRight);
            }
            other => panic!("expected Transfer, got {other:?}"),
        }
    }

    #[test]
    fn dialog_choice_transfers_every_target_in_the_drag_range() {
        // Range 0..=2 over left-only, right-only, and both: `l` (copy left
        // → right) applies to the two entries that have a left side, and
        // the right-only entry contributes nothing.
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(2));
        session.ui.selection_anchor = Some(0);
        press(&mut session, KeyCode::Char('c'));
        assert!(matches!(
            session.ui.mode,
            SessionMode::Transfer {
                op: TransferOp::Copy
            }
        ));
        match press(&mut session, KeyCode::Char('l')) {
            Some(SessionAction::Transfer { items }) => {
                assert_eq!(items.len(), 2);
                let names: Vec<&str> =
                    items.iter().map(|i| i.name.as_str()).collect();
                assert_eq!(names, vec!["left-only.txt", "both.txt"]);
                assert!(
                    items
                        .iter()
                        .all(|i| i.action == TransferAction::CopyRight)
                );
            }
            other => panic!("expected Transfer, got {other:?}"),
        }
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn dead_option_absorbs_its_accelerator() {
        // A right-only entry does not activate `left → right`, so `l` is a
        // no-op that leaves the dialog open; the active `r` still transfers.
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(1));
        press(&mut session, KeyCode::Char('c'));
        assert_eq!(
            press(&mut session, KeyCode::Char('l')),
            Some(SessionAction::None)
        );
        assert_eq!(
            session.ui.mode,
            SessionMode::Transfer {
                op: TransferOp::Copy
            }
        );
        match press(&mut session, KeyCode::Char('r')) {
            Some(SessionAction::Transfer { items }) => {
                assert_eq!(items[0].action, TransferAction::CopyLeft);
            }
            other => panic!("expected Transfer, got {other:?}"),
        }
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn dialog_abort_leaves_the_data_alone() {
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Char('d'));
        assert_eq!(
            press(&mut session, KeyCode::Esc),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);

        // `a` aborts just like Esc.
        press(&mut session, KeyCode::Char('d'));
        assert_eq!(
            press(&mut session, KeyCode::Char('a')),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn dialog_scope_owns_only_its_keys() {
        // While the dialog is open the session handler claims nothing but
        // `l`/`r`/`b`/`Esc`/`a`; `j` and the dir-scope commands stay
        // unbound (the dialog's exclusive input layer swallows them, so the
        // table behind cannot move).
        let mut session = dir_session_with_sides();
        session.ui.table_state.select(Some(0));
        press(&mut session, KeyCode::Char('d'));
        assert_eq!(press(&mut session, KeyCode::Char('j')), None);
        assert_eq!(session.ui.table_state.selected(), Some(0));
        // Dir-scope commands are unreachable until the dialog closes; `n`
        // is bound in the dir scope but not a dialog key.
        assert_eq!(press(&mut session, KeyCode::Char('n')), None);
        assert_eq!(
            session.ui.mode,
            SessionMode::Transfer {
                op: TransferOp::Delete
            }
        );
    }

    #[test]
    fn s_plans_sync_for_confirmation() {
        // `S` requests the dry-run plan; the controller opens the
        // confirmation modal once the plan arrives.
        let mut session = dir_session();
        assert_eq!(
            press(&mut session, KeyCode::Char('S')),
            Some(SessionAction::PlanSync {
                operation: SyncOperation::default()
            })
        );
    }

    #[test]
    fn sync_confirm_scope_owns_only_its_keys() {
        // While the approval modal is open it claims `y`/`Y`/`Enter`
        // (execute) and `n`/`N`/`Esc` (reject); `j` stays unbound so the
        // `ScrollView` child in the same input layer scrolls the plan list,
        // and the table behind the modal cannot move.
        let mut session = dir_session();
        for (code, action) in [
            (KeyCode::Char('y'), SessionAction::ExecuteSync),
            (KeyCode::Char('Y'), SessionAction::ExecuteSync),
            (KeyCode::Enter, SessionAction::ExecuteSync),
            (KeyCode::Char('n'), SessionAction::None),
            (KeyCode::Char('N'), SessionAction::None),
            (KeyCode::Esc, SessionAction::None),
        ] {
            session.ui.mode = SessionMode::SyncConfirm;
            assert_eq!(press(&mut session, code), Some(action), "{:?}", code);
            assert_eq!(session.ui.mode, SessionMode::Normal, "{:?}", code);
        }
        session.ui.mode = SessionMode::SyncConfirm;
        assert_eq!(press(&mut session, KeyCode::Char('j')), None);
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn save_overwrite_scope_routes_both_decisions() {
        // While the overwrite prompt is open it claims `y`/`Y` (replace
        // the saved session, re-saving with the clash check disabled) and
        // `n`/`N`/`Esc` (take the name back to the input); `j` stays
        // unbound so the `OptionList` child in the same input layer
        // navigates.
        let mut session = dir_session();
        for code in [KeyCode::Char('y'), KeyCode::Char('Y')] {
            session.ui.mode = SessionMode::SaveOverwrite {
                name: "left vs right".into(),
            };
            assert_eq!(
                press(&mut session, code),
                Some(SessionAction::SaveSession {
                    name: "left vs right".into(),
                    overwrite: true,
                }),
                "{:?}",
                code,
            );
            assert_eq!(session.ui.mode, SessionMode::Normal, "{:?}", code);
        }
        for code in [KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Esc] {
            session.ui.mode = SessionMode::SaveOverwrite {
                name: "left vs right".into(),
            };
            assert_eq!(
                press(&mut session, code),
                Some(SessionAction::None),
                "{:?}",
                code
            );
            // The clashed name is back in the focused prompt's buffer.
            assert!(
                matches!(&session.ui.mode,
                    SessionMode::SaveSession { name, cursor }
                        if name == "left vs right" && *cursor == 13),
                "{:?} -> {:?}",
                code,
                session.ui.mode,
            );
        }
        session.ui.mode = SessionMode::SaveOverwrite {
            name: "left vs right".into(),
        };
        assert_eq!(press(&mut session, KeyCode::Char('j')), None);
        assert!(matches!(session.ui.mode, SessionMode::SaveOverwrite { .. }));
    }

    #[test]
    fn slash_and_colon_open_editing_modes() {
        let mut session = dir_session();
        assert_eq!(
            press(&mut session, KeyCode::Char('/')),
            Some(SessionAction::None)
        );
        assert!(matches!(
            &session.ui.mode,
            SessionMode::Search { query } if query.is_empty()
        ));
        assert!(session.ui.mode.is_editing());
        // Esc (Editing scope) cancels the mode.
        press(&mut session, KeyCode::Esc);
        assert_eq!(session.ui.mode, SessionMode::Normal);

        assert_eq!(
            press(&mut session, KeyCode::Char(':')),
            Some(SessionAction::None)
        );
        assert!(matches!(
            &session.ui.mode,
            SessionMode::Command { input } if input.is_empty()
        ));
        assert!(session.ui.mode.is_editing());
    }

    #[test]
    fn help_lines_contain_all_labelled_bindings_of_their_scopes() {
        let lines =
            help_lines(&[KeyScope::TextNormal, KeyScope::Global], u16::MAX);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        for label in ["j/k", "g/G", "n/N", "Ctrl+W", "Tab", "q"] {
            assert!(text.contains(label), "missing `{label}` in `{text}`");
        }
        // The filter panel opens on both views, so its hint belongs in the
        // text help bar too, while the dir-only hidden toggle stays out. (The
        // global `Esc f` accel reads "file menu", so no menu label mentions
        // the hidden command either.)
        assert!(text.contains("filter"), "missing `filter` in `{text}`");
        assert!(!text.contains("hidden"));
    }

    #[test]
    fn help_lines_wrap_to_the_given_width() {
        let width: u16 = 40;
        let scopes = [KeyScope::TextNormal, KeyScope::Global];
        let wide = help_lines(&scopes, u16::MAX);
        let narrow = help_lines(&scopes, width);
        // Premise: the unwrapped bar is wider than the test width.
        assert!(
            wide.iter().map(|l| l.width()).sum::<usize>() > usize::from(width),
            "keymap too small to exercise wrapping",
        );
        assert!(narrow.len() > 1, "narrow width must wrap to several lines");
        for line in &narrow {
            assert!(
                line.width() <= usize::from(width),
                "line wider than `{width}`: `{line}`",
            );
        }
        // Wrapping must not drop items: the same bold key labels appear.
        let bold_labels = |lines: &[Line<'static>]| {
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
                .count()
        };
        assert_eq!(bold_labels(&narrow), bold_labels(&wide));
    }

    #[test]
    fn help_and_shortcut_keys_are_bound_in_the_shell() {
        // `?` (typed with Shift on US layouts) toggles the help bar while
        // F1 opens the shortcut overlay; a NONE-modifier binding still
        // fires for the Shift combo.
        let question = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT);
        assert_eq!(lookup(KeyScope::Global, question), Some(Cmd::ToggleHelp));
        assert_eq!(
            lookup(KeyScope::Global, key(KeyCode::F(1))),
            Some(Cmd::ToggleShortcuts)
        );
        assert_eq!(lookup(KeyScope::DirNormal, key(KeyCode::F(1))), None);
    }

    #[test]
    fn shortcut_sections_cover_every_labelled_binding() {
        let sections = shortcut_sections();
        let titles: Vec<&str> =
            sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["General", "Directory compare", "Text compare"]
        );
        // Every labelled binding of a section's scope shows up in it with
        // its key label and description.
        for &(title, scope) in SHORTCUT_SECTIONS {
            let section = sections.iter().find(|s| s.title == title).unwrap();
            for binding in KEYMAP.iter().filter(|b| b.scope == scope) {
                let Some((keys, description)) = binding.help else {
                    continue;
                };
                assert!(
                    section.items.iter().any(|i| {
                        i.keys == keys && i.description == description
                    }),
                    "section `{title}` misses `{keys} {description}`",
                );
            }
            // Unlabelled aliases stay out.
            let labelled = KEYMAP
                .iter()
                .filter(|b| b.scope == scope && b.help.is_some())
                .count();
            assert_eq!(section.items.len(), labelled);
        }
    }

    /// Press `Tab` until the checkbox list owns the keys (folder panel).
    fn focus_checkbox_list(session: &mut SessionView) {
        for _ in 0..5 {
            press(session, KeyCode::Tab);
        }
    }

    #[test]
    fn filter_panel_opens_seeded_and_applies_its_draft() {
        let mut session = dir_session();
        assert_eq!(
            press(&mut session, KeyCode::Char('f')),
            Some(SessionAction::None)
        );
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            panic!("expected FilterPanel mode");
        };
        // The draft mirrors the session's current display filters.
        assert_eq!(draft.statuses, DirEntryStatus::all());
        assert!(draft.show_hidden);
        assert_eq!(draft.file_type, FileTypeFilter::All);
        assert!(draft.size.is_empty());
        assert!(draft.date.is_empty());
        assert!(draft.content.is_empty());
        assert!(draft.show_system);

        // Typing edits the pattern buffer while it has focus.
        for c in "*.txt".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        // `Tab` cycles through the field sections into the checkbox list,
        // where typing no longer edits any buffer.
        focus_checkbox_list(&mut session);
        press(&mut session, KeyCode::Char('z'));
        // `Space` toggles the selected (hidden) checkbox.
        assert_eq!(
            press(&mut session, KeyCode::Char(' ')),
            Some(SessionAction::None)
        );
        // `Enter` applies the draft and closes the panel.
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
        // The tokens are compiled without an enable toggle.
        let filter = session.ui.name_filter.as_ref().unwrap();
        assert_eq!(filter.def.pattern, "*.txt");
        let file = DirEntry {
            name: "file.txt".to_string(),
            status: DirEntryStatus::LeftNewer,
            left: None,
            right: None,
            center: None,
            sub_entries: None,
            name_conflict: false,
        };
        let other = DirEntry {
            name: "sub".to_string(),
            ..file.clone()
        };
        assert!(filter.set.passes_entry(&file));
        assert!(!filter.set.passes_entry(&other));
        // The checkbox change lands in the session's display filters.
        assert!(!session.dir().unwrap().shows_hidden());
    }

    #[test]
    fn filter_panel_invalid_token_stays_open_with_error() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('f'));
        // A bare `(` is a valid glob now; the regex grammar is opted into
        // with the `re:` prefix, where `(` fails to compile.
        for c in "re:(".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        // Any non-empty token list is compiled on apply.
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            panic!("panel must stay open on an invalid token");
        };
        assert!(draft.error.is_some());
        assert!(session.ui.name_filter.is_none());
    }

    #[test]
    fn filter_panel_owns_the_checkbox_list_keys() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('f'));
        // Focus: Pattern -> … -> Checks.
        focus_checkbox_list(&mut session);
        // `j`/`k` and the arrows move the row cursor.
        press(&mut session, KeyCode::Char('j'));
        assert_eq!(selected_row(&session), 1);
        press(&mut session, KeyCode::Down);
        assert_eq!(selected_row(&session), 2);
        press(&mut session, KeyCode::Char('k'));
        assert_eq!(selected_row(&session), 1);
        press(&mut session, KeyCode::Up);
        assert_eq!(selected_row(&session), 0);
        // `Space` toggles the highlighted row (hidden) through the draft.
        press(&mut session, KeyCode::Char(' '));
        {
            let SessionMode::FilterPanel { draft } = &session.ui.mode else {
                panic!("panel must stay open");
            };
            assert!(!draft.show_hidden);
        }
        // Down past the system row to the "same / equal" row; `Space`
        // clears both equal bits.
        press(&mut session, KeyCode::Char('j'));
        press(&mut session, KeyCode::Char('j'));
        press(&mut session, KeyCode::Char(' '));
        {
            let SessionMode::FilterPanel { draft } = &session.ui.mode else {
                panic!("panel must stay open");
            };
            assert!(!draft.statuses.intersects(DirEntryStatus::EQUAL));
        }
        // `Enter` still applies from the list section.
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
        assert_eq!(
            session.dir().unwrap().display.show_statuses,
            DirEntryStatus::all() - DirEntryStatus::EQUAL
        );
        assert!(!session.dir().unwrap().shows_hidden());
    }

    #[test]
    fn filter_panel_cycles_the_file_type_row() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('f'));
        // A first `Tab` focuses the file-type row, where `Space` and the
        // arrows cycle the value and typed characters change nothing.
        press(&mut session, KeyCode::Tab);
        press(&mut session, KeyCode::Char(' '));
        press(&mut session, KeyCode::Char('x'));
        // A second `Tab` on the text fields would edit them; here the
        // value must sit on `dirs` after stepping forward twice more and
        // back once.
        press(&mut session, KeyCode::Right);
        press(&mut session, KeyCode::Down);
        press(&mut session, KeyCode::Left);
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            panic!("panel must stay open");
        };
        assert_eq!(draft.file_type, FileTypeFilter::Dirs);
        // The cycle wraps backwards from `all` to `symlinks`.
        for _ in 0..3 {
            press(&mut session, KeyCode::Left);
        }
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            unreachable!()
        };
        assert_eq!(draft.file_type, FileTypeFilter::Symlinks);
        // `Enter` applies the cycle even without any token: the typed
        // criterion alone compiles a filter.
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
        let filter = session.ui.name_filter.as_ref().unwrap();
        assert_eq!(filter.def.file_type, FileTypeFilter::Symlinks);
    }

    #[test]
    fn filter_panel_edits_the_size_date_and_content_fields() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('f'));
        // `Tab` three times reaches the size field (pattern → file type →
        // size).
        press(&mut session, KeyCode::Tab);
        press(&mut session, KeyCode::Tab);
        for c in "10..5k".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        // The next section holds the dates.
        press(&mut session, KeyCode::Tab);
        for c in "2026-01-02..".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        // The last text field holds the content regex.
        press(&mut session, KeyCode::Tab);
        for c in "TODO".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        // Applying a content criterion dispatches the async scan
        // (issue #97, phase 4).
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::ScanContent)
        );
        let filter = session.ui.name_filter.as_ref().unwrap();
        assert_eq!(filter.def.size_min, Some(10));
        assert_eq!(filter.def.size_max, Some(5 * 1024));
        let date = |text: &str| {
            Some(
                chrono::DateTime::parse_from_rfc3339(text)
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            )
        };
        assert_eq!(filter.def.date_after, date("2026-01-02T00:00:00Z"));
        assert_eq!(filter.def.date_before, None);
        assert_eq!(filter.def.content.as_deref(), Some("TODO"));
    }

    #[test]
    fn filter_panel_invalid_range_stays_open_with_error() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('f'));
        press(&mut session, KeyCode::Tab);
        press(&mut session, KeyCode::Tab);
        // A minimum above the maximum is rejected on apply.
        for c in "5k..10".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            panic!("panel must stay open on an invalid size range");
        };
        assert!(draft.error.is_some());
        assert!(session.ui.name_filter.is_none());
        // Editing the text clears the message again.
        press(&mut session, KeyCode::Backspace);
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            unreachable!()
        };
        assert!(draft.error.is_none());
    }

    #[test]
    fn filter_panel_invalid_content_regex_stays_open_with_error() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('f'));
        // Four `Tab`s reach the content field.
        for _ in 0..4 {
            press(&mut session, KeyCode::Tab);
        }
        for c in "TODO(".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            panic!("panel must stay open on an invalid regex");
        };
        assert!(draft.error.is_some());
        assert!(session.ui.name_filter.is_none());
    }

    #[test]
    fn filter_panel_system_checkbox_drives_ignore_system() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('f'));
        focus_checkbox_list(&mut session);
        // The system row is the second checkbox row; it starts ticked
        // (system entries shown), so `Space` un-ticks it and applying
        // turns on `ignore_system`.
        press(&mut session, KeyCode::Char('j'));
        assert_eq!(selected_row(&session), 1);
        press(&mut session, KeyCode::Char(' '));
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        let filter = session.ui.name_filter.as_ref().unwrap();
        assert!(filter.def.ignore_system);
    }

    #[test]
    fn filter_panel_opens_on_a_text_session_with_the_chunk_rows() {
        // `f` opens the panel on a text tab too.
        assert_eq!(
            lookup(KeyScope::TextNormal, key(KeyCode::Char('f'))),
            Some(Cmd::OpenFilterPanel)
        );
        let mut session = text_session_with_every_chunk();
        press(&mut session, KeyCode::Char('2'));
        let model_rows = session.text().unwrap().merged_rows.len();

        assert_eq!(
            press(&mut session, KeyCode::Char('f')),
            Some(SessionAction::None)
        );
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            panic!("expected FilterPanel mode");
        };
        // The draft mirrors the session's chunk mask and starts out on the
        // checkbox list: the text variant has no pattern section.
        assert_eq!(draft.chunks, ChunkStatus::ALL - ChunkStatus::EQUAL);
        assert_eq!(draft.focus, FilterFocus::Checks);
        assert!(draft.pattern.is_empty());

        // `Tab` keeps the only section focused, `j` wraps over the four
        // chunk rows.
        press(&mut session, KeyCode::Tab);
        assert_eq!(selected_row(&session), 0);
        press(&mut session, KeyCode::Char('j'));
        assert_eq!(selected_row(&session), 1);
        press(&mut session, KeyCode::Char('j'));
        press(&mut session, KeyCode::Char('j'));
        press(&mut session, KeyCode::Char('j'));
        assert_eq!(selected_row(&session), 0);

        // `Space` toggles the "identical lines" row, `Enter` applies.
        press(&mut session, KeyCode::Char(' '));
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
        assert_eq!(session.text().unwrap().show_chunks, ChunkStatus::ALL);
        // Applying stays display-only: the model keeps every row.
        assert_eq!(session.text().unwrap().merged_rows.len(), model_rows);
    }

    /// The selected checkbox row of the open filter panel draft.
    fn selected_row(session: &SessionView) -> usize {
        let SessionMode::FilterPanel { draft } = &session.ui.mode else {
            panic!("expected FilterPanel mode");
        };
        draft.selected
    }

    #[test]
    fn settings_modal_opens_and_closes() {
        let mut session = dir_session();
        assert_eq!(
            press(&mut session, KeyCode::Char(',')),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Settings);
        // `j` belongs to the `Select` child; the handler does not claim it.
        assert_eq!(press(&mut session, KeyCode::Char('j')), None);
        assert_eq!(
            press(&mut session, KeyCode::Esc),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn info_modal_opens_and_closes_on_both_session_types() {
        for mut session in [dir_session(), text_session()] {
            assert_eq!(
                press(&mut session, KeyCode::Char('I')),
                Some(SessionAction::None)
            );
            assert_eq!(session.ui.mode, SessionMode::Info);
            // Unbound keys are ignored; the modal's layer swallows them.
            assert_eq!(press(&mut session, KeyCode::Char('j')), None);
            assert_eq!(
                press(&mut session, KeyCode::Enter),
                Some(SessionAction::None)
            );
            assert_eq!(session.ui.mode, SessionMode::Normal);

            // The modal re-opens and `Esc` closes it as well.
            assert_eq!(
                press(&mut session, KeyCode::Char('I')),
                Some(SessionAction::None)
            );
            assert_eq!(session.ui.mode, SessionMode::Info);
            assert_eq!(
                press(&mut session, KeyCode::Esc),
                Some(SessionAction::None)
            );
            assert_eq!(session.ui.mode, SessionMode::Normal);
        }
    }

    #[test]
    fn report_modal_generates_on_enter_with_a_destination() {
        let mut session = dir_session();
        assert_eq!(
            press(&mut session, KeyCode::Char('R')),
            Some(SessionAction::None)
        );
        // Focus starts on the format list, where `Enter` is owned by the
        // `Select` child.
        assert_eq!(press(&mut session, KeyCode::Enter), None);
        // `Tab` moves to the destination field; typing edits the path.
        press(&mut session, KeyCode::Tab);
        for c in "out.csv".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        // `Enter` from the path field dispatches the generation.
        match press(&mut session, KeyCode::Enter) {
            Some(SessionAction::GenerateReport {
                format,
                config,
                destination,
            }) => {
                assert_eq!(format, cocomo_lib::report::ReportFormat::Text);
                assert!(config.0.include_different);
                assert!(!config.0.include_same);
                assert_eq!(destination, PathBuf::from("out.csv"));
            }
            other => panic!("expected GenerateReport, got {other:?}"),
        }
    }

    #[test]
    fn report_modal_requires_a_destination() {
        let mut session = dir_session();
        press(&mut session, KeyCode::Char('R'));
        press(&mut session, KeyCode::Tab);
        // An empty destination keeps the modal open with a message.
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        let SessionMode::Report { draft } = &session.ui.mode else {
            panic!("modal must stay open without a destination");
        };
        assert!(draft.error.is_some());
    }

    #[test]
    fn patch_modal_opens_on_p_in_a_text_session() {
        let mut session = text_session();
        assert_eq!(
            press(&mut session, KeyCode::Char('p')),
            Some(SessionAction::None)
        );
        assert!(matches!(session.ui.mode, SessionMode::ExportPatch { .. }));
        // `Esc` closes the modal without exporting.
        assert_eq!(
            press(&mut session, KeyCode::Esc),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn patch_modal_exports_on_enter_with_a_destination() {
        let mut session = text_session();
        press(&mut session, KeyCode::Char('p'));
        for c in "out.patch".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        match press(&mut session, KeyCode::Enter) {
            Some(SessionAction::ExportPatch { destination }) => {
                assert_eq!(destination, PathBuf::from("out.patch"));
            }
            other => panic!("expected ExportPatch, got {other:?}"),
        }
    }

    #[test]
    fn patch_modal_requires_a_destination() {
        let mut session = text_session();
        press(&mut session, KeyCode::Char('p'));
        // An empty destination keeps the modal open with a message.
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        let SessionMode::ExportPatch { draft } = &session.ui.mode else {
            panic!("modal must stay open without a destination");
        };
        assert!(draft.error.is_some());
        // Typing clears the validation message again.
        press(&mut session, KeyCode::Char('a'));
        let SessionMode::ExportPatch { draft } = &session.ui.mode else {
            unreachable!()
        };
        assert!(draft.error.is_none());
        assert_eq!(draft.destination, "a");
    }

    #[test]
    fn apply_patch_modal_opens_on_capital_p_in_a_text_session() {
        let mut session = text_session();
        assert_eq!(
            press(&mut session, KeyCode::Char('P')),
            Some(SessionAction::None)
        );
        let SessionMode::ApplyPatch { draft } = &session.ui.mode else {
            panic!("capital P must open the apply-patch modal");
        };
        // The draft starts on the left side with the path input focused.
        assert_eq!(draft.side, TextSide::Left);
        assert!(draft.focus_path);
        // `Esc` closes the modal without dispatching anything.
        assert_eq!(
            press(&mut session, KeyCode::Esc),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
    }

    #[test]
    fn apply_patch_modal_tab_cycles_focus_and_arrows_flip_side() {
        let mut session = text_session();
        press(&mut session, KeyCode::Char('P'));
        // `Tab` moves the focus from the path input to the side selector.
        assert_eq!(
            press(&mut session, KeyCode::Tab),
            Some(SessionAction::None)
        );
        let SessionMode::ApplyPatch { draft } = &session.ui.mode else {
            unreachable!()
        };
        assert!(!draft.focus_path);
        // With the selector focused, `Down` flips the target side, and a
        // typed character does not leak into the path buffer.
        press(&mut session, KeyCode::Down);
        let SessionMode::ApplyPatch { draft, .. } = &session.ui.mode else {
            unreachable!()
        };
        assert_eq!(draft.side, TextSide::Right);
        press(&mut session, KeyCode::Char('x'));
        let SessionMode::ApplyPatch { draft, .. } = &session.ui.mode else {
            unreachable!()
        };
        assert_eq!(draft.side, TextSide::Right);
        assert!(draft.patch_path.is_empty());
        // A second `Tab` focuses the path input again, where text edits
        // land instead.
        press(&mut session, KeyCode::Tab);
        press(&mut session, KeyCode::Char('a'));
        let SessionMode::ApplyPatch { draft, .. } = &session.ui.mode else {
            unreachable!()
        };
        assert_eq!(draft.patch_path, "a");
    }

    #[test]
    fn apply_patch_modal_applies_on_enter_with_a_path() {
        let mut session = text_session();
        press(&mut session, KeyCode::Char('P'));
        for c in "fix.patch".chars() {
            press(&mut session, KeyCode::Char(c));
        }
        // The default draft targets the left side.
        match press(&mut session, KeyCode::Enter) {
            Some(SessionAction::ApplyPatch { side, patch_path }) => {
                assert_eq!(side, TextSide::Left);
                assert_eq!(patch_path, PathBuf::from("fix.patch"));
            }
            other => panic!("expected ApplyPatch, got {other:?}"),
        }
        // The modal stays open until the controller closes it on
        // success, like the export-patch modal.
        assert!(matches!(session.ui.mode, SessionMode::ApplyPatch { .. }));
    }

    #[test]
    fn apply_patch_modal_requires_a_path() {
        let mut session = text_session();
        press(&mut session, KeyCode::Char('P'));
        // An empty path keeps the modal open with a message.
        assert_eq!(
            press(&mut session, KeyCode::Enter),
            Some(SessionAction::None)
        );
        let SessionMode::ApplyPatch { draft } = &session.ui.mode else {
            panic!("modal must stay open without a path");
        };
        assert!(draft.error.is_some());
        // Typing clears the validation message again.
        press(&mut session, KeyCode::Char('a'));
        let SessionMode::ApplyPatch { draft } = &session.ui.mode else {
            unreachable!()
        };
        assert!(draft.error.is_none());
        assert_eq!(draft.patch_path, "a");
    }

    #[test]
    fn x_is_bound_to_swap_sides_in_both_session_scopes() {
        for scope in [KeyScope::DirNormal, KeyScope::TextNormal] {
            assert_eq!(
                lookup(scope, key(KeyCode::Char('X'))),
                Some(Cmd::SwapSides),
                "the {scope:?} scope must bind X to Swap sides"
            );
        }
    }

    #[test]
    fn workspace_keys_are_bound_globally_only() {
        // `W` saves and `Ctrl+R` restores, in the shell only: session
        // scopes keep their lowercase `w` and `r` keys untouched.
        assert_eq!(
            lookup(KeyScope::Global, key(KeyCode::Char('W'))),
            Some(Cmd::SaveWorkspace)
        );
        assert_eq!(
            lookup(KeyScope::Global, KeyEvent::new(KeyCode::Char('r'), CTRL)),
            Some(Cmd::RestoreWorkspace)
        );
        for scope in [KeyScope::DirNormal, KeyScope::TextNormal] {
            assert_eq!(lookup(scope, key(KeyCode::Char('W'))), None);
            assert_eq!(
                lookup(scope, KeyEvent::new(KeyCode::Char('r'), CTRL)),
                None,
                "the {scope:?} scope must keep Ctrl+R free for the shell"
            );
        }
    }

    #[test]
    fn r_is_bound_to_reload_in_both_session_scopes() {
        for scope in [KeyScope::DirNormal, KeyScope::TextNormal] {
            assert_eq!(
                lookup(scope, key(KeyCode::Char('r'))),
                Some(Cmd::Reload),
                "the {scope:?} scope must bind r to Reload"
            );
        }
    }

    #[test]
    fn swap_sides_mirrors_a_dir_session_and_is_involutive() {
        let mut session = dir_session_with_sides();
        // Stage a sync plan; it refers to the old orientation and must go.
        session.dir_mut().unwrap().pending_sync = Some(SyncResult::default());
        // So must a finished content scan: its matched paths refer to
        // the old orientation (issue #97, phase 4). The set covers all
        // three rows so the swap's row bookkeeping is untouched.
        session.dir_mut().unwrap().set_content_matches(Some(
            ["left-only.txt", "right-only.txt", "both.txt"]
                .into_iter()
                .map(String::from)
                .collect(),
        ));
        session.ui.table_state.select(Some(1));
        assert_eq!(
            press(&mut session, KeyCode::Char('X')),
            Some(SessionAction::None)
        );
        assert_eq!(session.core.left.path(), PathBuf::from("/right"));
        assert_eq!(session.core.right.path(), PathBuf::from("/left"));
        assert_eq!(session.core.name, "right vs left");
        let dir = session.dir().unwrap();
        assert!(dir.pending_sync.is_none());
        assert!(dir.content_matches.is_none());
        // Every entry's status and side metadata are mirrored; the row
        // order is untouched.
        let rows = session.visible_rows();
        let mirrored = [
            ("left-only.txt", DirEntryStatus::RightOrphan, (false, true)),
            ("right-only.txt", DirEntryStatus::LeftOrphan, (true, false)),
            ("both.txt", DirEntryStatus::RightNewer, (true, true)),
        ];
        for (row, (name, status, sides)) in rows.iter().zip(mirrored) {
            assert_eq!(row.entry.name, name);
            assert_eq!(row.entry.status, status);
            // The metadata followed the entry onto the side it now
            // belongs to: an orphan holds only that side.
            assert_eq!(
                (row.entry.left.is_some(), row.entry.right.is_some()),
                sides,
                "side metadata of {} were not mirrored",
                row.entry.name
            );
        }
        // The cursor followed the selected entry by path.
        assert_eq!(session.ui.table_state.selected(), Some(1));
        // Swapping twice restores the original orientation exactly.
        press(&mut session, KeyCode::Char('X'));
        assert_eq!(session.core.left.path(), PathBuf::from("/left"));
        assert_eq!(session.core.name, "left vs right");
        let statuses: Vec<_> = session
            .visible_rows()
            .iter()
            .map(|row| row.entry.status)
            .collect();
        assert_eq!(
            statuses,
            [
                DirEntryStatus::LeftOrphan,
                DirEntryStatus::RightOrphan,
                DirEntryStatus::LeftNewer,
            ]
        );
    }

    #[test]
    fn swap_sides_mirrors_a_text_session_and_is_involutive() {
        let mut session = text_session();
        session.ui.table_state.select(Some(2));
        assert_eq!(
            press(&mut session, KeyCode::Char('X')),
            Some(SessionAction::None)
        );
        assert_eq!(session.core.left.path(), PathBuf::from("/right"));
        let text = session.text().unwrap();
        assert_eq!(text.source.left, "a\nb\nC\nd\ne\nf\nG\nh\ni\nj\n");
        assert_eq!(text.source.right, "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n");
        // The mirrored diff aligns the same rows; the changed rows keep
        // their positions with their cells exchanged.
        let rows = &text.merged_rows;
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[2].left.as_ref().unwrap().content, "C");
        assert_eq!(rows[2].right.as_ref().unwrap().content, "c");
        assert!(rows[2].status.is_difference());
        assert_eq!(session.ui.table_state.selected(), Some(2));
        // Swapping twice restores the original diff exactly.
        press(&mut session, KeyCode::Char('X'));
        let rows = &session.text().unwrap().merged_rows;
        assert_eq!(rows[2].left.as_ref().unwrap().content, "c");
        assert_eq!(rows[2].right.as_ref().unwrap().content, "C");
    }

    #[test]
    fn swap_sides_is_a_noop_while_the_comparison_is_loading() {
        let local = LocalEndpoints::new();
        // A session without a loaded comparison must not swap: the
        // in-flight result would arrive built for the old orientation.
        let mut session = SessionView::new_dir_compare(
            local.endpoint(PathBuf::from("/left")),
            local.endpoint(PathBuf::from("/right")),
            false,
        );
        assert_eq!(
            press(&mut session, KeyCode::Char('X')),
            Some(SessionAction::None)
        );
        assert_eq!(session.core.left.path(), PathBuf::from("/left"));
        assert_eq!(session.core.name, "left vs right");
    }

    #[test]
    fn swap_sides_menu_command_swaps_the_session() {
        // The menu bar path shares the keyboard dispatch, so the item
        // must swap exactly like the `X` binding.
        let mut session = dir_session_with_sides();
        assert_eq!(
            run_menu_command(&mut session, Cmd::SwapSides),
            SessionAction::None
        );
        assert_eq!(session.core.left.path(), PathBuf::from("/right"));
    }

    #[test]
    fn content_key_stages_an_edit_and_y_executes_it() {
        let mut session = text_session();
        // Row 2 carries `c` on the left and `C` on the right.
        session.set_cursor(Some(2));
        // `c` copies the right side's line onto the left: the command
        // stages the rewrite and opens the confirmation modal instead of
        // acting directly.
        assert_eq!(
            press(&mut session, KeyCode::Char('c')),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::TextConfirm);
        {
            let text = session.text().unwrap();
            let edit = text.pending_text_op.as_ref().expect("staged edit");
            assert_eq!(edit.line_count, 1);
            assert_eq!(
                edit.left.as_deref(),
                Some("a\nb\nC\nd\ne\nf\ng\nh\ni\nj\n")
            );
            assert_eq!(edit.right, None);
            // The command's side becomes the highlighted content side.
            assert_eq!(text.content_side, TextSide::Right);
        }
        // `y` closes the modal and hands the staged edit to the
        // controller.
        assert_eq!(
            press(&mut session, KeyCode::Char('y')),
            Some(SessionAction::ExecuteTextOp)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
        // The edit stays staged for the write-back task to pick up.
        assert!(session.text().unwrap().pending_text_op.is_some());
    }

    #[test]
    fn content_confirm_can_be_rejected_and_empty_selections_are_no_ops() {
        let mut session = text_session();
        // No row selected: the content key stages nothing and opens no
        // modal.
        assert_eq!(
            press(&mut session, KeyCode::Char('d')),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
        assert!(session.text().unwrap().pending_text_op.is_none());

        session.set_cursor(Some(2));
        assert_eq!(
            press(&mut session, KeyCode::Char('v')),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::TextConfirm);
        // `n` discards the staged edit and returns to normal input.
        assert_eq!(
            press(&mut session, KeyCode::Char('n')),
            Some(SessionAction::None)
        );
        assert_eq!(session.ui.mode, SessionMode::Normal);
        assert!(session.text().unwrap().pending_text_op.is_none());
    }

    #[test]
    fn swap_sides_drops_a_staged_content_edit() {
        let mut session = text_session();
        session.set_cursor(Some(2));
        press(&mut session, KeyCode::Char('c'));
        assert_eq!(session.ui.mode, SessionMode::TextConfirm);
        // The staged edit refers to the old orientation; a swap (here
        // through the menu path, which works behind the modal) must drop
        // it.
        run_menu_command(&mut session, Cmd::SwapSides);
        assert!(session.text().unwrap().pending_text_op.is_none());
    }
}
