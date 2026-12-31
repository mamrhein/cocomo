// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! UI components for the folder compare view.
//!
//! This module root declares the folder-compare actions and key bindings and
//! re-exports the view families from their submodules.

use cocomo_lib::Endpoint;
use gpui::{Action, KeyBinding, actions};

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

actions!(
    folder_compare,
    [
        SelectNext,
        SelectPrev,
        EnterDir,
        LeaveDir,
        ToggleExpand,
        Reload,
        NextDifference,
        PrevDifference,
        SwapSides,
        CopyToLeft,
        CopyToRight,
        CopyToOtherSide,
        MoveToLeft,
        MoveToRight,
        ExchangeEntry,
        DeleteLeftSide,
        DeleteRightSide,
        DeleteBothSide,
        CopyToFolder,
        MoveToFolder,
        RenameEntry,
        ShowAttributes,
        TouchEntry,
        ExcludeEntry,
        ToggleIgnored,
        NewFolder,
        CopyFilename,
        RefreshSelection,
        QuickCompare,
        CompareContentsHash,
        CompareContentsMeta,
        RevealInExplorer,
        SyncUpdateRight,
        SyncUpdateLeft,
        SyncUpdateBoth,
        SyncMirrorRight,
        SyncMirrorLeft,
        SetBaseLeft,
        SetBaseRight,
        SetBaseBoth,
        GoBack,
        GoForward,
    ]
);

/// Action that points one side of the comparison at a new path, from the
/// per-pane path bar's history dropdown.
#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = folder_compare, no_json)]
pub struct SetSidePath {
    /// The side whose endpoint changes.
    pub side: crate::color::Side,
    /// The new path for that side.
    pub path: String,
}

/// Action to open a text diff for a file in a new tab.
#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = folder_compare, no_json)]
pub struct OpenFileDiff {
    /// Left file endpoint.
    pub left_path: Endpoint,
    /// Right file endpoint. The side missing an orphan entry addresses
    /// the mirrored path, which the diff renders as an empty file.
    pub right_path: Endpoint,
}

/// Action to open a text merge for a file pair in a new tab.
#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = folder_compare, no_json)]
pub struct OpenMerge {
    /// Left file endpoint.
    pub left_path: Endpoint,
    /// Right file endpoint.
    pub right_path: Endpoint,
    /// When set, prompt for an ancestor first and open a three-way merge
    /// (the folder row's "Merge with ancestor…" entry).
    pub ask_ancestor: bool,
}

/// Action to open a directory compare in a new tab.
#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = folder_compare, no_json)]
pub struct OpenDirDiff {
    /// Left directory endpoint.
    pub left_path: Endpoint,
    /// Right directory endpoint.
    pub right_path: Endpoint,
}
// ---------------------------------------------------------------------------

/// Register key bindings for folder comparison navigation.
pub fn folder_compare_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("j", SelectNext, None),
        KeyBinding::new("k", SelectPrev, None),
        KeyBinding::new("down", SelectNext, None),
        KeyBinding::new("up", SelectPrev, None),
        KeyBinding::new("enter", EnterDir, None),
        KeyBinding::new("backspace", LeaveDir, None),
        // Explorer-style tree expansion on the horizontal arrows.
        KeyBinding::new("right", ToggleExpand, None),
        KeyBinding::new("left", ToggleExpand, None),
        KeyBinding::new("r", Reload, None),
        // Walk the differences: the single highest-value navigation,
        // matching the familiar next/previous-difference commands.
        KeyBinding::new("cmd-]", NextDifference, None),
        KeyBinding::new("f7", NextDifference, None),
        KeyBinding::new("cmd-[", PrevDifference, None),
        KeyBinding::new("shift-f7", PrevDifference, None),
        // Reconcile the selected entry toward each side. The spec pins
        // `cmd-r`/`ctrl-r` to copy-right and `cmd-l` to copy-left; reload
        // lives on `cmd-shift-r` (registered with the menu bindings).
        KeyBinding::new("cmd-1", CopyToLeft, None),
        KeyBinding::new("cmd-2", CopyToRight, None),
        KeyBinding::new("cmd-l", CopyToLeft, None),
        KeyBinding::new("ctrl-l", CopyToLeft, None),
        KeyBinding::new("cmd-r", CopyToRight, None),
        KeyBinding::new("ctrl-r", CopyToRight, None),
        // Step through the history of compared base-folder pairs.
        KeyBinding::new("alt-left", GoBack, None),
        KeyBinding::new("alt-right", GoForward, None),
    ]
}

// ---------------------------------------------------------------------------
// View families
// ---------------------------------------------------------------------------

mod filter_editor;
mod folder_compare;
mod folder_rules;

pub(crate) use filter_editor::open_filter_editor_dialog;
pub use folder_compare::FolderCompareView;
pub(crate) use folder_compare::{
    format_modified, run_delete_both_action, run_transfer_action, status_count,
};
pub(crate) use folder_rules::open_folder_rules_dialog;
