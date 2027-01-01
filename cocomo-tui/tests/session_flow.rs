// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! State-machine integration tests.
//!
//! These drive the public surface of the `cocomo_tui` library the way the
//! controller does — key events in, [`SessionAction`]s and state transitions
//! out — without a terminal or the async runtime. They only use the pure
//! modules (`state` and `keys`); the async `cocomo-lib` calls are exercised
//! by their own tests in `cocomo-lib`.

use std::sync::Arc;

use cocomo_lib::{
    CopyOptions, DirComparison, DirEntry, DirEntryStatus, EntryInfo, Grammar,
    LocalEndpoints, SyncOperation, SyncResult, TextCompareSettings,
    compare_texts, filter::FileTypeFilter, session::SessionConfig,
};
use cocomo_tui::{
    keys::{Cmd, KeyScope, handle_session_key, lookup, run_menu_command},
    menu::{MENUS, MenuEntry, MenuView},
    session_store,
    state::{
        AppState, FilterDef, NewSessionDraft, NewSessionFocus, SessionAction,
        SessionMode, SessionView, TextRules, TextSource,
    },
};
use ratatui_kit::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn press(session: &mut SessionView, code: KeyCode) -> Option<SessionAction> {
    handle_session_key(session, key(code))
}

/// Dir session with one directory and one left-only file entry.
///
/// Entry `path`s are relative to the comparison root, exactly as the scanner
/// produces them, so opening an entry must join them onto the endpoint path.
fn dir_session() -> SessionView {
    let local = LocalEndpoints::new();
    let mut session = SessionView::new_dir_compare(
        local.endpoint("/base/left"),
        local.endpoint("/base/right"),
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
                name: "file.txt".into(),
                status: DirEntryStatus::LeftOrphan,
                left: Some(EntryInfo {
                    name: "file.txt".into(),
                    path: "file.txt".into(),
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
    session
}

/// Dir session whose `sub` directory carries nested children, mirroring
/// what a full-depth scan materializes in `sub_entries`.
fn tree_session() -> SessionView {
    let local = LocalEndpoints::new();
    let mut session = SessionView::new_dir_compare(
        local.endpoint("/base/left"),
        local.endpoint("/base/right"),
        false,
    );
    let file = |name: &str, path: &str| DirEntry {
        name: name.into(),
        status: DirEntryStatus::LeftOrphan,
        left: Some(EntryInfo {
            name: name.into(),
            path: path.into(),
            is_dir: false,
            ..Default::default()
        }),
        right: None,
        center: None,
        sub_entries: None,
        name_conflict: false,
    };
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
                sub_entries: Some(Arc::new(DirComparison {
                    entries: vec![
                        file("a.txt", "sub/a.txt"),
                        file("b.txt", "sub/b.txt"),
                    ],
                    ..Default::default()
                })),
                name_conflict: false,
            },
            file("top.txt", "top.txt"),
        ],
        ..Default::default()
    }));
    session
}

/// Text session with a one-line diff, for the text-scope keybindings.
fn text_session() -> SessionView {
    let local = LocalEndpoints::new();
    let left = "a\nb\nc\n";
    let right = "a\nB\nc\n";
    let diff = compare_texts(left, right, &TextCompareSettings::new());
    SessionView::new_text_compare(
        local.endpoint("/base/left"),
        local.endpoint("/base/right"),
        diff,
        Grammar::plain_text(),
        TextSource {
            left: left.to_string(),
            right: right.to_string(),
            rules: TextRules::default(),
        },
    )
}

#[test]
fn enter_on_directory_entry_requests_open_dir() {
    let mut session = dir_session();
    let left = session.core.left.with_path("/base/left/sub");
    let right = session.core.right.with_path("/base/right/sub");
    session.ui.table_state.select(Some(0));
    assert_eq!(
        press(&mut session, KeyCode::Enter),
        Some(SessionAction::OpenDir { left, right })
    );
}

#[test]
fn enter_on_file_entry_requests_open_file() {
    let mut session = dir_session();
    let left = session.core.left.with_path("/base/left/file.txt");
    // The entry is absent on the right; the handler falls back to the
    // joined right path.
    let right = session.core.right.with_path("/base/right/file.txt");
    session.ui.table_state.select(Some(1));
    assert_eq!(
        press(&mut session, KeyCode::Enter),
        Some(SessionAction::OpenFile { left, right })
    );
}

#[test]
fn sync_menu_commands_plan_and_sync_key_replans() {
    let mut session = dir_session();
    // The Sync menu commands plan their concrete operation and record it
    // on the session.
    assert_eq!(
        run_menu_command(&mut session, Cmd::SyncBoth),
        SessionAction::PlanSync {
            operation: SyncOperation::UpdateBoth
        }
    );
    assert_eq!(
        session.dir().unwrap().sync_operation,
        SyncOperation::UpdateBoth
    );

    // `S` is the repeat entry point: it re-plans with the recorded
    // operation.
    assert_eq!(
        press(&mut session, KeyCode::Char('S')),
        Some(SessionAction::PlanSync {
            operation: SyncOperation::UpdateBoth
        })
    );
}

#[test]
fn copy_toggle_menu_commands_leave_the_session_untouched() {
    // The copy and follow-links toggles are app-level menu commands the
    // controller executes itself (they flip the persisted global
    // default), so the session-level dispatch must be a no-op that
    // touches no session state.
    let mut session = dir_session();
    for cmd in [
        Cmd::ToggleCopyPreserveLinks,
        Cmd::ToggleCopyPreserveMode,
        Cmd::ToggleCopyPreserveTimestamps,
        Cmd::ToggleFollowLinks,
    ] {
        assert_eq!(run_menu_command(&mut session, cmd), SessionAction::None);
    }
    let dir = session.dir().unwrap();
    assert_eq!(dir.copy_preserve_links, None);
    assert_eq!(dir.copy_preserve_mode, None);
    assert_eq!(dir.copy_preserve_timestamps, None);
    assert_eq!(dir.follow_links, None);
}

#[test]
fn dir_copy_overrides_resolve_against_global_defaults() {
    let global = CopyOptions {
        preserve_links: true,
        preserve_mode: false,
        preserve_timestamps: true,
        ..CopyOptions::default()
    };
    let mut session = dir_session();
    // Without overrides the session follows the global defaults exactly.
    assert_eq!(
        session.dir().unwrap().resolved_copy_options(&global),
        global
    );

    // An explicit override wins over its global counterpart; unset
    // settings keep inheriting.
    {
        let dir = session.dir_mut().unwrap();
        dir.copy_preserve_mode = Some(true);
        dir.copy_preserve_timestamps = Some(false);
    }
    let resolved = session.dir().unwrap().resolved_copy_options(&global);
    assert!(resolved.preserve_links);
    assert!(resolved.preserve_mode);
    assert!(!resolved.preserve_timestamps);
}

#[test]
fn dir_follow_links_override_resolves_against_global_default() {
    let mut session = dir_session();
    // Without an override the session follows the global default.
    assert!(!session.dir().unwrap().resolved_follow_links(false));
    assert!(session.dir().unwrap().resolved_follow_links(true));

    // An explicit override wins over the global default.
    session.dir_mut().unwrap().follow_links = Some(true);
    assert!(session.dir().unwrap().resolved_follow_links(false));
    session.dir_mut().unwrap().follow_links = Some(false);
    assert!(!session.dir().unwrap().resolved_follow_links(true));
}

#[test]
fn session_keys_report_their_controller_actions() {
    let mut session = dir_session();
    let op = session.dir().unwrap().sync_operation;
    assert_eq!(
        press(&mut session, KeyCode::Char('S')),
        Some(SessionAction::PlanSync { operation: op })
    );
    assert_eq!(
        press(&mut session, KeyCode::Char('r')),
        Some(SessionAction::Reload)
    );
    assert_eq!(
        press(&mut session, KeyCode::Backspace),
        Some(SessionAction::GoUp)
    );
}

#[test]
fn the_t_key_requests_a_snapshot_capture() {
    assert_eq!(
        lookup(KeyScope::DirNormal, key(KeyCode::Char('t'))),
        Some(Cmd::CaptureSnapshot),
    );
    let mut session = dir_session();
    assert_eq!(
        press(&mut session, KeyCode::Char('t')),
        Some(SessionAction::CaptureSnapshot),
    );
    // The command is scoped to the directory view: the text view keeps
    // `t` free.
    assert_eq!(lookup(KeyScope::TextNormal, key(KeyCode::Char('t'))), None);
    let mut text = text_session();
    assert_eq!(press(&mut text, KeyCode::Char('t')), None);
}

#[test]
fn capture_snapshot_menu_item_shows_only_in_the_dir_view() {
    let item = MENUS
        .iter()
        .flat_map(|menu| menu.entries.iter())
        .find_map(|entry| match entry {
            MenuEntry::Item(item) if item.cmd == Cmd::CaptureSnapshot => {
                Some(*item)
            }
            _ => None,
        })
        .expect("a menu carries the capture-snapshot item");
    assert_eq!(item.label, "Capture snapshot\u{2026}");
    assert!(item.views.contains(MenuView::Dir));
    assert!(!item.views.contains(MenuView::Text));
    assert!(!item.views.contains(MenuView::Welcome));
}

#[test]
fn the_b_key_opens_the_snapshot_browser() {
    assert_eq!(
        lookup(KeyScope::DirNormal, key(KeyCode::Char('b'))),
        Some(Cmd::OpenSnapshotBrowser),
    );
    let mut session = dir_session();
    assert_eq!(
        press(&mut session, KeyCode::Char('b')),
        Some(SessionAction::OpenSnapshotBrowser),
    );
    // The command is scoped to the directory view: the text view keeps
    // `b` free.
    assert_eq!(lookup(KeyScope::TextNormal, key(KeyCode::Char('b'))), None);
    let mut text = text_session();
    assert_eq!(press(&mut text, KeyCode::Char('b')), None);
}

#[test]
fn the_snapshot_browser_scope_owns_only_esc() {
    // `Esc` closes the browser; the `OptionList` child owns `j`/`k`/
    // `Enter`, so the scope must not claim them.
    assert_eq!(
        lookup(KeyScope::SnapshotBrowser, key(KeyCode::Esc)),
        Some(Cmd::PanelClose),
    );
    for code in [KeyCode::Char('j'), KeyCode::Char('k'), KeyCode::Enter] {
        assert_eq!(lookup(KeyScope::SnapshotBrowser, key(code)), None);
    }
}

#[test]
fn snapshots_menu_item_shows_only_in_the_dir_view() {
    let item = MENUS
        .iter()
        .flat_map(|menu| menu.entries.iter())
        .find_map(|entry| match entry {
            MenuEntry::Item(item) if item.cmd == Cmd::OpenSnapshotBrowser => {
                Some(*item)
            }
            _ => None,
        })
        .expect("a menu carries the snapshots item");
    assert_eq!(item.label, "Snapshots\u{2026}");
    assert!(item.views.contains(MenuView::Dir));
    assert!(!item.views.contains(MenuView::Text));
    assert!(!item.views.contains(MenuView::Welcome));
}

#[test]
fn the_snapshot_diff_scope_owns_its_navigation_keys() {
    // The read-only diff modal (issue #171) owns its navigation through
    // the keymap: close, row moves, jumps, and page moves.
    for code in [KeyCode::Esc, KeyCode::Char('q')] {
        assert_eq!(
            lookup(KeyScope::SnapshotDiff, key(code)),
            Some(Cmd::PanelClose),
        );
    }
    for (code, cmd) in [
        (KeyCode::Char('j'), Cmd::NextRow),
        (KeyCode::Down, Cmd::NextRow),
        (KeyCode::Char('k'), Cmd::PrevRow),
        (KeyCode::Up, Cmd::PrevRow),
        (KeyCode::Home, Cmd::FirstRow),
        (KeyCode::End, Cmd::LastRow),
        (KeyCode::PageDown, Cmd::NextPage),
        (KeyCode::PageUp, Cmd::PrevPage),
    ] {
        assert_eq!(lookup(KeyScope::SnapshotDiff, key(code)), Some(cmd),);
    }
    // Unclaimed keys fall through (the layer swallows them).
    assert_eq!(
        lookup(KeyScope::SnapshotDiff, key(KeyCode::Char('x'))),
        None
    );
}

#[test]
fn save_key_presets_the_tab_title_as_session_name() {
    // Regression for issue #2 (defect 2): pressing `s` on a session entered
    // the save-name prompt with an empty buffer in both the dir and the
    // text normal scope, instead of proposing the tab title as the preset
    // name.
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
fn sync_confirm_scope_leaves_navigation_to_the_modal() {
    let mut session = dir_session();
    // The controller records the plan and enters the confirm mode once
    // the dry-run arrives. The approval modal owns its decision keys (`y`
    // executes, `n`/`Esc` reject) but leaves navigation to the `OptionList`
    // child it renders, which consumes it in the modal's exclusive input
    // layer, so the table behind the modal cannot move.
    session.dir_mut().unwrap().pending_sync = Some(SyncResult::default());
    session.ui.mode = SessionMode::SyncConfirm;
    assert_eq!(press(&mut session, KeyCode::Char('j')), None);
    assert_eq!(
        press(&mut session, KeyCode::Char('y')),
        Some(SessionAction::ExecuteSync)
    );
    assert_eq!(session.ui.mode, SessionMode::Normal);
    // Rejecting closes the modal and discards the plan; the next sync
    // command plans afresh from the filesystem state.
    session.ui.mode = SessionMode::SyncConfirm;
    assert_eq!(press(&mut session, KeyCode::Esc), Some(SessionAction::None));
    assert_eq!(session.ui.mode, SessionMode::Normal);
    assert!(session.dir().unwrap().pending_sync.is_none());
}

#[test]
fn cancel_clears_the_name_filter() {
    let mut session = dir_session();
    session.ui.name_filter = Some(
        FilterDef {
            pattern: "*.txt".into(),
            ..Default::default()
        }
        .compile()
        .expect("glob compiles"),
    );

    assert_eq!(press(&mut session, KeyCode::Esc), Some(SessionAction::None));
    assert_eq!(session.ui.name_filter, None);
}

#[test]
fn editing_scope_preempts_session_commands() {
    let mut session = dir_session();

    // `j` navigates in the normal scope...
    assert_eq!(
        lookup(KeyScope::DirNormal, key(KeyCode::Char('j'))),
        Some(Cmd::NextRow)
    );
    assert_eq!(session.ui.table_state.selected(), Some(0));
    assert_eq!(
        press(&mut session, KeyCode::Char('j')),
        Some(SessionAction::None)
    );
    assert_eq!(session.ui.table_state.selected(), Some(1));

    // ...but while a text-entry mode is active it belongs to the input
    // component, so the session handler must not claim it.
    session.ui.mode = SessionMode::Search {
        query: String::new(),
    };
    assert_eq!(press(&mut session, KeyCode::Char('j')), None);
    // Esc (Editing scope) cancels the mode.
    assert_eq!(press(&mut session, KeyCode::Esc), Some(SessionAction::None));
    assert_eq!(session.ui.mode, SessionMode::Normal);
}

#[test]
fn welcome_and_prompt_keys_report_their_commands() {
    // The welcome screen's `n` opens the new-comparison prompt...
    assert_eq!(
        lookup(KeyScope::Welcome, key(KeyCode::Char('n'))),
        Some(Cmd::StartNewSession)
    );
    // ...and the prompt's own scope owns submit, focus, and cancel, so
    // the controller can route the prompt's exclusive layer through the
    // same keymap as every other panel.
    assert_eq!(
        lookup(KeyScope::NewSession, key(KeyCode::Enter)),
        Some(Cmd::PanelApply)
    );
    assert_eq!(
        lookup(KeyScope::NewSession, key(KeyCode::Tab)),
        Some(Cmd::PanelFocusNext)
    );
    assert_eq!(
        lookup(KeyScope::NewSession, key(KeyCode::Esc)),
        Some(Cmd::PanelClose)
    );
}

#[test]
fn the_new_session_prompt_state_flows_through_app_state() {
    // The prompt lives at app level (the welcome screen has no session),
    // starts closed, and opens with empty buffers focused on the left.
    let mut app = AppState::new();
    assert!(app.new_session.is_none());
    app.new_session = Some(NewSessionDraft::default());
    let draft = app.new_session.as_mut().unwrap();
    assert!(draft.left.is_empty());
    assert!(draft.right.is_empty());
    assert_eq!(draft.focus, NewSessionFocus::Left);
    assert!(!draft.resolving);
    // Tab cycles through the four rows: buffer, picker, buffer, picker.
    draft.focus = draft.focus.next();
    assert_eq!(draft.focus, NewSessionFocus::LeftProfile);
    draft.focus = draft.focus.next();
    assert_eq!(draft.focus, NewSessionFocus::Right);
    draft.focus = draft.focus.next();
    assert_eq!(draft.focus, NewSessionFocus::RightProfile);
    draft.focus = draft.focus.next();
    assert_eq!(draft.focus, NewSessionFocus::Left);
}

#[test]
fn tree_expands_navigates_and_collapses_in_place() {
    let mut session = tree_session();
    let left = session.core.left.with_path("/base/left/sub/a.txt");
    let right = session.core.right.with_path("/base/right/sub/a.txt");
    // Collapsed by default: only the top-level rows are visible.
    assert_eq!(session.visible_rows().len(), 2);

    // The right cursor key expands the directory under the cursor.
    session.ui.table_state.select(Some(0));
    assert_eq!(
        press(&mut session, KeyCode::Right),
        Some(SessionAction::None)
    );
    assert_eq!(session.visible_rows().len(), 4);

    // Enter on a nested child joins its root-relative path onto the
    // endpoints, exactly like a top-level entry.
    press(&mut session, KeyCode::Char('j'));
    assert_eq!(
        press(&mut session, KeyCode::Enter),
        Some(SessionAction::OpenFile { left, right })
    );

    // Backspace collapses the containing directory and selects its row
    // instead of stepping out to the parent session.
    assert_eq!(
        press(&mut session, KeyCode::Backspace),
        Some(SessionAction::None)
    );
    assert_eq!(session.visible_rows().len(), 2);
    assert_eq!(session.ui.table_state.selected(), Some(0));
}

#[test]
fn tab_lifecycle_through_app_state() {
    let mut app = AppState::new();
    for _ in 0..3 {
        app.add_session(dir_session());
    }
    assert_eq!(app.active_index(), 2);
    assert!(app.active().is_some_and(|s| s.content.is_dir()));

    app.switch_tab(1);
    assert_eq!(app.active_index(), 0); // wraps forward
    app.switch_tab(-1);
    assert_eq!(app.active_index(), 2); // wraps backward

    app.close_active();
    app.close_active();
    app.close_active();
    assert!(app.sessions.is_empty());
    assert!(app.active().is_none());
}

#[test]
fn filter_panel_flow_from_open_to_applied_filter() {
    let mut session = dir_session();

    // `f` opens the panel seeded from the session's current filters.
    assert_eq!(
        press(&mut session, KeyCode::Char('f')),
        Some(SessionAction::None)
    );
    assert!(
        matches!(&session.ui.mode, SessionMode::FilterPanel { draft }
            if draft.statuses == DirEntryStatus::all() && draft.show_hidden)
    );

    // Type a token and apply; a bare `file` is a case-sensitive glob
    // that would match no entry, so the substring match needs `re:`.
    for c in "re:file".chars() {
        press(&mut session, KeyCode::Char(c));
    }
    assert_eq!(
        press(&mut session, KeyCode::Enter),
        Some(SessionAction::None)
    );
    assert_eq!(session.ui.mode, SessionMode::Normal);
    assert_eq!(
        session.ui.name_filter.as_ref().unwrap().def.pattern,
        "re:file"
    );

    // The filter is effective: only `file.txt` remains visible.
    let names: Vec<&str> = session
        .visible_rows()
        .iter()
        .map(|r| r.entry.name.as_str())
        .collect();
    assert_eq!(names, ["file.txt"]);
}

#[test]
fn report_flow_from_open_to_generate_action() {
    let mut session = dir_session();

    // `R` opens the modal; `Tab` reaches the destination field, where a
    // path can be typed; `Enter` dispatches the generation.
    assert_eq!(
        press(&mut session, KeyCode::Char('R')),
        Some(SessionAction::None)
    );
    press(&mut session, KeyCode::Tab);
    for c in "report.json".chars() {
        press(&mut session, KeyCode::Char(c));
    }
    let action = press(&mut session, KeyCode::Enter);
    let Some(SessionAction::GenerateReport {
        format: _,
        config,
        destination,
    }) = action
    else {
        panic!("expected GenerateReport, got {action:?}");
    };
    assert!(config.0.include_orphans);
    assert_eq!(destination, std::path::PathBuf::from("report.json"));
}

#[test]
fn export_patch_flow_from_open_to_export_action() {
    let mut session = text_session();

    // `p` opens the modal; typing edits the destination; `Enter`
    // dispatches the export.
    assert_eq!(
        press(&mut session, KeyCode::Char('p')),
        Some(SessionAction::None)
    );
    assert!(matches!(session.ui.mode, SessionMode::ExportPatch { .. }));
    for c in "changes.diff".chars() {
        press(&mut session, KeyCode::Char(c));
    }
    let action = press(&mut session, KeyCode::Enter);
    let Some(SessionAction::ExportPatch { destination }) = action else {
        panic!("expected ExportPatch, got {action:?}");
    };
    assert_eq!(destination, std::path::PathBuf::from("changes.diff"));
}

#[test]
fn apply_patch_flow_from_open_to_apply_action() {
    let mut session = text_session();

    // `P` opens the modal; `Tab` focuses the side selector, `Down` flips
    // it; `Tab` back to the path input; typing edits the path; `Enter`
    // dispatches the apply.
    assert_eq!(
        press(&mut session, KeyCode::Char('P')),
        Some(SessionAction::None)
    );
    assert!(matches!(session.ui.mode, SessionMode::ApplyPatch { .. }));
    press(&mut session, KeyCode::Tab);
    press(&mut session, KeyCode::Down);
    press(&mut session, KeyCode::Tab);
    for c in "fixes/one.patch".chars() {
        press(&mut session, KeyCode::Char(c));
    }
    let action = press(&mut session, KeyCode::Enter);
    let Some(SessionAction::ApplyPatch { side, patch_path }) = action else {
        panic!("expected ApplyPatch, got {action:?}");
    };
    assert_eq!(side, cocomo_lib::TextSide::Right);
    assert_eq!(patch_path, std::path::PathBuf::from("fixes/one.patch"));
    // The modal stays open until the controller closes it on success;
    // the pure key flow only dispatches the action.
    assert!(matches!(session.ui.mode, SessionMode::ApplyPatch { .. }));
}

#[test]
fn swap_sides_mirrors_a_folder_session() {
    let mut session = dir_session();
    session.ui.table_state.select(Some(1));
    // `X` exchanges the sides in place: endpoints, tab title, statuses
    // and side metadata.
    assert_eq!(
        press(&mut session, KeyCode::Char('X')),
        Some(SessionAction::None)
    );
    assert_eq!(
        session.core.left.path(),
        std::path::Path::new("/base/right")
    );
    assert_eq!(
        session.core.right.path(),
        std::path::Path::new("/base/left")
    );
    assert_eq!(session.core.name, "right vs left");
    let rows = session.visible_rows();
    assert_eq!(rows[0].entry.status, DirEntryStatus::RightNewer);
    assert_eq!(rows[1].entry.status, DirEntryStatus::RightOrphan);
    // The orphan moved to the right side, metadata included.
    assert!(rows[1].entry.left.is_none());
    assert_eq!(
        rows[1].entry.right.as_ref().unwrap().name,
        "file.txt".to_string()
    );
    // The cursor followed `file.txt` instead of jumping to the top.
    assert_eq!(session.ui.table_state.selected(), Some(1));
    // Pressing `X` again is an involution.
    press(&mut session, KeyCode::Char('X'));
    assert_eq!(session.core.left.path(), std::path::Path::new("/base/left"));
    assert_eq!(
        session
            .visible_rows()
            .iter()
            .map(|row| row.entry.status)
            .collect::<Vec<_>>(),
        [DirEntryStatus::LeftNewer, DirEntryStatus::LeftOrphan]
    );
}

#[test]
fn swap_sides_menu_command_mirrors_a_text_session() {
    let mut session = text_session();
    // The Sessions menu item dispatches the same command as the key.
    assert_eq!(
        run_menu_command(&mut session, Cmd::SwapSides),
        SessionAction::None
    );
    assert_eq!(
        session.core.left.path(),
        std::path::Path::new("/base/right")
    );
    let text = session.text().unwrap();
    assert_eq!(text.source.left, "a\nB\nc\n");
    assert_eq!(text.source.right, "a\nb\nc\n");
    // The recomputed diff aligns the same rows with the cells exchanged.
    let rows = &text.merged_rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].left.as_ref().unwrap().content, "B");
    assert_eq!(rows[1].right.as_ref().unwrap().content, "b");
    // Swapping back through the keyboard binding restores the diff.
    press(&mut session, KeyCode::Char('X'));
    let rows = &session.text().unwrap().merged_rows;
    assert_eq!(rows[1].left.as_ref().unwrap().content, "b");
    assert_eq!(rows[1].right.as_ref().unwrap().content, "B");
}

#[test]
fn a_rich_filter_round_trips_through_the_session_file() {
    // Issue #97, phase 5: the panel's criteria persist through the
    // shared session format, so a session saved by the TUI reopens (in
    // either frontend) with the same filter.
    let mut session = dir_session();
    // Open the panel first (an unfiltered dir session seeds defaults),
    // then type the criteria into the draft.
    assert_eq!(
        press(&mut session, KeyCode::Char('f')),
        Some(SessionAction::None)
    );
    if let SessionMode::FilterPanel { draft } = &mut session.ui.mode {
        draft.pattern = "re:src !test".into();
        draft.file_type = FileTypeFilter::Files;
        draft.size = "1k..500k".into();
        draft.date = "2026-01-01..2026-06-30".into();
        draft.content = "TODO".into();
        draft.show_system = false;
    } else {
        panic!("`f` must open the filter panel");
    }
    assert_eq!(
        press(&mut session, KeyCode::Enter),
        Some(SessionAction::ScanContent),
        "the content criterion must request a scan"
    );
    let saved = session
        .ui
        .name_filter
        .as_ref()
        .expect("applied filter")
        .def
        .clone();

    let config = session_store::session_to_config(&session);
    let toml_text = config.to_toml().expect("session file text");
    let loaded =
        SessionConfig::from_toml(&toml_text).expect("session file must parse");
    let restored = FilterDef::from_settings(&loaded.settings);
    assert_eq!(restored, saved, "rich filter must survive the round trip");
    assert_eq!(restored.pattern, "re:src !test");
    assert_eq!(restored.file_type, FileTypeFilter::Files);
    assert_eq!(restored.size_min, Some(1024));
    assert_eq!(restored.size_max, Some(500 * 1024));
    assert_eq!(restored.content.as_deref(), Some("TODO"));
    assert!(restored.ignore_system);
    assert!(restored.has_extra_criteria());
}

#[test]
fn per_side_profiles_survive_the_session_file_round_trip() {
    // Issue #177: the prompt's per-side profile choices reach the
    // session file through `to_provider_ref` and must survive
    // `to_toml`/`from_toml` unchanged, so a reopened session
    // re-resolves each side with its own credentials. The endpoints
    // here are local (the TUI tests cannot resolve remote ones), so the
    // profile fields are set on the config directly to stand in for a
    // pair resolved with picked profiles.
    let session = dir_session();
    let mut config = session_store::session_to_config(&session);
    config.left.profile = Some("alpha".into());
    config.right.profile = Some("beta".into());
    let toml_text = config.to_toml().expect("session file text");
    assert!(
        toml_text.contains("profile = \"alpha\""),
        "the profile key must be written:\n{toml_text}"
    );
    let loaded =
        SessionConfig::from_toml(&toml_text).expect("session file must parse");
    assert_eq!(loaded.left.profile.as_deref(), Some("alpha"));
    assert_eq!(loaded.right.profile.as_deref(), Some("beta"));
    // A profile-less side (local or auto-matched without a store)
    // round-trips as `None`, keeping the legacy behavior.
    let plain = session_store::session_to_config(&dir_session());
    assert_eq!(plain.left.profile, None);
    let plain_text = plain.to_toml().expect("session file text");
    let plain_loaded =
        SessionConfig::from_toml(&plain_text).expect("must parse");
    assert_eq!(plain_loaded.left.profile, None);
    assert_eq!(plain_loaded.right.profile, None);
}
