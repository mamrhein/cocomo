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
//! This module provides the directory comparison view, including
//! status indicators, sortable entry columns, navigation, and entry
//! rendering.

use cocomo_lib::{
    CopyOptions, DirEntryStatus, Endpoint, StatusColor, TransferAction,
    TransferItem,
};
use gpui::{
    Action, Anchor, AnyElement, App, ClipboardItem, Context, Div, Entity,
    FocusHandle, Focusable, FontWeight, Hsla, KeyBinding, Render,
    SharedString, Subscription, TestSupportExt as _, Window, actions,
    assets::IconName,
    base::Disableable as _,
    component::{
        ActiveTheme, Sizable as _, Theme, WindowExt as _,
        breadcrumb::{Breadcrumb, BreadcrumbItem},
        button::{Button, ButtonVariant, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        popover::Popover,
        spinner::Spinner,
        status_bar::StatusBar,
        table::{TableEvent, TableState},
        toolbar::{Toolbar, ToolbarGroup},
        v_flex,
    },
    div,
    prelude::*,
    rems,
};

use crate::{
    color::{ColorFields, Side},
    folder_table::FolderTableDelegate,
    menus::{
        CollapseAll, CollapseDir, CopyPathLeft, CopyPathRight, ExpandAll,
        ExpandDir, ReloadCompare, SelectAllEntries, ShowAllFilters,
        StopCompare, ToggleShowDifferent, ToggleShowHidden,
        ToggleShowLeftNewer, ToggleShowLeftOnly, ToggleShowOrphans,
        ToggleShowRightNewer, ToggleShowRightOnly, ToggleShowSame,
    },
    session_manager::GuiSessionManager,
    state::{AppState, BaseSide, StatusFilter, entry_endpoints},
};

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
// Folder Compare View
// ---------------------------------------------------------------------------

/// The main folder comparison view.
///
/// Renders only its own regions (path header, entry list, status bar).
/// The window chrome (tab bar, toolbar) and keyboard focus are owned by
/// [`crate::tabview::WindowRoot`]; this view never requests focus from
/// `render`.
pub struct FolderCompareView {
    /// Handle to the application state.
    state: Entity<AppState>,
    /// Handle to the session manager.
    session_manager: Entity<GuiSessionManager>,
    /// State of the single comparison table.
    ///
    /// Created lazily on the first content render: the delegate needs
    /// the window's rem size for its column widths.
    table_state: Option<Entity<TableState<FolderTableDelegate>>>,
    /// Subscription forwarding table events (clicks, double-clicks) to
    /// [`AppState`].
    _table_subscription: Option<Subscription>,
    /// Subscription refreshing the table when the app state changes.
    _state_subscription: Option<Subscription>,
    /// Editable name-filter combo in toolbar row 2.
    ///
    /// Created lazily on the first row-2 render: the row is rendered by
    /// `WindowRoot`, which is where a window handle is available for
    /// `InputState`.
    filter_input: Option<Entity<InputState>>,
    /// Subscription that commits the filter input on Enter.
    _filter_subscription: Option<Subscription>,
    /// Editable left-side path field of the pane path bar.
    left_path_input: Option<Entity<InputState>>,
    /// Editable right-side path field of the pane path bar.
    right_path_input: Option<Entity<InputState>>,
    /// Subscriptions committing the path fields on Enter.
    _path_subscriptions: Vec<Subscription>,
}

impl FolderCompareView {
    /// Create a new folder compare view.
    pub fn new(
        state: Entity<AppState>,
        session_manager: Entity<GuiSessionManager>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Trigger auto-load of comparison if not already loaded.
        state.update(cx, |state, cx| {
            state.trigger_auto_load(cx);
        });

        Self {
            state,
            session_manager,
            table_state: None,
            _table_subscription: None,
            _state_subscription: None,
            filter_input: None,
            _filter_subscription: None,
            left_path_input: None,
            right_path_input: None,
            _path_subscriptions: Vec::new(),
        }
    }

    /// Return the focus handle for keyboard navigation.
    pub fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.state.read(cx).focus_handle(cx).clone()
    }

    /// Return the application-state entity this view renders.
    ///
    /// The window root reads the filter state from here to keep the View
    /// menu's checkmarks in sync with the active tab.
    pub fn folder_state(&self) -> Entity<AppState> {
        self.state.clone()
    }

    /// Re-point this view at a new owning manager.
    ///
    /// Called when the tab moves to another window; follow-up tabs and
    /// dirty marks must go to the window the view now lives in.
    pub fn set_session_manager(&mut self, manager: Entity<GuiSessionManager>) {
        self.session_manager = manager;
    }

    /// Render toolbar row 2 for this folder tab: pair controls, the
    /// name-filter combo with history, the filter-editor trigger,
    /// section navigation, and reload.
    ///
    /// Called by `WindowRoot` through [`crate::tabview::TabEntity`]; the
    /// controls update [`AppState`] directly rather than dispatching
    /// actions, because a toolbar click does not move keyboard focus to
    /// the (possibly unfocused) view.
    pub fn render_view_toolbar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Create the filter input on first render and commit its value
        // when the user presses Enter.
        if self.filter_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Name filter, e.g. *.rs")
            });
            self._filter_subscription =
                Some(cx.subscribe(&input, |this, input, event, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        let value = input.read(cx).value().to_string();
                        this.state.update(cx, |state, cx| {
                            state.push_filter_pattern(&value, cx);
                        });
                    }
                }));
            self.filter_input = Some(input);
        }
        let input = self.filter_input.clone().expect("just created");

        let (pattern, history) = {
            let state = self.state.read(cx);
            (
                state.filter_pattern().unwrap_or("").to_string(),
                state.filter_history().to_vec(),
            )
        };
        // Seed the input once from the session's stored pattern.
        if !pattern.is_empty() && input.read(cx).value().is_empty() {
            input.update(cx, |state, cx| {
                state.set_value(pattern.clone(), window, cx);
            });
        }

        let theme = cx.theme();

        let swap_btn = Button::new("row2_swap")
            .icon(IconName::ArrowLeftRight)
            .ghost()
            .small()
            .tooltip("Swap sides")
            .accessibility_label("Swap sides")
            .on_click({
                let state = self.state.clone();
                move |_, _, cx| {
                    state.update(cx, |state, cx| {
                        state.swap_sides(cx);
                    });
                }
            });

        // Stop is only offered while a scan or content pass is in
        // flight; it aborts the task and keeps the displayed results.
        let stop_btn = {
            let loading = self.state.read(cx).is_loading();
            Button::new("row2_stop")
                .icon(IconName::CircleStop)
                .ghost()
                .small()
                .disabled(!loading)
                .tooltip("Stop comparison")
                .accessibility_label("Stop comparison")
                .on_click({
                    let state = self.state.clone();
                    move |_, _, cx| {
                        state.update(cx, |state, cx| {
                            state.stop(cx);
                        });
                    }
                })
        };

        // History dropdown: newest first; picking an entry makes it the
        // current pattern again.
        let state_entity = self.state.clone();
        let history_input = input.clone();
        let history_btn = Button::new("row2_filter_history")
            .icon(IconName::ChevronDown)
            .ghost()
            .small()
            .disabled(history.is_empty())
            .tooltip("Filter history")
            .accessibility_label("Filter history")
            .dropdown_menu(move |menu, _, _| {
                let input = history_input.clone();
                let state = state_entity.clone();
                let mut menu = menu;
                for pattern in history.iter().rev() {
                    let input = input.clone();
                    let state = state.clone();
                    let pattern = pattern.clone();
                    menu = menu.item(
                        PopupMenuItem::new(pattern.clone()).on_click(
                            move |_, window, cx| {
                                input.update(cx, |input, cx| {
                                    input.set_value(
                                        pattern.clone(),
                                        window,
                                        cx,
                                    );
                                });
                                state.update(cx, |state, cx| {
                                    state.push_filter_pattern(&pattern, cx);
                                });
                            },
                        ),
                    );
                }
                menu
            });

        // The full filter editor manages the session's include and
        // exclude rule list; the combo above stays the quick path.
        let filters_btn = Button::new("row2_filters_dialog")
            .icon(IconName::Ellipsis)
            .ghost()
            .small()
            .tooltip("Open filter editor")
            .accessibility_label("Open filter editor")
            .on_click({
                let state = self.state.clone();
                move |_, window, cx| {
                    open_filter_editor_dialog(state.clone(), window, cx);
                }
            });

        // Difference sections are a text-view concept; the buttons are
        // placeholders here and wired for text tabs in a later phase.
        let prev_section_btn = Button::new("row2_prev_section")
            .icon(IconName::ChevronsUp)
            .ghost()
            .small()
            .disabled(true)
            .tooltip("Previous difference section (coming soon)")
            .accessibility_label("Previous difference section");
        let next_section_btn = Button::new("row2_next_section")
            .icon(IconName::ChevronsDown)
            .ghost()
            .small()
            .disabled(true)
            .tooltip("Next difference section (coming soon)")
            .accessibility_label("Next difference section");

        let reload_btn = Button::new("row2_reload")
            .icon(IconName::RefreshCw)
            .ghost()
            .small()
            .tooltip("Reload comparison")
            .accessibility_label("Reload comparison")
            .on_click({
                let state = self.state.clone();
                move |_, _, cx| {
                    state.update(cx, |state, cx| {
                        state.reload(cx);
                    });
                }
            });

        // Folder sync sessions run their named presets from row 2. A
        // preset dispatches the corresponding sync action, so the
        // confirmation dialog and the run path stay identical to the
        // Synchronize menu.
        let is_sync = self.state.read(cx).is_sync_mode();
        let presets = cx
            .global::<crate::options::AppOptions>()
            .sync_presets
            .clone();
        let sync_preset_btn = Button::new("row2_sync_preset")
            .icon(IconName::FolderSync)
            .ghost()
            .small()
            .tooltip("Run a folder sync preset")
            .accessibility_label("Run a folder sync preset")
            .dropdown_menu(move |menu, _, _| {
                if presets.is_empty() {
                    return menu.label("No presets. Add them under Options.");
                }
                let mut menu = menu;
                for preset in presets.iter() {
                    let kind = preset.kind;
                    menu = menu.item(
                        PopupMenuItem::new(preset.name.clone()).on_click(
                            move |_, window, cx| {
                                window.dispatch_action(
                                    crate::sync_presets::sync_preset_action(
                                        kind,
                                    ),
                                    cx,
                                );
                            },
                        ),
                    );
                }
                menu
            });

        let toolbar = Toolbar::new("view-toolbar")
            .child(
                ToolbarGroup::new("view-toolbar-pair")
                    .label("Pair")
                    .child(swap_btn)
                    .child(stop_btn),
            )
            .child(
                ToolbarGroup::new("view-toolbar-filter")
                    .label("Filters")
                    .content(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Input::new(&input)
                                    .small()
                                    .w_64()
                                    .text_color(theme.foreground),
                            )
                            .child(history_btn)
                            .child(filters_btn),
                    ),
            )
            .child(
                ToolbarGroup::new("view-toolbar-sections")
                    .label("Sections")
                    .child(prev_section_btn)
                    .child(next_section_btn),
            )
            .child(
                ToolbarGroup::new("view-toolbar-reload")
                    .label("Reload")
                    .child(reload_btn),
            );
        let toolbar = if is_sync {
            toolbar.child(
                ToolbarGroup::new("view-toolbar-sync")
                    .label("Sync")
                    .content(h_flex().items_center().child(sync_preset_btn)),
            )
        } else {
            toolbar
        };
        toolbar.into_any_element()
    }

    /// Handle the select-next action.
    fn select_next(
        &mut self,
        _: &SelectNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.select_next(cx);
        });
    }

    /// Handle the select-previous action.
    fn select_prev(
        &mut self,
        _: &SelectPrev,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.select_previous(cx);
        });
    }

    /// Handle the enter action: a directory replaces the current view
    /// with its subtree; a file opens a child text-diff session.
    fn enter_dir(
        &mut self,
        _: &EnterDir,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_dir = self.state.read(cx).selected_entry().is_some_and(|e| {
            e.left.as_ref().is_some_and(|l| l.is_dir)
                || e.right.as_ref().is_some_and(|r| r.is_dir)
        });
        if is_dir {
            self.state.update(cx, |state, cx| {
                state.navigate_into_subdir(cx);
            });
            return;
        }
        let endpoints = self.state.read(cx).selected_endpoints();
        if let Some((left, right)) = endpoints {
            cx.dispatch_action(&OpenFileDiff {
                left_path: left,
                right_path: right,
            });
        }
    }

    /// Handle the expand/collapse action on the selected directory.
    fn toggle_expand(
        &mut self,
        _: &ToggleExpand,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self.state.read(cx).selected_index();
        let path = {
            let state = self.state.read(cx);
            state.row_at(path).map(|row| row.path().to_string())
        };
        let Some(path) = path else { return };
        let is_dir = self.state.read(cx).selected_entry().is_some_and(|e| {
            e.left.as_ref().is_some_and(|l| l.is_dir)
                || e.right.as_ref().is_some_and(|r| r.is_dir)
        });
        if !is_dir {
            return;
        }
        self.state.update(cx, |state, cx| {
            state.toggle_expanded(&path, cx);
        });
    }

    /// Handle the leave-directory action.
    fn leave_dir(
        &mut self,
        _: &LeaveDir,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.navigate_up(cx);
        });
    }

    /// Handle the reload action.
    fn reload(&mut self, _: &Reload, _: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.reload(cx);
        });
    }

    /// Handle the ReloadCompare action dispatched from menus or toolbar.
    fn handle_reload_compare(
        &mut self,
        _: &ReloadCompare,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.reload(cx);
        });
    }

    /// Handle the StopCompare action dispatched from the Session menu:
    /// abort the in-flight comparison, keeping the displayed results.
    fn handle_stop_compare(
        &mut self,
        _: &StopCompare,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.stop(cx);
        });
    }

    /// Handle OpenFileDiff: route the file pair through the file-format
    /// registry (UI spec section 7.2) and open the matching view.
    fn handle_open_file_diff(
        &mut self,
        action: &OpenFileDiff,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_resolved_pair(
            action.left_path.clone(),
            action.right_path.clone(),
            false,
            cx,
        );
    }

    /// Open a diff tab on the given endpoints, resolving them to their
    /// final targets first when both sides address a symbolic link, so a
    /// view opened on a link pair shows the nodes the links finally
    /// point to. A pair that settles on two directories opens as a dir
    /// diff even on the file intent; a pair that cannot be resolved
    /// (either side is not a link or its chain never settles) opens
    /// unchanged, as before.
    fn open_resolved_pair(
        &self,
        left: Endpoint,
        right: Endpoint,
        dir_intent: bool,
        cx: &mut Context<Self>,
    ) {
        let mgr = self.session_manager.clone();
        let parent = self.state.downgrade();
        let join_handle = crate::runtime::spawn_on_tokio({
            // Clone into the resolution future; the originals stay for
            // the fallback below.
            let (resolve_left, resolve_right) = (left.clone(), right.clone());
            async move {
                anyhow::Ok(
                    crate::state::resolve_open_pair(
                        resolve_left,
                        resolve_right,
                    )
                    .await,
                )
            }
        });
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let resolved = join_handle.await.ok().and_then(|r| r.ok());
                async_app.update(|cx| {
                    mgr.update(cx, |mgr, cx| {
                        let open = |l: Endpoint,
                                    r: Endpoint,
                                    dir_intent: bool,
                                    mgr: &mut GuiSessionManager,
                                    cx: &mut Context<GuiSessionManager>| {
                            if dir_intent {
                                mgr.add_dir_diff_tab(l, r, cx);
                            } else {
                                let kind = crate::file_formats::
                                    FileFormatRegistry::view_kind(
                                        l.path(),
                                        cx,
                                    );
                                mgr.add_file_pair_tab(
                                    kind,
                                    l,
                                    r,
                                    Some(parent.clone()),
                                    cx,
                                );
                            }
                        };
                        match resolved {
                            // Both links settle on directories: a dir
                            // diff is the only view that shows the pair.
                            Some((l, r, true)) => {
                                mgr.add_dir_diff_tab(l, r, cx);
                            }
                            Some((l, r, false)) => {
                                open(l, r, dir_intent, mgr, cx);
                            }
                            None => {
                                open(left, right, dir_intent, mgr, cx);
                            }
                        }
                    });
                });
            }
        })
        .detach();
    }

    /// Handle OpenDirDiff: dispatch to session manager to create a dir diff
    /// tab. A link pair is resolved to its final targets first (see
    /// [`Self::open_resolved_pair`]).
    fn handle_open_dir_diff(
        &mut self,
        action: &OpenDirDiff,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_resolved_pair(
            action.left_path.clone(),
            action.right_path.clone(),
            true,
            cx,
        );
    }

    /// Handle OpenMerge: open the pair as a text merge tab. Without an
    /// ancestor request this is a two-way merge (a folder comparison has
    /// no ancestor to offer); with it, the user is prompted for an
    /// ancestor file and the merge opens three-way.
    fn handle_open_merge(
        &mut self,
        action: &OpenMerge,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.session_manager.clone();
        if !action.ask_ancestor {
            manager.update(cx, |mgr, cx| {
                mgr.add_text_merge_tab(
                    action.left_path.clone(),
                    action.right_path.clone(),
                    None,
                    cx,
                );
            });
            return;
        }
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose the ancestor file".into()),
        });
        let left = action.left_path.clone();
        let right = action.right_path.clone();
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let cx = cx.clone();
            async move {
                let path = match receiver.await {
                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                    _ => return,
                };
                let Some(path) = path else { return };
                cx.update(|cx| {
                    manager.update(cx, |mgr, cx| {
                        mgr.add_text_merge_tab(
                            left.clone(),
                            right.clone(),
                            Some(Endpoint::local(path.clone())),
                            cx,
                        );
                    });
                });
            }
        })
        .detach();
    }

    /// Handle the CopyPathLeft action: copy the selected entry's left
    /// path to the clipboard.
    fn handle_copy_path_left(
        &mut self,
        _: &CopyPathLeft,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.state.read(cx).selected_left_path() {
            cx.write_to_clipboard(ClipboardItem::new_string(path));
        }
    }

    /// Handle the CopyPathRight action: copy the selected entry's right
    /// path to the clipboard.
    fn handle_copy_path_right(
        &mut self,
        _: &CopyPathRight,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.state.read(cx).selected_right_path() {
            cx.write_to_clipboard(ClipboardItem::new_string(path));
        }
    }

    /// Handle the SelectAllEntries action: add every visible entry to the
    /// selection.
    fn handle_select_all_entries(
        &mut self,
        _: &SelectAllEntries,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state
            .update(cx, |state, cx| state.select_all_entries(cx));
    }

    /// Scroll the table so the current selection is visible at the top.
    /// Used after difference walking, which can jump far from the
    /// visible range.
    fn scroll_to_selection(&self, cx: &mut App) {
        let selected = self.state.read(cx).selected_index();
        if let Some(table_state) = self.table_state.as_ref() {
            table_state.update(cx, |table, cx| {
                table.scroll_to_row(selected, cx);
            });
        }
    }

    /// Handle the next-difference action: jump to the following non-identical
    /// entry among the visible rows.
    fn handle_next_difference(
        &mut self,
        _: &NextDifference,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.select_next_difference(cx);
        });
        self.scroll_to_selection(cx);
    }

    /// Handle the previous-difference action.
    fn handle_prev_difference(
        &mut self,
        _: &PrevDifference,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.select_previous_difference(cx);
        });
        self.scroll_to_selection(cx);
    }

    /// Handle the swap-sides action.
    fn handle_swap_sides(
        &mut self,
        _: &SwapSides,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.swap_sides(cx);
        });
    }

    /// Run the transfer `action` on the selected entry.
    ///
    /// Delegates to the free function of the same name so the toolbar's
    /// Ops group can reuse the confirmation flow.
    fn run_transfer_action(
        &mut self,
        action: TransferAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        run_transfer_action(self.state.clone(), action, window, cx);
    }

    /// Handle copy-to-left: reconcile the selected entry by copying it
    /// from the right side to the left.
    fn handle_copy_to_left(
        &mut self,
        _: &CopyToLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_transfer_action(TransferAction::CopyLeft, window, cx);
    }

    /// Handle copy-to-right: reconcile the selected entry by copying it
    /// from the left side to the right.
    fn handle_copy_to_right(
        &mut self,
        _: &CopyToRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_transfer_action(TransferAction::CopyRight, window, cx);
    }

    /// Handle move-to-left: move the right entry to the left side.
    fn handle_move_to_left(
        &mut self,
        _: &MoveToLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_transfer_action(TransferAction::MoveLeft, window, cx);
    }

    /// Handle move-to-right: move the left entry to the right side.
    fn handle_move_to_right(
        &mut self,
        _: &MoveToRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_transfer_action(TransferAction::MoveRight, window, cx);
    }

    /// Handle delete-left: remove the entry from the left side.
    fn handle_delete_left(
        &mut self,
        _: &DeleteLeftSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_transfer_action(TransferAction::DeleteLeft, window, cx);
    }

    /// Handle delete-right: remove the entry from the right side.
    fn handle_delete_right(
        &mut self,
        _: &DeleteRightSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_transfer_action(TransferAction::DeleteRight, window, cx);
    }

    /// Handle delete-both: remove the entry from both sides in one
    /// batched transfer, after the same confirmation as the single-side
    /// deletes.
    fn handle_delete_both(
        &mut self,
        _: &DeleteBothSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        run_delete_both_action(self.state.clone(), window, cx);
    }

    /// Handle the set-base-folder actions: re-root the session at the
    /// selected entry for the requested side(s).
    fn handle_set_base(
        &mut self,
        side: BaseSide,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.set_base_folder(side, cx);
        });
    }

    /// Handle set-base-left.
    fn handle_set_base_left(
        &mut self,
        _: &SetBaseLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_set_base(BaseSide::Left, window, cx);
    }

    /// Handle set-base-right.
    fn handle_set_base_right(
        &mut self,
        _: &SetBaseRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_set_base(BaseSide::Right, window, cx);
    }

    /// Handle set-base-both.
    fn handle_set_base_both(
        &mut self,
        _: &SetBaseBoth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_set_base(BaseSide::Both, window, cx);
    }

    /// Handle the back action: step to the previously compared
    /// base-folder pair.
    fn handle_go_back(
        &mut self,
        _: &GoBack,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| state.go_back(cx));
    }

    /// Handle the forward action.
    fn handle_go_forward(
        &mut self,
        _: &GoForward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| state.go_forward(cx));
    }

    // -----------------------------------------------------------------------
    // Row commands (spec section 4.4)
    // -----------------------------------------------------------------------

    /// Handle a path-history selection: point one side at the picked
    /// path and re-compare.
    fn handle_set_side_path(
        &mut self,
        action: &SetSidePath,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = action.path.clone();
        self.state.update(cx, |state, cx| {
            state.set_side_path(action.side, &path, cx);
        });
    }

    /// Handle Quick Compare: open a child session over the selected
    /// entry. Directories get a metadata-only folder compare, files a
    /// text diff.
    fn handle_quick_compare(
        &mut self,
        _: &QuickCompare,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((left, right)) = self.state.read(cx).selected_endpoints()
        else {
            return;
        };
        let (is_dir, has_right) = {
            let state = self.state.read(cx);
            let entry = match state.selected_entry() {
                Some(e) => e,
                None => return,
            };
            (
                entry.left.as_ref().is_some_and(|l| l.is_dir)
                    || entry.right.as_ref().is_some_and(|r| r.is_dir),
                entry.right.is_some(),
            )
        };
        if is_dir {
            self.session_manager.update(cx, |mgr, cx| {
                mgr.add_folder_tab(left, right, false, cx);
            });
        } else {
            let right = if has_right { right.clone() } else { right };
            let parent = self.state.downgrade();
            self.session_manager.update(cx, |mgr, cx| {
                mgr.add_text_diff_tab(left, right, Some(parent), cx);
            });
        }
    }

    /// Switch the comparison strategy to content hashing.
    fn handle_compare_contents_hash(
        &mut self,
        _: &CompareContentsHash,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state
            .update(cx, |state, cx| state.set_compare_files(true, cx));
    }

    /// Switch the comparison strategy to metadata only (size & date).
    fn handle_compare_contents_meta(
        &mut self,
        _: &CompareContentsMeta,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state
            .update(cx, |state, cx| state.set_compare_files(false, cx));
    }

    /// Copy an orphan entry to the side that is missing it.
    fn handle_copy_to_other_side(
        &mut self,
        _: &CopyToOtherSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_left = self
            .state
            .read(cx)
            .selected_entry()
            .is_some_and(|e| e.left.is_some());
        self.run_transfer_action(
            if has_left {
                TransferAction::CopyRight
            } else {
                TransferAction::CopyLeft
            },
            window,
            cx,
        );
    }

    /// Exchange the selected entry between the sides after confirmation:
    /// both sides lose their current version.
    fn handle_exchange(
        &mut self,
        _: &ExchangeEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.read(cx).can_exchange() {
            self.state.update(cx, |state, cx| {
                state.explain_blocked_transfer(cx);
            });
            return;
        }
        let name = self
            .state
            .read(cx)
            .selected_entry()
            .map(|e| e.name.clone())
            .unwrap_or_default();
        let state = self.state.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            alert
                .confirm()
                .title("Exchange both versions?")
                .description(format!(
                    "The left and right versions of \"{name}\" swap places. \
                     Both current versions are overwritten."
                ))
                .ok_text("Exchange")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    state.update(cx, |state, cx| {
                        state.exchange_selected(cx);
                    });
                    true
                })
        });
    }

    /// Copy or move the selected entry into a folder picked through the
    /// native directory dialog.
    fn run_copy_to_folder(
        &mut self,
        move_entry: bool,
        cx: &mut Context<Self>,
    ) {
        if self.state.read(cx).selected_entry().is_none() {
            return;
        }
        let state = self.state.clone();
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                if move_entry {
                    "Move to folder"
                } else {
                    "Copy to folder"
                }
                .into(),
            ),
        });
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let cx = cx.clone();
            async move {
                let paths = match receiver.await {
                    Ok(Ok(Some(paths))) => paths,
                    _ => return,
                };
                let Some(dir) = paths.into_iter().next() else {
                    return;
                };
                cx.update(|cx| {
                    state.update(cx, |state, cx| {
                        state.copy_selected_to_folder(dir, move_entry, cx);
                    });
                });
            }
        })
        .detach();
    }

    /// Handle Copy to Folder…
    fn handle_copy_to_folder(
        &mut self,
        _: &CopyToFolder,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_copy_to_folder(false, cx);
    }

    /// Handle Move to Folder…
    fn handle_move_to_folder(
        &mut self,
        _: &MoveToFolder,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_copy_to_folder(true, cx);
    }

    /// Handle Rename…: a dialog prefilled with the entry name; OK
    /// renames the entry on every side that has it.
    fn handle_rename(
        &mut self,
        _: &RenameEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(name) =
            self.state.read(cx).selected_entry().map(|e| e.name.clone())
        else {
            return;
        };
        let state = self.state.clone();
        let input =
            cx.new(|cx| InputState::new(window, cx).default_value(&name));
        window.open_dialog(cx, move |dialog, _, _| {
            let state = state.clone();
            let input = input.clone();
            let name = name.clone();
            dialog
                .title("Rename entry")
                .child(Input::new(&input))
                .footer(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("rename_cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("rename_ok")
                                .label("Rename")
                                .primary()
                                .on_click(move |_, window, cx| {
                                    let new_name = input
                                        .read(cx)
                                        .value()
                                        .trim()
                                        .to_string();
                                    if !new_name.is_empty() && new_name != name
                                    {
                                        state.update(cx, |state, cx| {
                                            state
                                                .rename_selected(new_name, cx);
                                        });
                                    }
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    /// Handle Attributes: an informational modal over the selected
    /// entry's metadata.
    fn handle_attributes(
        &mut self,
        _: &ShowAttributes,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let detail = self.state.read(cx).selected_attributes();
        let Some(detail) = detail else { return };
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(format!("Attributes — {name}", name = detail.name))
                .child(
                    v_flex()
                        .gap_1()
                        .text_sm()
                        .child(format!("Status: {}", detail.status))
                        .child(format!("Left: {}", detail.left))
                        .child(format!("Right: {}", detail.right)),
                )
        });
    }

    /// Handle Touch: set the selected entry's modification time to now.
    fn handle_touch(
        &mut self,
        _: &TouchEntry,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| state.touch_selected(cx));
    }

    /// Handle Exclude: add the entry name to the session's name filter.
    fn handle_exclude(
        &mut self,
        _: &ExcludeEntry,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state
            .update(cx, |state, cx| state.exclude_selected(cx));
    }

    /// Handle the Ignored toggle for the selected entry.
    fn handle_toggle_ignored(
        &mut self,
        _: &ToggleIgnored,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(name) =
            self.state.read(cx).selected_entry().map(|e| e.name.clone())
        else {
            return;
        };
        self.state.update(cx, |state, cx| {
            state.toggle_ignored(&name, cx);
        });
    }

    /// Handle New Folder: create a folder on both sides.
    fn handle_new_folder(
        &mut self,
        _: &NewFolder,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| state.new_folder_both(cx));
    }

    /// Handle Copy Filename.
    fn handle_copy_filename(
        &mut self,
        _: &CopyFilename,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(name) =
            self.state.read(cx).selected_entry().map(|e| e.name.clone())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(name));
        }
    }

    /// Handle Refresh Selection: re-read the pair from disk.
    fn handle_refresh_selection(
        &mut self,
        _: &RefreshSelection,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| state.reload(cx));
    }

    /// Run a whole-comparison sync after confirmation; mirrors confirm
    /// as destructive because they delete the target side's extras.
    ///
    /// The confirmation dialog lists every planned op in the grouped
    /// format shared with the TUI (see [`sync_op_summary_lines`]), with
    /// the irreversible delete rows leading so they stay reviewable
    /// without scrolling even for large plans.
    fn run_sync_action(
        &mut self,
        kind: crate::state::SyncKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((items, _)) = self.state.read(cx).sync_plan(kind) else {
            self.state.update(cx, |state, cx| {
                state.set_notice("Nothing to synchronize".to_string(), cx);
            });
            return;
        };
        let count = items.len();
        let lines = sync_op_summary_lines(&items);
        let state = self.state.clone();
        let label = kind.label();
        let destructive = kind.destructive();
        window.open_dialog(cx, move |dialog, _, cx| {
            // Clone per builder call: the builder is an `Fn` closure
            // that may run on every layer rebuild.
            let state = state.clone();
            let theme = cx.theme().clone();
            dialog
                .title(format!("{label}?"))
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "{count} node{}",
                                    if count > 1 { "s" } else { "" }
                                )),
                        )
                        .child(
                            // Scroll container so large plans stay
                            // reviewable; the deletes lead, so the
                            // irreversible rows are visible without
                            // scrolling.
                            div()
                                .id("sync_op_summary")
                                .w_full()
                                .max_h(rems(20.))
                                .overflow_y_scroll()
                                .child(v_flex().gap_1().children(
                                    lines.iter().map(|line| {
                                        if line.group_summary {
                                            div()
                                                .id(format!(
                                                    "sync_op_group:{}",
                                                    line.key
                                                ))
                                                .text_sm()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(sync_group_color(
                                                    line.action,
                                                    &theme,
                                                ))
                                                .child(line.text.clone())
                                                .test_support()
                                                .into_any_element()
                                        } else {
                                            div()
                                                .id(format!(
                                                    "sync_op_path:{}",
                                                    line.key
                                                ))
                                                .pl_4()
                                                .text_sm()
                                                .child(line.text.clone())
                                                .test_support()
                                                .into_any_element()
                                        }
                                    }),
                                ))
                                .test_support(),
                        ),
                )
                .footer(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("sync_cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child({
                            let mut ok = Button::new("sync_confirm")
                                .label(label)
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    state.update(cx, |state, cx| {
                                        state.run_sync(kind, cx);
                                    });
                                });
                            ok = if destructive {
                                ok.danger()
                            } else {
                                ok.primary()
                            };
                            ok
                        }),
                )
        });
    }

    /// Handle Synchronize ▸ Update Right.
    fn handle_sync_update_right(
        &mut self,
        _: &SyncUpdateRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_action(crate::state::SyncKind::UpdateRight, window, cx);
    }

    /// Handle Synchronize ▸ Update Left.
    fn handle_sync_update_left(
        &mut self,
        _: &SyncUpdateLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_action(crate::state::SyncKind::UpdateLeft, window, cx);
    }

    /// Handle Synchronize ▸ Update Both.
    fn handle_sync_update_both(
        &mut self,
        _: &SyncUpdateBoth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_action(crate::state::SyncKind::UpdateBoth, window, cx);
    }

    /// Handle Synchronize ▸ Mirror to Right.
    fn handle_sync_mirror_right(
        &mut self,
        _: &SyncMirrorRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_action(crate::state::SyncKind::MirrorRight, window, cx);
    }

    /// Handle Synchronize ▸ Mirror to Left.
    fn handle_sync_mirror_left(
        &mut self,
        _: &SyncMirrorLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_action(crate::state::SyncKind::MirrorLeft, window, cx);
    }

    /// Handle Explorer: open the selected entry in the file explorer.
    fn handle_reveal(
        &mut self,
        _: &RevealInExplorer,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Reveal the side that actually carries the entry; an orphan's
        // other half is a path that exists nowhere.
        let endpoint = {
            let state = self.state.read(cx);
            state.selected_entry().map(|entry| {
                let (left, right) =
                    entry_endpoints(entry, state.left(), state.right());
                if entry.left.is_some() { left } else { right }
            })
        };
        let Some(endpoint) = endpoint else { return };
        if let Err(e) = crate::fsops::reveal_in_explorer(&endpoint) {
            self.state.update(cx, |state, cx| {
                state.set_notice(e.clone(), cx);
            });
            crate::menus::notify_error(e, cx);
        }
    }

    /// Handle a display-filter toggle dispatched from the View menu. The
    /// filter state lives in [`AppState`]; the toggle flips one status
    /// group (umbrella groups flip both side-specific bits).
    fn handle_toggle_show_same(
        &mut self,
        _: &ToggleShowSame,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::Equal, cx);
        });
    }

    /// Handle the show-different filter toggle.
    fn handle_toggle_show_different(
        &mut self,
        _: &ToggleShowDifferent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::Different, cx);
        });
    }

    /// Handle the show-left-newer filter toggle.
    fn handle_toggle_show_left_newer(
        &mut self,
        _: &ToggleShowLeftNewer,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::LeftNewer, cx);
        });
    }

    /// Handle the show-right-newer filter toggle.
    fn handle_toggle_show_right_newer(
        &mut self,
        _: &ToggleShowRightNewer,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::RightNewer, cx);
        });
    }

    /// Handle the show-orphans filter toggle.
    fn handle_toggle_show_orphans(
        &mut self,
        _: &ToggleShowOrphans,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::Orphans, cx);
        });
    }

    /// Handle the show-left-only filter toggle.
    fn handle_toggle_show_left_only(
        &mut self,
        _: &ToggleShowLeftOnly,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::LeftOnly, cx);
        });
    }

    /// Handle the show-right-only filter toggle.
    fn handle_toggle_show_right_only(
        &mut self,
        _: &ToggleShowRightOnly,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_status_filter(StatusFilter::RightOnly, cx);
        });
    }

    /// Handle the show-hidden-items filter toggle.
    fn handle_toggle_show_hidden(
        &mut self,
        _: &ToggleShowHidden,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| {
            state.toggle_show_hidden(cx);
        });
    }

    /// Handle Show all: reset every display filter to visible.
    fn handle_show_all(
        &mut self,
        _: &ShowAllFilters,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state
            .update(cx, |state, cx| state.show_all_filters(cx));
    }

    /// Expand or collapse the selected directory, backing the View menu's
    /// separate Expand/Collapse directory items.
    fn handle_dir_expansion(
        &mut self,
        expanded: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.state.read(cx).selected_index();
        let path = {
            let state = self.state.read(cx);
            if !state.selected_is_dir() {
                return;
            }
            state.row_at(index).map(|row| row.path().to_string())
        };
        let Some(path) = path else { return };
        self.state.update(cx, |state, cx| {
            state.set_dir_expanded(&path, expanded, cx);
        });
    }

    /// Handle Expand directory.
    fn handle_expand_dir(
        &mut self,
        _: &ExpandDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_dir_expansion(true, window, cx);
    }

    /// Handle Collapse directory.
    fn handle_collapse_dir(
        &mut self,
        _: &CollapseDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_dir_expansion(false, window, cx);
    }

    /// Handle Expand all.
    fn handle_expand_all(
        &mut self,
        _: &ExpandAll,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| state.expand_all(cx));
    }

    /// Handle Collapse all.
    fn handle_collapse_all(
        &mut self,
        _: &CollapseAll,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.update(cx, |state, cx| state.collapse_all(cx));
    }
}

impl Render for FolderCompareView {
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Key bindings are registered globally at startup; keyboard focus is
        // acquired by `WindowRoot` on tab activation. Tracking the focus
        // handle here makes this region (with its `key_context` and
        // `on_action` handlers) the focused region for keyboard input.
        let focus_handle = self.focus_handle(cx);

        div()
            .key_context("FolderCompare")
            .track_focus(&focus_handle)
            .flex()
            .flex_col()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .text_sm()
            // Header bar
            .child(self.render_header(cx))
            // Main content area
            .child(self.render_content(window, cx))
            // Status bar
            .child(self.render_status_bar(cx))
            // View-scoped action handlers (keyboard shortcuts).
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::enter_dir))
            .on_action(cx.listener(Self::leave_dir))
            .on_action(cx.listener(Self::toggle_expand))
            .on_action(cx.listener(Self::reload))
            .on_action(cx.listener(Self::handle_next_difference))
            .on_action(cx.listener(Self::handle_prev_difference))
            .on_action(cx.listener(Self::handle_swap_sides))
            .on_action(cx.listener(Self::handle_copy_to_left))
            .on_action(cx.listener(Self::handle_copy_to_right))
            .on_action(cx.listener(Self::handle_move_to_left))
            .on_action(cx.listener(Self::handle_move_to_right))
            .on_action(cx.listener(Self::handle_delete_left))
            .on_action(cx.listener(Self::handle_delete_right))
            .on_action(cx.listener(Self::handle_delete_both))
            .on_action(cx.listener(Self::handle_set_base_left))
            .on_action(cx.listener(Self::handle_set_base_right))
            .on_action(cx.listener(Self::handle_set_base_both))
            .on_action(cx.listener(Self::handle_go_back))
            .on_action(cx.listener(Self::handle_go_forward))
            // Row commands (context menu).
            .on_action(cx.listener(Self::handle_set_side_path))
            .on_action(cx.listener(Self::handle_quick_compare))
            .on_action(cx.listener(Self::handle_compare_contents_hash))
            .on_action(cx.listener(Self::handle_compare_contents_meta))
            .on_action(cx.listener(Self::handle_copy_to_other_side))
            .on_action(cx.listener(Self::handle_exchange))
            .on_action(cx.listener(Self::handle_copy_to_folder))
            .on_action(cx.listener(Self::handle_move_to_folder))
            .on_action(cx.listener(Self::handle_rename))
            .on_action(cx.listener(Self::handle_attributes))
            .on_action(cx.listener(Self::handle_touch))
            .on_action(cx.listener(Self::handle_exclude))
            .on_action(cx.listener(Self::handle_toggle_ignored))
            .on_action(cx.listener(Self::handle_new_folder))
            .on_action(cx.listener(Self::handle_copy_filename))
            .on_action(cx.listener(Self::handle_refresh_selection))
            .on_action(cx.listener(Self::handle_sync_update_right))
            .on_action(cx.listener(Self::handle_sync_update_left))
            .on_action(cx.listener(Self::handle_sync_update_both))
            .on_action(cx.listener(Self::handle_sync_mirror_right))
            .on_action(cx.listener(Self::handle_sync_mirror_left))
            .on_action(cx.listener(Self::handle_reveal))
            // Display filters (View menu; shares the show-mask with the
            // toolbar preset buttons).
            .on_action(cx.listener(Self::handle_toggle_show_same))
            .on_action(cx.listener(Self::handle_toggle_show_different))
            .on_action(cx.listener(Self::handle_toggle_show_left_newer))
            .on_action(cx.listener(Self::handle_toggle_show_right_newer))
            .on_action(cx.listener(Self::handle_toggle_show_orphans))
            .on_action(cx.listener(Self::handle_toggle_show_left_only))
            .on_action(cx.listener(Self::handle_toggle_show_right_only))
            .on_action(cx.listener(Self::handle_toggle_show_hidden))
            .on_action(cx.listener(Self::handle_show_all))
            .on_action(cx.listener(Self::handle_expand_dir))
            .on_action(cx.listener(Self::handle_collapse_dir))
            .on_action(cx.listener(Self::handle_expand_all))
            .on_action(cx.listener(Self::handle_collapse_all))
            // Menu-dispatched actions that need view context.
            .on_action(cx.listener(Self::handle_reload_compare))
            .on_action(cx.listener(Self::handle_stop_compare))
            // File/dir diff actions.
            .on_action(cx.listener(Self::handle_open_file_diff))
            .on_action(cx.listener(Self::handle_open_dir_diff))
            .on_action(cx.listener(Self::handle_open_merge))
            // Clipboard actions (Edit menu and row context menu).
            .on_action(cx.listener(Self::handle_copy_path_left))
            .on_action(cx.listener(Self::handle_copy_path_right))
            .on_action(cx.listener(Self::handle_select_all_entries))
    }
}

impl FolderCompareView {
    /// Render the header bar: the up-one-level control, the status
    /// legend trigger, and the navigation breadcrumb.
    ///
    /// The compared paths themselves live in the per-pane path bars, so
    /// this header only carries the pair-level controls.
    fn render_header(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (at_root, crumbs, root_label) = {
            let state = self.state.read(cx);
            let crumbs: Vec<(SharedString, usize)> = state
                .nav_steps()
                .iter()
                .enumerate()
                .map(|(i, step)| (step.label.clone(), i + 1))
                .collect();
            (state.nav_steps().is_empty(), crumbs, state.title().clone())
        };
        let theme = cx.theme();
        let state_entity = self.state.clone();

        // Up and the legend act on the pair as a whole; the window title
        // already names the product, so nothing competes with them.
        let path_row = h_flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .bg(theme.muted)
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("up_btn")
                    .icon(IconName::ArrowUpToLine)
                    .ghost()
                    .small()
                    .disabled(at_root)
                    .tooltip("Up one level")
                    .accessibility_label("Up one level")
                    // Update the state directly rather than dispatching
                    // `LeaveDir`: a mouse click on the header does not move
                    // keyboard focus to the list, and the action is owned by
                    // the (possibly unfocused) view.
                    .on_click({
                        let state = state_entity.clone();
                        move |_, _, cx| {
                            state.update(cx, |state, cx| {
                                state.navigate_up(cx);
                            });
                        }
                    }),
            )
            .child(div().flex_1())
            // The legend explains every status marker; it belongs to this
            // view (the toolbar is shared with the text-diff tabs), so the
            // trigger sits at the trailing edge of the header.
            .child(
                Popover::new("status-legend")
                    .anchor(Anchor::TopRight)
                    .arrow(true)
                    .trigger(
                        Button::new("legend_btn")
                            .icon(IconName::CircleQuestionMark)
                            .ghost()
                            .small()
                            .tooltip("Status legend")
                            .accessibility_label("Status legend"),
                    )
                    .child(status_legend(theme)),
            );

        // The breadcrumb appears only once the pair has descended into a
        // subfolder: the root crumb re-roots the view, later crumbs step
        // back partway. The current (last) crumb is not clickable.
        let depth = crumbs.len();
        let breadcrumb = (!crumbs.is_empty()).then(|| {
            let mut trail = Breadcrumb::new().child({
                let root_state = state_entity.clone();
                BreadcrumbItem::new(root_label.clone()).on_click(
                    move |_, _, cx| {
                        root_state.update(cx, |state, cx| {
                            state.navigate_to_depth(0, cx);
                        });
                    },
                )
            });
            for (i, (label, target)) in crumbs.into_iter().enumerate() {
                let crumb_state = state_entity.clone();
                let is_current = i + 1 == depth;
                trail = trail.child(
                    BreadcrumbItem::new(label).disabled(is_current).on_click(
                        move |_, _, cx| {
                            crumb_state.update(cx, |state, cx| {
                                state.navigate_to_depth(target, cx);
                            });
                        },
                    ),
                );
            }
            v_flex().px_3().py_1().child(trail)
        });

        v_flex().child(path_row).children(breadcrumb)
    }

    /// Render the main content area: the base-dir bar above the single
    /// striped comparison table.
    fn render_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (left_path, right_path) = self.ensure_path_inputs(window, cx);
        // Keep the path fields showing the compared endpoints unless the
        // user is mid-edit in one of them.
        self.sync_path_input(&left_path, Side::Left, window, cx);
        self.sync_path_input(&right_path, Side::Right, window, cx);

        let table_state = self.ensure_table_state(window, cx);
        // Mirror the state's selection into the table so keyboard walking
        // (which changes `AppState` directly) highlights the right row.
        // `set_selected_row` echoes a `SelectRow` event; `select_row` is
        // idempotent, so the echo settles after one round-trip.
        let selected = self.state.read(cx).selected_index();
        if selected < self.state.read(cx).entry_count()
            && table_state.read(cx).selected_row() != Some(selected)
        {
            table_state.update(cx, |table, cx| {
                table.set_selected_row(selected, cx);
            });
        }

        let focus_handle = self.focus_handle(cx);
        let theme = cx.theme().clone();
        let list_focused = focus_handle.is_focused(window);

        div()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(if list_focused {
                theme.ring
            } else {
                theme.border
            })
            .bg(theme.background)
            .child(crate::folder_table::render_folder_table(
                &self.state,
                &table_state,
                &left_path,
                &right_path,
                window.rem_size(),
                cx,
            ))
    }

    /// Create the comparison-table state on first use, wiring its events
    /// to [`AppState`] and refreshing it whenever the state changes.
    fn ensure_table_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TableState<FolderTableDelegate>> {
        if self.table_state.is_none() {
            let state = self.state.clone();
            let table_state = cx.new(|cx| {
                TableState::new(
                    FolderTableDelegate::new(state, window.rem_size()),
                    window,
                    cx,
                )
                .row_selectable(true)
                .col_selectable(false)
                .cell_selectable(false)
                .sortable(false)
                .col_resizable(false)
                .col_movable(false)
                .loop_selection(false)
            });
            self._table_subscription =
                Some(cx.subscribe(&table_state, |this, _, event, cx| {
                    match event {
                        TableEvent::SelectRow(row_ix) => {
                            this.state.update(cx, |state, cx| {
                                state.select_row(*row_ix, cx);
                            });
                        }
                        TableEvent::DoubleClickedRow(row_ix) => {
                            this.handle_row_double_click(*row_ix, cx);
                        }
                        TableEvent::RightClickedRow(Some(row_ix)) => {
                            this.state.update(cx, |state, cx| {
                                state.select_row(*row_ix, cx);
                            });
                        }
                        _ => {}
                    }
                }));
            self._state_subscription =
                Some(cx.observe(&self.state, |this, _, cx| {
                    if let Some(table) = this.table_state.as_ref() {
                        table.update(cx, |table, cx| {
                            table.refresh(cx);
                        });
                    }
                }));
            self.table_state = Some(table_state.clone());
        }
        self.table_state.clone().expect("created above")
    }

    /// Double-click on a row: directories expand or collapse in place;
    /// files open their text diff. The nested directory comparison is
    /// reached with Enter or the row menu's `Open`.
    fn handle_row_double_click(&mut self, row_ix: usize, cx: &mut App) {
        let is_dir = self.state.read(cx).entry_at(row_ix).is_some_and(|e| {
            e.left.as_ref().is_some_and(|l| l.is_dir)
                || e.right.as_ref().is_some_and(|r| r.is_dir)
        });
        if is_dir {
            let path = self
                .state
                .read(cx)
                .row_at(row_ix)
                .map(|row| row.path().to_string());
            if let Some(path) = path {
                self.state.update(cx, |state, cx| {
                    state.select_row(row_ix, cx);
                    state.toggle_expanded(&path, cx);
                });
            }
            return;
        }
        let action = self.state.update(cx, |state, cx| {
            state.select_row(row_ix, cx);
            let (left, right) = state.selected_endpoints()?;
            Some(OpenFileDiff {
                left_path: left,
                right_path: right,
            })
        });
        if let Some(action) = action {
            cx.dispatch_action(&action);
        }
    }

    /// Create the two path-field states on first use and subscribe their
    /// Enter key to "compare now" for the respective side.
    fn ensure_path_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Entity<InputState>) {
        if self.left_path_input.is_none() {
            let left = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Left path")
            });
            let right = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Right path")
            });
            for (side, input) in [(Side::Left, &left), (Side::Right, &right)] {
                let state = self.state.clone();
                let sub = cx.subscribe(input, {
                    let input = input.clone();
                    move |_, _, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            let value = input.read(cx).value().to_string();
                            state.update(cx, |state, cx| {
                                state.set_side_path(side, &value, cx);
                            });
                        }
                    }
                });
                self._path_subscriptions.push(sub);
            }
            self.left_path_input = Some(left);
            self.right_path_input = Some(right);
        }
        (
            self.left_path_input.clone().expect("created above"),
            self.right_path_input.clone().expect("created above"),
        )
    }

    /// Refresh one path field from the state's endpoint when it is not
    /// focused, so navigation updates the bar without fighting an edit.
    fn sync_path_input(
        &self,
        input: &Entity<InputState>,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = match side {
            Side::Left => self.state.read(cx).left().display(),
            Side::Right => self.state.read(cx).right().display(),
        };
        if input.read(cx).value() == current {
            return;
        }
        if input.read(cx).focus_handle(cx).is_focused(window) {
            return;
        }
        input.update(cx, |input, cx| {
            input.set_value(current, window, cx);
        });
    }

    /// Render the status bar at the bottom.
    ///
    /// Left region: summary counts over the visible rows, so they stay
    /// honest while a display filter is active. Right region: what is
    /// happening now — a spinner with the in-flight label, the error in
    /// danger color, the last transfer outcome, or the selection position
    /// within the visible list.
    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let theme = cx.theme();

        let mut bar = StatusBar::new();

        if state.comparison().is_some() {
            let summary = state.visible_summary();
            bar = bar.left(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(status_count("Dirs", summary.dirs, theme))
                    .child(status_count("Files", summary.files, theme))
                    .child(status_count("Same", summary.same, theme))
                    .child(status_count("Diff", summary.different, theme))
                    .child(status_count("Orphans", summary.orphans, theme)),
            );
        }

        let visible = state.entry_count();
        let status = if state.is_loading() {
            let label = state.busy_label().unwrap_or("Loading comparison…");
            h_flex()
                .items_center()
                .gap_1p5()
                .child(Spinner::new().xsmall())
                .child(label.to_string())
                .into_any_element()
        } else if let Some(err) = state.error() {
            div()
                .text_color(theme.danger)
                .child(err.to_string())
                .into_any_element()
        } else if let Some(notice) = state.notice() {
            div()
                .text_color(theme.muted_foreground)
                .child(notice.to_string())
                .into_any_element()
        } else if state.comparison().is_some() {
            if visible == 0 {
                div().child("No entries").into_any_element()
            } else {
                div()
                    .child(format!(
                        "{} of {}",
                        state.selected_index() + 1,
                        visible
                    ))
                    .into_any_element()
            }
        } else {
            div().child("Ready").into_any_element()
        };

        bar.right(status)
    }
}

/// A neutral count in the status bar: muted label, emphasized number.
pub(crate) fn status_count(
    label: &'static str,
    count: usize,
    theme: &Theme,
) -> impl IntoElement {
    h_flex()
        .items_center()
        .gap_1()
        .child(div().child(label))
        .child(div().text_color(theme.foreground).child(count.to_string()))
}

// ---------------------------------------------------------------------------
// Status legend
// ---------------------------------------------------------------------------

/// Status lane: colored dot plus the color-independent glyph, used by
/// the legend popover.
fn status_lane() -> Div {
    div().w_16().flex_shrink_0().flex().items_center().gap_1()
}

/// Semantic color role for a directory entry status.
///
/// Statuses map onto a small set of semantic roles instead of a fixed RGB
/// palette, so entry colors follow the active theme (light, dark, and
/// custom). The glyph from [`status_indicator`] remains as a secondary,
/// color-independent cue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusRole {
    /// Entry matches on both sides.
    Equal,
    /// Entry differs or cannot be reconciled.
    Danger,
    /// Entry exists on only one side.
    Info,
}

impl StatusRole {
    /// Resolve this role to a color from the active theme.
    ///
    /// Equal entries stay muted rather than turning green: the TUI and the
    /// CLI render them in the neutral foreground color, and the folder
    /// table's status lane follows that role, so the legend has to agree.
    fn color(self, theme: &Theme) -> Hsla {
        match self {
            Self::Equal => theme.muted_foreground,
            Self::Danger => theme.danger,
            Self::Info => theme.info,
        }
    }
}

/// Map an entry status to its semantic color role.
///
/// Delegates to the lib's [`StatusColor`] so the GUI and the other frontends
/// agree on which statuses are equal, different, or orphaned.
fn status_role(status: &DirEntryStatus) -> StatusRole {
    match status.symbol().1 {
        StatusColor::Equal => StatusRole::Equal,
        StatusColor::Different => StatusRole::Danger,
        StatusColor::Orphan => StatusRole::Info,
    }
}

/// Get the status indicator character for an entry.
fn status_indicator(status: &DirEntryStatus) -> &'static str {
    status.symbol().0
}

/// Compact display for an RFC 3339 modification timestamp.
///
/// Renders `2026-10-27T21:50:51+01:00` as `2026-10-27 21:50:51`; the
/// offset carries no comparison signal and is dropped. Seconds are kept
/// because a same-minute modification difference is exactly what the
/// comparison reports. Anything shorter than a timestamp is passed
/// through.
pub(crate) fn format_modified(modified: &str) -> String {
    if modified.len() >= 19
        && modified.is_char_boundary(10)
        && modified.is_char_boundary(19)
    {
        format!("{} {}", &modified[..10], &modified[11..19])
    } else {
        modified.to_string()
    }
}

/// Legend rows for the status markers, in status sort order.
///
/// Every single-bit [`DirEntryStatus`] the table can show appears here, so
/// the dot and glyph are never a color-only or cryptic-symbol-only cue.
/// Aggregated multi-bit statuses resolve to the `!` marker.
const STATUS_LEGEND: [(DirEntryStatus, &str, &str); 7] = [
    (DirEntryStatus::Same, "Same", "Identical node on both sides"),
    (DirEntryStatus::Equal, "Equal", "Equal size and content"),
    (
        DirEntryStatus::LeftNewer,
        "Left newer",
        "Content differs, left side is newer",
    ),
    (
        DirEntryStatus::RightNewer,
        "Right newer",
        "Content differs, right side is newer",
    ),
    (
        DirEntryStatus::LeftOrphan,
        "Left orphan",
        "Exists only on the left side",
    ),
    (
        DirEntryStatus::RightOrphan,
        "Right orphan",
        "Exists only on the right side",
    ),
    (
        DirEntryStatus::Unresolvable,
        "Unresolvable",
        "A link whose final target cannot be resolved",
    ),
];

/// Popover content documenting every status marker the table renders.
fn status_legend(theme: &Theme) -> impl IntoElement {
    v_flex()
        .gap_2()
        .text_sm()
        .child(div().font_weight(FontWeight(600.)).child("Status legend"))
        .child(v_flex().gap_1().children(STATUS_LEGEND.iter().map(
            |(status, label, description)| {
                let color = status_role(status).color(theme);
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        status_lane()
                            .child(
                                div()
                                    .size_2()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(color),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight(700.))
                                    .text_color(color)
                                    .child(status_indicator(status)),
                            ),
                    )
                    .child(
                        v_flex().child(div().child(*label)).child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(*description),
                        ),
                    )
            },
        )))
}

// ---------------------------------------------------------------------------
// Transfer confirmation
// ---------------------------------------------------------------------------

/// The action groups of the sync confirmation summary, in display
/// order: deletes, then copies, then moves, each pointing
/// right-to-left-last so the irreversible groups lead the summary and
/// the dominant left → right direction reads first per op.
///
/// Mirrors the TUI's `ACTION_ORDER` (issue #54): the grouped format is
/// the shared source of truth between the two frontends, duplicated
/// here because the TUI renderer produces ratatui `Line`s that GPUI
/// cannot consume.
const SYNC_ACTION_ORDER: [TransferAction; 6] = [
    TransferAction::DeleteRight,
    TransferAction::DeleteLeft,
    TransferAction::CopyRight,
    TransferAction::CopyLeft,
    TransferAction::MoveRight,
    TransferAction::MoveLeft,
];

/// One rendered row of the grouped sync-confirmation summary.
#[derive(Debug, PartialEq, Eq)]
struct SyncOpLine {
    /// Action whose group this row belongs to.
    action: TransferAction,
    /// `true` for the group's totals line, `false` for an item row.
    group_summary: bool,
    /// Domain key of the row: the action label for a group summary,
    /// the entry's relative path for an item row. Gives the dialog's
    /// rows stable, domain-derived element identity.
    key: String,
    /// Fully rendered row text.
    text: String,
}

/// Render the planned ops `items` into the grouped summary rows the
/// sync confirmation dialog lists.
///
/// The format mirrors the TUI's `change_summary` (issue #54): one
/// block per action that actually occurs, in [`SYNC_ACTION_ORDER`],
/// each opening with a totals line naming the op once (`copy left →
/// right: 2 files, 1 dir`), followed by that group's item rows in plan
/// order (path separator added for directories). The list is complete —
/// every planned item keeps its own row, nothing is collapsed — and
/// the delete groups lead, so the irreversible deletions are always
/// the first rows the user reviews.
fn sync_op_summary_lines(items: &[TransferItem]) -> Vec<SyncOpLine> {
    let mut lines = Vec::new();
    for &action in &SYNC_ACTION_ORDER {
        let group: Vec<&TransferItem> =
            items.iter().filter(|item| item.action == action).collect();
        if group.is_empty() {
            continue;
        }
        let files = group.iter().filter(|item| !item.is_dir).count();
        lines.push(SyncOpLine {
            action,
            group_summary: true,
            key: action.label().to_string(),
            text: format!(
                "{}: {}",
                action.label(),
                count_totals(files, group.len() - files)
            ),
        });
        lines.extend(group.into_iter().map(|item| SyncOpLine {
            action,
            group_summary: false,
            key: item.rel_path.clone(),
            text: if item.is_dir {
                format!("{}{}", item.rel_path, std::path::MAIN_SEPARATOR)
            } else {
                item.rel_path.clone()
            },
        }));
    }
    lines
}

/// Format `N files, M dirs` totals, omitting the zero parts.
fn count_totals(files: usize, dirs: usize) -> String {
    let plural = |count: usize, noun: &str| {
        format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
    };
    let mut parts = Vec::new();
    if files > 0 {
        parts.push(plural(files, "file"));
    }
    if dirs > 0 {
        parts.push(plural(dirs, "dir"));
    }
    parts.join(", ")
}

/// Color for a group summary line: the danger role marks the
/// irreversible delete groups, matching the TUI's action styling.
fn sync_group_color(action: TransferAction, theme: &Theme) -> Hsla {
    match action {
        TransferAction::DeleteLeft | TransferAction::DeleteRight => {
            theme.danger
        }
        _ => theme.success_foreground,
    }
}

/// Run the transfer `action` on the selected entry of `state`.
///
/// Orphans transfer immediately; operations that overwrite an existing
/// entry or delete content first ask for confirmation in an alert
/// dialog, per the spec's overwrite rule. Shared by the view's action
/// handlers and the toolbar's Ops group.
pub(crate) fn run_transfer_action(
    state: Entity<AppState>,
    action: TransferAction,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(plan) = state.read(cx).transfer_plan(action) else {
        state.update(cx, |state, cx| {
            state.explain_blocked_transfer(cx);
        });
        return;
    };
    if !plan.confirm {
        state.update(cx, |state, cx| state.run_transfer(plan, cx));
        return;
    }
    let name = plan.item.name.clone();
    let verb = match action {
        TransferAction::DeleteLeft | TransferAction::DeleteRight => "delete",
        TransferAction::MoveLeft | TransferAction::MoveRight => "move",
        _ => "copy",
    };
    let side = match action {
        TransferAction::CopyLeft
        | TransferAction::MoveLeft
        | TransferAction::DeleteLeft => "left",
        _ => "right",
    };
    let (title, description, ok_text, danger) = match verb {
        "delete" => (
            format!("Delete from the {side}?"),
            format!(
                "\"{name}\" is removed from the {side} side. This cannot be \
                 undone."
            ),
            "Delete",
            true,
        ),
        "move" => (
            format!("Move to the {side}?"),
            if plan.confirm {
                format!(
                    "\"{name}\" already exists on the {side} side and will \
                     be replaced. The source copy is removed."
                )
            } else {
                format!(
                    "\"{name}\" is moved to the {side} side; the source copy \
                     is removed."
                )
            },
            "Move",
            false,
        ),
        _ => (
            format!("Overwrite on the {side}?"),
            format!(
                "\"{name}\" already exists on the {side} side and will be \
                 replaced."
            ),
            "Replace",
            false,
        ),
    };
    window.open_alert_dialog(cx, move |alert, _, _| {
        // Clone per builder call: the builder is an `Fn` closure
        // that may run on every layer rebuild.
        let state = state.clone();
        let plan = plan.clone();
        let mut alert = alert
            .confirm()
            .title(title.clone())
            .description(description.clone())
            .ok_text(ok_text);
        if danger {
            alert = alert.ok_variant(ButtonVariant::Danger);
        }
        alert.on_ok(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.run_transfer(plan.clone(), cx);
            });
            true
        })
    });
}

/// Run the delete-from-both-sides command on the selected entry of
/// `state`.
///
/// Deletes always confirm; both side items then execute in one batched
/// transfer so a failure on either side surfaces through the same busy
/// and notice flow as a single-side delete. Shared by the view's action
/// handler and the row context menu.
pub(crate) fn run_delete_both_action(
    state: Entity<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    let name = state
        .read(cx)
        .delete_both_items()
        .and_then(|mut items| items.pop())
        .map(|item| item.name);
    let Some(name) = name else {
        state.update(cx, |state, cx| {
            state.explain_blocked_transfer(cx);
        });
        return;
    };
    window.open_alert_dialog(cx, move |alert, _, _| {
        // Clone per builder call: the builder is an `Fn` closure
        // that may run on every layer rebuild.
        let state = state.clone();
        alert
            .confirm()
            .title("Delete from both sides?")
            .description(format!(
                "\"{name}\" is removed from both sides. This cannot be \
                 undone."
            ))
            .ok_text("Delete")
            .ok_variant(ButtonVariant::Danger)
            .on_ok(move |_, _, cx| {
                state.update(cx, |state, cx| {
                    state.run_delete_both(cx);
                });
                true
            })
    });
}

// ---------------------------------------------------------------------------
// Filter editor dialog
// ---------------------------------------------------------------------------

/// Body of the full filter editor dialog. A `Render` entity so the rule
/// list repaints as rules are added or removed.
///
/// Each rule is one glob token; a `!` prefix marks an exclude rule. The
/// draft is pushed into the session settings on Apply, where it joins
/// the quick toolbar pattern for the displayed rows.
struct FilterEditorBody {
    state: Entity<AppState>,
    /// Draft rules, in list order.
    rules: Vec<String>,
    /// Pattern input for the next rule.
    pattern_input: Entity<InputState>,
}

impl FilterEditorBody {
    fn new(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rules = state.read(cx).filter_rules().to_vec();
        Self {
            state,
            rules,
            pattern_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Glob pattern, e.g. *.rs or vendor/*")
            }),
        }
    }

    /// Add the input's value as an include or exclude rule and clear
    /// the input. Duplicate tokens are ignored.
    fn add_rule(
        &mut self,
        exclude: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = self.pattern_input.read(cx).value().trim().to_string();
        if value.is_empty() {
            return;
        }
        let token = if value.starts_with('!') || !exclude {
            value
        } else {
            format!("!{value}")
        };
        if !self.rules.contains(&token) {
            self.rules.push(token);
        }
        self.pattern_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    /// Drop the rule at `index` from the draft.
    fn remove_rule(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.rules.len() {
            self.rules.remove(index);
            cx.notify();
        }
    }

    /// Push the drafted rules into the session and re-apply the filter.
    fn apply(&self, cx: &mut App) {
        let rules = self.rules.clone();
        self.state
            .update(cx, |state, cx| state.set_filter_rules(rules, cx));
    }
}

impl Render for FilterEditorBody {
    fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let rules_row = |(ix, rule): (usize, String)| {
            let (kind, pattern) = match rule.strip_prefix('!') {
                Some(pattern) => ("exclude", pattern.to_string()),
                None => ("include", rule.clone()),
            };
            h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(rems(3.5))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(kind),
                )
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(pattern),
                )
                .child(
                    Button::new(("filter_rule_remove", ix))
                        .icon(IconName::X)
                        .ghost()
                        .xsmall()
                        .tooltip("Remove rule")
                        .accessibility_label(format!("Remove rule {rule}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_rule(ix, cx);
                        })),
                )
        };
        let list = if self.rules.is_empty() {
            div()
                .w_full()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(
                    "No rules yet. Add include patterns to narrow the rows \
                     and exclude patterns (or the ! prefix) to hide them.",
                )
        } else {
            v_flex().w_full().gap_1().children(
                self.rules.clone().into_iter().enumerate().map(rules_row),
            )
        };
        v_flex()
            .w_full()
            .gap_3()
            .child(list)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        Input::new(&self.pattern_input)
                            .small()
                            .flex_1()
                            .text_color(theme.foreground),
                    )
                    .child(
                        Button::new("filter_rule_add_include")
                            .label("Add include")
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_rule(false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("filter_rule_add_exclude")
                            .label("Add exclude")
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_rule(true, window, cx);
                            })),
                    ),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("filter_editor_apply")
                        .label("Apply")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.apply(cx);
                        })),
                ),
            )
    }
}

/// Open the full filter editor for a folder compare session.
pub(crate) fn open_filter_editor_dialog(
    state: Entity<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    let body = cx.new(|cx| FilterEditorBody::new(state, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        // `Dialog::w` takes `Pixels`, so resolve the rem width against
        // the current rem size; the builder re-runs on every layer
        // rebuild, so the dialog follows zoom changes.
        dialog
            .title("Filter rules")
            .w(rems(30.).to_pixels(window.rem_size()))
            .child(body.clone())
    });
}

// ---------------------------------------------------------------------------
// Session rules dialog
// ---------------------------------------------------------------------------

/// Body of the folder session's rules dialog. A `Render` entity so the
/// checkboxes repaint as they are toggled.
struct FolderRulesBody {
    state: Entity<AppState>,
    compare_files: bool,
    compare_structure: bool,
    ignore_whitespace: bool,
    skip_blank_lines: bool,
    skip_comments: bool,
    /// Drafted copy checkbox states, seeded with the resolved values.
    copy_preserve_links: bool,
    copy_preserve_mode: bool,
    copy_preserve_timestamps: bool,
    /// The resolved copy options when the dialog opened: a copy checkbox
    /// whose draft differs from them on Apply records an explicit
    /// per-session override; an untouched one keeps inheriting.
    copy_resolved: CopyOptions,
    /// Drafted "follow symbolic links" comparison option, seeded with
    /// the resolved value. Only written into
    /// `SessionSettings::follow_links` on Apply once it differs from
    /// that, so an untouched dialog keeps inheriting the global
    /// default.
    follow_links: bool,
    follow_links_resolved: bool,
    name_filter: Entity<InputState>,
    colors: ColorFields,
    /// A validation problem to show above the Apply button, if any.
    error: Option<String>,
}

impl FolderRulesBody {
    fn new(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = state.read(cx).settings().clone();
        // The checkboxes show the effective copy options (session
        // override, else the global defaults from the shared
        // `config.toml`), so the user sees what a transfer will do.
        let copy_resolved = state.read(cx).resolved_copy_options();
        let follow_links_resolved = state.read(cx).resolved_follow_links();
        Self {
            compare_files: settings.compare_files,
            compare_structure: settings.compare_structure,
            ignore_whitespace: settings.ignore_whitespace,
            skip_blank_lines: settings.skip_blank_lines,
            skip_comments: settings.skip_comments,
            copy_preserve_links: copy_resolved.preserve_links,
            copy_preserve_mode: copy_resolved.preserve_mode,
            copy_preserve_timestamps: copy_resolved.preserve_timestamps,
            copy_resolved,
            follow_links: follow_links_resolved,
            follow_links_resolved,
            name_filter: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Name filters (comma-separated globs)")
                    .default_value(settings.name_filter.join(", "))
            }),
            colors: ColorFields::new(&settings.color_overrides, window, cx),
            error: None,
            state,
        }
    }

    /// Push the drafted rules into the session and re-compare.
    fn apply(&mut self, cx: &mut Context<Self>) {
        let colors = match self.colors.collect(cx) {
            Ok(colors) => colors,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let mut settings = self.state.read(cx).settings().clone();
        settings.compare_files = self.compare_files;
        settings.compare_structure = self.compare_structure;
        settings.ignore_whitespace = self.ignore_whitespace;
        settings.skip_blank_lines = self.skip_blank_lines;
        settings.skip_comments = self.skip_comments;
        // A moved copy checkbox records an explicit override; an
        // untouched one keeps whatever the session stored (typically
        // `None`, i.e. follow the global defaults).
        if self.copy_preserve_links != self.copy_resolved.preserve_links {
            settings.copy_preserve_links = Some(self.copy_preserve_links);
        }
        if self.copy_preserve_mode != self.copy_resolved.preserve_mode {
            settings.copy_preserve_mode = Some(self.copy_preserve_mode);
        }
        if self.copy_preserve_timestamps
            != self.copy_resolved.preserve_timestamps
        {
            settings.copy_preserve_timestamps =
                Some(self.copy_preserve_timestamps);
        }
        // Likewise, a moved "follow links" checkbox records an
        // explicit override; an untouched one keeps inheriting the
        // global default.
        if self.follow_links != self.follow_links_resolved {
            settings.follow_links = Some(self.follow_links);
        }
        settings.color_overrides = colors;
        settings.name_filter = self
            .name_filter
            .read(cx)
            .value()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.error = None;
        self.state
            .update(cx, |state, cx| state.update_settings(settings, cx));
    }
}

impl Render for FolderRulesBody {
    fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let row = |label: &'static str,
                   checked: bool,
                   handler: fn(&mut Self, bool)| {
            Checkbox::new(label)
                .label(label)
                .checked(checked)
                .on_change(cx.listener(move |this, checked, _, cx| {
                    handler(this, *checked);
                    cx.notify();
                }))
        };
        let theme = cx.theme();
        v_flex()
            .w_full()
            .gap_2()
            .child(row(
                "Compare file contents",
                self.compare_files,
                |this, v| this.compare_files = v,
            ))
            .child(row(
                "Compare directory structure",
                self.compare_structure,
                |this, v| this.compare_structure = v,
            ))
            .child(row(
                "Follow symbolic links",
                self.follow_links,
                |this, v| this.follow_links = v,
            ))
            .child(row(
                "Ignore whitespace",
                self.ignore_whitespace,
                |this, v| this.ignore_whitespace = v,
            ))
            .child(row(
                "Skip blank lines",
                self.skip_blank_lines,
                |this, v| this.skip_blank_lines = v,
            ))
            .child(row("Skip comment lines", self.skip_comments, |this, v| {
                this.skip_comments = v
            }))
            .child(Input::new(&self.name_filter).small())
            .child(div().w_full().h_px().bg(theme.border))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.muted_foreground)
                    .child("Copy"),
            )
            .child(row(
                "Preserve symbolic and hard links",
                self.copy_preserve_links,
                |this, v| this.copy_preserve_links = v,
            ))
            .child(row(
                "Preserve permissions and attributes",
                self.copy_preserve_mode,
                |this, v| this.copy_preserve_mode = v,
            ))
            .child(row(
                "Preserve timestamps",
                self.copy_preserve_timestamps,
                |this, v| this.copy_preserve_timestamps = v,
            ))
            .child(div().w_full().h_px().bg(theme.border))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(theme.muted_foreground)
                    .child("Colors"),
            )
            .child(self.colors.render())
            .when_some(self.error.clone(), |this, err| {
                this.child(div().text_sm().text_color(theme.danger).child(err))
            })
            .child(
                h_flex().justify_end().child(
                    Button::new("folder_rules_apply")
                        .label("Apply")
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.apply(cx);
                        })),
                ),
            )
    }
}

/// Open the rules dialog for a folder compare session.
pub(crate) fn open_folder_rules_dialog(
    state: Entity<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    let body = cx.new(|cx| FolderRulesBody::new(state, window, cx));
    window.open_dialog(cx, move |dialog, window, _| {
        // `Dialog::w` takes `Pixels`, so resolve the rem width against
        // the current rem size; the builder re-runs on every layer
        // rebuild, so the dialog follows zoom changes.
        dialog
            .title("Session rules")
            .w(rems(28.75).to_pixels(window.rem_size()))
            .child(body.clone())
    });
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{DirEntry, EntryInfo};
    use gpui::{ElementId, TestAppContext};

    use super::*;
    use crate::{session_manager::SavedSessionStore, state::SortKey};

    fn entry_info(path: &str, is_dir: bool) -> EntryInfo {
        EntryInfo {
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            path: path.to_string(),
            size: 1,
            modified: String::new(),
            is_dir,
            is_symlink: false,
            hash: None,
        }
    }

    fn entry_info_sized(path: &str, size: u64) -> EntryInfo {
        EntryInfo {
            size,
            ..entry_info(path, false)
        }
    }

    fn entry(
        name: &str,
        left: Option<EntryInfo>,
        right: Option<EntryInfo>,
    ) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            status: DirEntryStatus::DIFFERENT,
            left,
            right,
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    #[test]
    fn status_role_maps_every_status() {
        assert_eq!(status_role(&DirEntryStatus::Same), StatusRole::Equal);
        assert_eq!(status_role(&DirEntryStatus::Equal), StatusRole::Equal);
        assert_eq!(
            status_role(&DirEntryStatus::LeftNewer),
            StatusRole::Danger
        );
        assert_eq!(
            status_role(&DirEntryStatus::RightNewer),
            StatusRole::Danger
        );
        assert_eq!(
            status_role(&DirEntryStatus::DIFFERENT),
            StatusRole::Danger
        );
        assert_eq!(status_role(&DirEntryStatus::LeftOrphan), StatusRole::Info);
        assert_eq!(
            status_role(&DirEntryStatus::RightOrphan),
            StatusRole::Info
        );
        // An aggregated directory bitmap is a difference, not an orphan.
        assert_eq!(
            status_role(&(DirEntryStatus::Equal | DirEntryStatus::LeftOrphan)),
            StatusRole::Danger
        );
    }

    #[test]
    fn format_modified_keeps_date_and_time() {
        assert_eq!(
            format_modified("2026-10-27T21:50:51+01:00"),
            "2026-10-27 21:50:51"
        );
        // Values that are not full timestamps pass through unchanged.
        assert_eq!(format_modified(""), "");
        assert_eq!(format_modified("unknown"), "unknown");
    }

    #[test]
    fn status_legend_documents_every_status() {
        let all = [
            DirEntryStatus::Same,
            DirEntryStatus::Equal,
            DirEntryStatus::LeftNewer,
            DirEntryStatus::RightNewer,
            DirEntryStatus::LeftOrphan,
            DirEntryStatus::RightOrphan,
            DirEntryStatus::Unresolvable,
        ];
        for status in all {
            assert!(
                STATUS_LEGEND.iter().any(|(s, ..)| *s == status),
                "legend is missing a row for {status:?}"
            );
        }
        assert_eq!(
            STATUS_LEGEND.len(),
            all.len(),
            "legend has a duplicate or stale row"
        );
    }

    // Sync confirmation summary tests, ported from the TUI's
    // `summary.rs` (issues #48 and #54): both frontends share the
    // grouped format, so both enforce the same guarantees.

    fn sync_item(
        action: TransferAction,
        name: &str,
        is_dir: bool,
    ) -> TransferItem {
        TransferItem::new(action, name.into(), is_dir, format!("dir/{name}"))
    }

    #[test]
    fn empty_plan_renders_nothing() {
        assert!(sync_op_summary_lines(&[]).is_empty());
    }

    #[test]
    fn totals_group_by_action_with_file_and_dir_counts() {
        let items = vec![
            sync_item(TransferAction::CopyRight, "a.txt", false),
            sync_item(TransferAction::CopyRight, "b.txt", false),
            sync_item(TransferAction::CopyRight, "sub", true),
            sync_item(TransferAction::DeleteLeft, "gone.txt", false),
        ];
        let lines = sync_op_summary_lines(&items);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        // The delete group leads: its summary line, then its item row;
        // then the copy group's summary and its rows in plan order.
        assert_eq!(texts[0], "delete left: 1 file");
        assert_eq!(texts[1], "dir/gone.txt");
        assert_eq!(texts[2], "copy left → right: 2 files, 1 dir");
        assert_eq!(texts[3], "dir/a.txt");
        assert_eq!(texts[4], "dir/b.txt");
        assert_eq!(texts[5], format!("dir/sub{}", std::path::MAIN_SEPARATOR));
    }

    #[test]
    fn single_counts_are_singular() {
        let lines = sync_op_summary_lines(&[sync_item(
            TransferAction::MoveRight,
            "a.txt",
            false,
        )]);
        assert_eq!(lines[0].text, "move left → right: 1 file");
    }

    #[test]
    fn all_item_rows_are_listed_never_collapsed() {
        // Regression guarantee shared with the TUI (issue #48): the
        // summary must never cap the item rows and collapse the tail
        // into a `+N more` line. Every planned operation has to be
        // reviewable before approval.
        let item_count = 9;
        let items: Vec<TransferItem> = (0..item_count)
            .map(|i| {
                sync_item(
                    TransferAction::CopyRight,
                    &format!("f{i}.txt"),
                    false,
                )
            })
            .collect();
        let lines = sync_op_summary_lines(&items);
        // 1 group summary line + one row per item.
        assert_eq!(lines.len(), 1 + item_count);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert!(
            !texts.iter().any(|t| t.contains("more")),
            "item rows were collapsed: {texts:?}"
        );
        for i in 0..item_count {
            let path = format!("dir/f{i}.txt");
            assert!(
                texts.contains(&path.as_str()),
                "missing item row for {path}: {texts:?}"
            );
        }
    }

    #[test]
    fn delete_rows_lead_a_mirror_style_plan() {
        // In a mirror-style plan the copies come first and the deletes
        // last in plan order; the delete rows must still render before
        // all copy and move rows.
        let mut items: Vec<TransferItem> = (0..6)
            .map(|i| {
                sync_item(
                    TransferAction::CopyRight,
                    &format!("keep{i}.txt"),
                    false,
                )
            })
            .collect();
        items.push(sync_item(TransferAction::DeleteRight, "gone1.txt", false));
        items.push(sync_item(TransferAction::DeleteLeft, "gone2.txt", false));

        let lines = sync_op_summary_lines(&items);
        // 3 group blocks (delete right, delete left, copy) with one row
        // per item under their group, nothing collapsed.
        assert_eq!(lines.len(), 3 + 8);
        assert!(
            lines.iter().all(|l| !l.text.contains("more")),
            "item rows were collapsed"
        );

        let first_copy = lines
            .iter()
            .position(|l| l.text == "dir/keep0.txt")
            .expect("missing first copy row");
        let last_delete = lines
            .iter()
            .rposition(|l| l.text == "dir/gone2.txt")
            .expect("missing last delete row");
        assert!(
            last_delete < first_copy,
            "delete rows must lead the item rows"
        );
    }

    #[test]
    fn item_rows_do_not_repeat_the_action_label() {
        // The grouped format names the op and direction only in each
        // group's summary line; the item rows carry just the path.
        let items = vec![
            sync_item(TransferAction::CopyRight, "a.txt", false),
            sync_item(TransferAction::MoveLeft, "b.txt", false),
            sync_item(TransferAction::DeleteRight, "c.txt", true),
        ];
        let lines = sync_op_summary_lines(&items);
        let item_rows: Vec<&str> = lines
            .iter()
            .filter(|l| !l.group_summary)
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(item_rows.len(), 3);
        for row in &item_rows {
            let lower = row.to_lowercase();
            assert!(
                !lower.contains("copy")
                    && !lower.contains("move")
                    && !lower.contains("delete")
                    && !row.contains('\u{2192}'),
                "item row repeats the action label: {row:?}"
            );
        }
    }

    #[test]
    fn groups_list_deletes_then_copies_then_moves() {
        // Plan order is scrambled on purpose; the group order must be
        // deletes, copies, moves, right-to-left last within each op.
        let items = vec![
            sync_item(TransferAction::MoveRight, "m1.txt", false),
            sync_item(TransferAction::CopyLeft, "c2.txt", false),
            sync_item(TransferAction::DeleteRight, "d1.txt", false),
            sync_item(TransferAction::CopyRight, "c1.txt", false),
            sync_item(TransferAction::DeleteLeft, "d2.txt", false),
            sync_item(TransferAction::MoveLeft, "m2.txt", false),
        ];
        let lines = sync_op_summary_lines(&items);
        let summary_order = |needle: &str| {
            lines
                .iter()
                .position(|l| l.group_summary && l.text.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?}"))
        };
        let order = [
            summary_order("delete right"),
            summary_order("delete left"),
            summary_order("copy left → right"),
            summary_order("copy right → left"),
            summary_order("move left → right"),
            summary_order("move right → left"),
        ];
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "groups must be deletes, copies, moves"
        );
    }

    /// UI integration test: the header cell is a real control. Renders the
    /// production view in a headless window, clicks the left pane's
    /// "Size" header, and verifies the table reorders through `AppState`.
    #[gpui::test]
    fn clicking_a_column_header_sorts_the_table(cx: &mut TestAppContext) {
        use cocomo_lib::DirComparison;
        use gpui::{Bounds, WindowBounds, WindowOptions, test::TestWindowExt};

        cx.update(|cx| {
            gpui::init(cx);
            // The view reads the options global when it renders.
            cx.set_global(crate::options::AppOptions::default());
        });

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![
                    entry(
                        "bravo.txt",
                        Some(entry_info_sized("bravo.txt", 100)),
                        Some(entry_info_sized("bravo.txt", 100)),
                    ),
                    entry(
                        "alpha.txt",
                        Some(entry_info_sized("alpha.txt", 5000)),
                        Some(entry_info_sized("alpha.txt", 5000)),
                    ),
                ],
                counts: Default::default(),
                errors: Vec::new(),
            });
            state
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-ui-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));

        let (window, _view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        // Default order is by name; clicking the size header reorders by
        // size, putting the smaller entry first.
        let size_header =
            (ElementId::from("sort_header"), "Left:Size".to_string());
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(state.read(cx).entry_at(0).unwrap().name, "alpha.txt");
            window.click(size_header.clone(), cx);
        })
        .expect("failed to click the column header");

        cx.update(|cx| {
            let state = state.read(cx);
            assert_eq!(state.sort_key(), SortKey::SizeLeft);
            assert!(!state.is_sort_descending());
            assert_eq!(state.entry_at(0).unwrap().name, "bravo.txt");
        });

        // A second click on the active column reverses the direction.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(size_header, cx);
        })
        .expect("failed to click the column header again");

        cx.update(|cx| {
            let state = state.read(cx);
            assert_eq!(state.sort_key(), SortKey::SizeLeft);
            assert!(state.is_sort_descending());
            assert_eq!(state.entry_at(0).unwrap().name, "alpha.txt");
        });
    }

    /// UI integration test: the difference-walking and filter actions are
    /// wired to the view. Renders the production view, focuses it, then
    /// dispatches `NextDifference` and `ToggleShowSame` exactly as a
    /// shortcut or menu item would, and checks the state responds.
    #[gpui::test]
    fn difference_walking_and_filtering_dispatch_through_the_view(
        cx: &mut TestAppContext,
    ) {
        use cocomo_lib::{DirComparison, DirEntryStatus};
        use gpui::{Bounds, WindowBounds, WindowOptions, test::TestWindowExt};

        cx.update(|cx| {
            gpui::init(cx);
            // The view reads the options global when it renders.
            cx.set_global(crate::options::AppOptions::default());
        });

        let same = |name: &str| DirEntry {
            name: name.to_string(),
            status: DirEntryStatus::Same,
            left: Some(entry_info(name, false)),
            right: Some(entry_info(name, false)),
            center: None,
            sub_entries: None,
            name_conflict: false,
        };

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![
                    same("a.txt"),
                    entry(
                        "b.txt",
                        Some(entry_info("b.txt", false)),
                        Some(entry_info("b.txt", false)),
                    ),
                    same("c.txt"),
                ],
                counts: Default::default(),
                errors: Vec::new(),
            });
            state
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-ui-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));

        let (window, view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        // Focus the view so a dispatched action reaches its handlers, then
        // walk to the only difference (the identical rows are skipped).
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let focus = view.read(cx).focus_handle(cx);
            focus.focus(window, cx);
            window.dispatch_action(Box::new(NextDifference), cx);
        })
        .expect("failed to dispatch the next-difference action");

        cx.update(|cx| {
            assert_eq!(state.read(cx).selected_entry().unwrap().name, "b.txt");
        });

        // Toggling the Same filter through the action hides the identical
        // rows, leaving only the difference visible.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.dispatch_action(Box::new(ToggleShowSame), cx);
        })
        .expect("failed to dispatch the show-same filter action");

        cx.update(|cx| {
            let state = state.read(cx);
            assert!(
                !state
                    .filters()
                    .show_statuses
                    .intersects(DirEntryStatus::EQUAL)
            );
            assert_eq!(state.entry_count(), 1);
            assert_eq!(state.entry_at(0).unwrap().name, "b.txt");
        });
    }

    /// UI integration test: double-clicking an orphan row opens a text
    /// diff whose missing side is the mirrored endpoint (rendered as an
    /// empty file), not a second copy of the side that has the file.
    #[gpui::test]
    fn double_click_on_orphan_opens_diff_with_mirrored_missing_side(
        cx: &mut TestAppContext,
    ) {
        use cocomo_lib::{DirComparison, SessionType};
        use gpui::{Bounds, WindowBounds, WindowOptions, test::TestWindowExt};

        // Opening the diff resolves the endpoint pair over the tokio
        // bridge and the text session loads through it, so the test
        // needs a tokio runtime whose worker threads keep driving the
        // spawned tasks while the gpui executor is parked.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        {
            let _guard = rt.enter();
            crate::runtime::set_handle();
        }
        cx.update(|cx| {
            gpui::init(cx);
            // The view reads the options global when it renders.
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        cx.executor().allow_parking();

        let orphan =
            |name: &str, status: DirEntryStatus, left: bool| DirEntry {
                name: name.to_string(),
                status,
                left: left.then(|| entry_info(name, false)),
                right: (!left).then(|| entry_info(name, false)),
                center: None,
                sub_entries: None,
                name_conflict: false,
            };

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![
                    orphan("only-left.txt", DirEntryStatus::LeftOrphan, true),
                    orphan(
                        "only-right.txt",
                        DirEntryStatus::RightOrphan,
                        false,
                    ),
                ],
                counts: Default::default(),
                errors: Vec::new(),
            });
            state
        });
        let base = std::env::temp_dir().join("cocomo-ui-orphan-diff");
        let _ = std::fs::remove_dir_all(&base);
        let store = cx.new(|_| SavedSessionStore::new(base.join("sessions")));
        let manager = cx.new(|_| GuiSessionManager::new(store));

        let (window, view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        // Double-click the left-only orphan. The diff must open on the
        // mirrored right endpoint, exactly like Quick compare does.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // `App::dispatch_action` (used by the double-click) only
            // reaches the window that is active at the platform level.
            window.activate_window();
            let focus = view.read(cx).focus_handle(cx);
            focus.focus(window, cx);
        })
        .expect("failed to focus the test window");
        // The double-click runs outside the window update so the
        // view's app-level `dispatch_action` can re-enter the window.
        cx.update(|cx| {
            view.update(cx, |view, cx| view.handle_row_double_click(0, cx));
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let manager = manager.read(cx);
            assert_eq!(manager.len(), 1, "double-click must open one tab");
            let config = manager.active_config().expect("the text-diff tab");
            assert_eq!(config.session_type, SessionType::TextCompare);
            assert_eq!(
                config.left.path,
                std::path::Path::new("/left/only-left.txt")
            );
            assert_eq!(
                config.right.path,
                std::path::Path::new("/right/only-left.txt"),
                "the missing side must mirror the entry name onto the \
                 opposite root, not duplicate the left file",
            );
        });

        // Double-click the right-only orphan for the mirrored case.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
        })
        .expect("failed to render the test window");
        cx.update(|cx| {
            view.update(cx, |view, cx| view.handle_row_double_click(1, cx));
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let manager = manager.read(cx);
            assert_eq!(manager.len(), 2, "both rows must open their tab");
            let config = manager.active_config().expect("the text-diff tab");
            assert_eq!(config.session_type, SessionType::TextCompare);
            assert_eq!(
                config.left.path,
                std::path::Path::new("/left/only-right.txt")
            );
            assert_eq!(
                config.right.path,
                std::path::Path::new("/right/only-right.txt")
            );
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    /// UI integration test: the folder rules dialog round-trips the copy
    /// options. The checkboxes open at the resolved values, a moved
    /// checkbox stores an explicit per-session override on Apply, and an
    /// untouched one keeps inheriting the global defaults.
    #[gpui::test]
    fn rules_dialog_round_trips_the_copy_overrides(cx: &mut TestAppContext) {
        use gpui::{Bounds, WindowBounds, WindowOptions};

        // Apply re-runs the comparison over the tokio bridge, whose
        // completion wake lands on a tokio worker thread.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        {
            let _guard = rt.enter();
            crate::runtime::set_handle();
        }
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        cx.executor().allow_parking();

        // The re-run comparison touches the pair, so both sides exist.
        let base = std::env::temp_dir().join("cocomo-ui-rules-copy");
        let left = base.join("left");
        let right = base.join("right");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local(left),
                Endpoint::local(right),
                "rules-copy".into(),
                cx,
            )
        });
        let store = cx.new(|_| SavedSessionStore::new(std::env::temp_dir()));
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let (window, _view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        let body = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to build the rules body");

        // The dialog seeds its checkboxes with the same resolved values
        // the transfers use (session override, else the global defaults).
        let global = cocomo_lib::copy_defaults().unwrap_or_default();
        body.update(cx, |body, _| {
            assert_eq!(body.copy_preserve_links, global.preserve_links);
            assert_eq!(body.copy_preserve_mode, global.preserve_mode);
            assert_eq!(
                body.copy_preserve_timestamps,
                global.preserve_timestamps
            );
            // Move exactly one checkbox.
            body.copy_preserve_mode = !global.preserve_mode;
        });
        body.update(cx, |body, cx| body.apply(cx));
        cx.run_until_parked();

        cx.update(|cx| {
            let settings = state.read(cx).settings();
            assert_eq!(
                settings.copy_preserve_mode,
                Some(!global.preserve_mode),
                "the moved checkbox must store an explicit override"
            );
            assert_eq!(
                settings.copy_preserve_links, None,
                "an untouched checkbox must keep inheriting"
            );
            assert_eq!(settings.copy_preserve_timestamps, None);
            // The session config carries the override through a save.
            let config = state.read(cx).to_config("rules-copy".into());
            assert_eq!(
                config.settings.copy_preserve_mode,
                Some(!global.preserve_mode)
            );
        });

        // A freshly opened dialog shows the override as the effective
        // value, so the session visibly stopped following the global
        // default.
        let reopened = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to rebuild the rules body");
        reopened.update(cx, |body, _| {
            assert_eq!(body.copy_preserve_mode, !global.preserve_mode);
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The rules dialog shows the effective "follow symbolic links"
    /// value, stores an explicit override only once the checkbox moved,
    /// and shows the stored override when reopened.
    #[gpui::test]
    fn rules_dialog_round_trips_the_follow_links_override(
        cx: &mut TestAppContext,
    ) {
        use gpui::{Bounds, WindowBounds, WindowOptions};

        // Apply re-runs the comparison over the tokio bridge, whose
        // completion wake lands on a tokio worker thread.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        {
            let _guard = rt.enter();
            crate::runtime::set_handle();
        }
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        cx.executor().allow_parking();

        // The re-run comparison touches the pair, so both sides exist.
        let base = std::env::temp_dir().join("cocomo-ui-rules-follow");
        let left = base.join("left");
        let right = base.join("right");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local(left),
                Endpoint::local(right),
                "rules-follow".into(),
                cx,
            )
        });
        let store = cx.new(|_| SavedSessionStore::new(std::env::temp_dir()));
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let (window, _view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        let body = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to build the rules body");

        // The checkbox seeds with the global comparison default.
        let global = cocomo_lib::compare_defaults().unwrap_or_default();
        body.update(cx, |body, _| {
            assert_eq!(
                body.follow_links, global,
                "the checkbox must seed with the global default"
            );
            body.follow_links = !global;
        });
        body.update(cx, |body, cx| body.apply(cx));
        cx.run_until_parked();

        cx.update(|cx| {
            let settings = state.read(cx).settings();
            assert_eq!(
                settings.follow_links,
                Some(!global),
                "the moved checkbox must store an explicit override"
            );
            // The session config carries the override through a save.
            let config = state.read(cx).to_config("rules-follow".into());
            assert_eq!(config.settings.follow_links, Some(!global));
        });

        // A freshly opened dialog shows the override as the effective
        // value, so the session visibly stopped following the global
        // default.
        let reopened = cx
            .update_window(window, |_, window, cx| {
                cx.new(|cx| FolderRulesBody::new(state.clone(), window, cx))
            })
            .expect("failed to rebuild the rules body");
        reopened.update(cx, |body, _| {
            assert_eq!(body.follow_links, !global);
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    /// UI integration test (regression for issue #55): the
    /// whole-comparison sync confirmation dialog lists every planned op
    /// instead of just a count. Opens the mirror confirmation on a
    /// mirror-style comparison and verifies the summary list carries a
    /// totals line per occurring group, one row per planned item (never
    /// collapsed), and the delete rows above all copy rows.
    #[gpui::test]
    fn sync_confirm_dialog_lists_the_planned_ops(cx: &mut TestAppContext) {
        use cocomo_lib::DirComparison;
        use gpui::{Bounds, WindowBounds, WindowOptions, test::TestWindowExt};

        cx.update(|cx| {
            gpui::init(cx);
            // The view reads the options global when it renders.
            cx.set_global(crate::options::AppOptions::default());
        });

        // A mirror-to-right plan: the left-only dir and file copy to the
        // right, the right-only file is deleted. Plan order puts the two
        // copies first; the delete group must still lead the summary.
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![
                    entry("sub", Some(entry_info("sub", true)), None),
                    entry(
                        "keep.txt",
                        Some(entry_info_sized("keep.txt", 10)),
                        None,
                    ),
                    entry(
                        "gone.txt",
                        None,
                        Some(entry_info_sized("gone.txt", 20)),
                    ),
                ],
                counts: Default::default(),
                errors: Vec::new(),
            });
            state
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-ui-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));

        let (window, view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        // Open the mirror confirmation the way the menu command does,
        // then inspect the dialog's planned-ops list.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |view, cx| {
                view.run_sync_action(
                    crate::state::SyncKind::MirrorRight,
                    window,
                    cx,
                );
            });
            window.render_frame(cx);

            // The summary list is present and names both occurring
            // groups with their totals lines.
            assert!(
                window.try_find("sync_op_summary").is_some(),
                "the confirmation dialog shows no planned-ops list"
            );
            assert!(
                window.try_find("sync_op_group:delete right").is_some(),
                "missing the delete group summary line"
            );
            assert!(
                window.try_find("sync_op_group:copy left → right").is_some(),
                "missing the copy group summary line"
            );
            // Every planned item is its own row; nothing is collapsed.
            let gone = window.find("sync_op_path:gone.txt");
            let sub = window.find("sync_op_path:sub");
            let keep = window.find("sync_op_path:keep.txt");
            // The delete rows lead: the irreversible row renders above
            // the copy group header, and the copy rows follow their own
            // group summary line in plan order.
            let copy_group = window.find("sync_op_group:copy left → right");
            assert!(
                gone.bounds().origin.y < copy_group.bounds().origin.y,
                "the delete row must render above the copy group"
            );
            assert!(
                copy_group.bounds().origin.y < sub.bounds().origin.y,
                "copy rows must follow their group summary line"
            );
            assert!(
                sub.bounds().origin.y <= keep.bounds().origin.y,
                "copy rows must follow plan order"
            );
        })
        .expect("failed to open the sync confirmation dialog");
    }

    /// Regression for issue #75: the Profiles dialog must size itself
    /// in rem, so its geometry scales with the theme's root font size
    /// like the Options dialog does. Doubling the font size must
    /// double the dialog box (560 px → 1120 px); fixed-px geometry
    /// stays put and fails the assertion.
    #[gpui::test]
    fn profiles_dialog_geometry_scales_with_the_rem_size(
        cx: &mut TestAppContext,
    ) {
        use gpui::{
            Bounds, WindowBounds, WindowOptions, px, test::TestWindowExt,
        };

        cx.update(|cx| {
            gpui::init(cx);
            // The view reads the options global when it renders.
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });

        // The dialog body reads the default profile store on creation.
        // A valid env master key keeps the test off the user's real
        // config: without one, the resolver would generate a key and
        // persist it. Nextest runs each test in its own process, so
        // the env write cannot race a sibling test.
        unsafe {
            std::env::set_var(
                cocomo_lib::profile::MASTER_KEY_ENV,
                "aa".repeat(32),
            );
        }

        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "profiles-rem".into(),
                cx,
            );
            // A seeded comparison keeps `FolderCompareView::new` from
            // auto-loading one over the tokio bridge.
            state.set_comparison_for_test(cocomo_lib::DirComparison {
                entries: Vec::new(),
                counts: Default::default(),
                errors: Vec::new(),
            });
            state
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-ui-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let (window, _view) = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        FolderCompareView::new(
                            state.clone(),
                            manager.clone(),
                            cx,
                        )
                    })
                },
            )
            .expect("failed to open the test window")
        });

        // Open the dialog the way the Options menu does and measure
        // its geometry at the default 16 px rem base.
        let (list_at_default, box_at_default) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                crate::profiles::open_profiles_dialog(window, cx);
                window.render_frame(cx);
                (
                    window.find("profiles-list").bounds().size.width,
                    window.find("surface").bounds().size.width,
                )
            })
            .expect("failed to open the profiles dialog");

        // Zoom by doubling the theme font size; the component root
        // re-applies it as the window's rem size on every frame (a
        // direct `set_rem_size` would be overwritten, cf.
        // `text_diff::detail_pane_geometry_scales_with_rem_size`).
        cx.update(|cx| {
            Theme::global_mut(cx).font_size = px(32.);
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let list_zoomed = window.find("profiles-list").bounds().size.width;
            let box_zoomed = window.find("surface").bounds().size.width;
            // The dialog box doubles within a few px (the 1 px border
            // does not scale); a fixed-px dialog stays where it was.
            assert!(
                (box_zoomed - box_at_default * 2.).abs() <= px(4.),
                "doubling the rem base resized the dialog from \
                 {box_at_default:?} to {box_zoomed:?}, not to twice the \
                 default; the dialog width is not rem-based",
            );
            assert!(
                list_zoomed > list_at_default * 2. - px(16.),
                "doubling the rem base only grew the profiles list from \
                 {list_at_default:?} to {list_zoomed:?}; the list must scale \
                 with the dialog",
            );
        })
        .expect("failed to re-measure the profiles dialog");
    }
}
