// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Window chrome elements built on `gpui-component`.
//!
//! Provides the styled session tab bar (with per-tab context menus) and
//! the shared toolbar row 1 that integrate natively with the Kit's
//! presentation layer and theme system. Row 2 is view-specific and
//! rendered by the active tab (see `crate::tabview::TabEntity::view_toolbar`).

use cocomo_lib::TransferAction;
use gpui::{
    AnyElement, App, Context, ElementId, Entity, IntoElement, Rems, Render,
    SharedString, TestSupportExt as _, Window,
    assets::IconName,
    base::{Disableable as _, ElementExt as _, Selectable as _},
    component::{
        ActiveTheme, FocusableExt as _, Icon, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _, DropdownButton},
        h_flex,
        menu::{ContextMenuExt as _, PopupMenuItem},
        tab::{Tab, TabBar},
        toolbar::{Toolbar, ToolbarGroup},
        v_flex,
    },
    div, img,
    prelude::*,
    rems,
};

use crate::{
    commands, log,
    log::LogLevel,
    menus::SaveSession,
    session_manager::GuiSessionManager,
    state::{AppState, FilterPreset},
    tabview::TabEntity,
    ui::run_transfer_action,
    windows,
};

// ---------------------------------------------------------------------------
// Tab bar
// ---------------------------------------------------------------------------

/// Payload of an in-progress tab drag, carrying the dragged tab's id.
#[derive(Clone)]
struct TabDrag {
    tab_id: usize,
}

/// The floating chip shown next to the cursor while a tab is dragged.
struct TabDragLabel {
    label: SharedString,
}

impl Render for TabDragLabel {
    fn render(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted)
            .text_color(theme.foreground)
            .text_sm()
            .child(self.label.clone())
    }
}

/// Build the session tab bar element using `gpui-component`'s [`TabBar`].
///
/// Each tab shows the session name (with a dot while the session is
/// dirty), a close button, and a context menu (move to new window, save,
/// close, close all). Dragging a tab onto another tab reorders the list.
/// A "+" button is appended as a suffix for creating new tabs. Tab
/// activation is handled via the `TabBar`'s `on_click` callback.
pub fn tab_bar_element(
    session_manager: Entity<GuiSessionManager>,
    cx: &App,
) -> AnyElement {
    let (active_index, tabs) = {
        let mgr = session_manager.read(cx);
        (mgr.active_index(), mgr.open_tab_ids())
    };
    // Home is a launcher, not a session; moving it to its own window would
    // only produce a duplicate start screen.
    let home_index = {
        let mgr = session_manager.read(cx);
        mgr.tab_entities().iter().position(TabEntity::is_home)
    };

    let mgr_activate = session_manager.clone();
    let drop_primary = cx.theme().primary;
    let on_click = move |index: &usize, _window: &mut Window, cx: &mut App| {
        mgr_activate.update(cx, |m, cx| {
            m.activate_session(*index, cx);
        });
    };

    let tab_elements: Vec<Tab> = tabs
        .iter()
        .enumerate()
        .map(|(i, (tab_id, name, dirty))| {
            let mgr_close = session_manager.clone();
            // Icon-only control: needs an accessible name and a tooltip
            // that clarifies the scope (closes the tab, not the window).
            let close_btn = Button::new(("close_tab", i))
                .icon(IconName::Close)
                .ghost()
                .small()
                .tooltip("Close tab")
                .accessibility_label("Close tab")
                .on_click(move |_, window, cx| {
                    // Route through the manager so a dirty session gets
                    // its save prompt before closing.
                    mgr_close.update(cx, |m, cx| {
                        m.request_close_session(i, window, cx);
                    });
                });

            // The context menu covers the tab's label area; the close
            // button stays outside it so either affordance works.
            let mgr_menu = session_manager.clone();
            let mgr_move = session_manager.clone();
            let mgr_drop = session_manager.clone();
            let drag_label: SharedString = name.clone().into();
            let dragged = TabDrag { tab_id: *tab_id };
            let is_home = home_index == Some(i);
            let label_text = if *dirty {
                format!("{name} •")
            } else {
                name.clone()
            };
            let label_area = div()
                .id(ElementId::Name(format!("tab-ctx-{i}").into()))
                .flex_1()
                .min_w_0()
                .truncate()
                .child(label_text)
                // Dragging a tab onto another tab reorders this window's
                // tabs. Moving a tab to a *different* window goes through
                // the context menu ("Move tab to new window"): GPUI
                // delivers an internal drag's mouse-up to the window that
                // started it, so a cross-window drop would never arrive.
                // This is a framework limitation, not a missing feature;
                // the context menu is the supported path (gap plan S1).
                .on_drag(dragged, move |drag, _, window, cx| {
                    let _ = (drag, window);
                    cx.new(|_| TabDragLabel {
                        label: drag_label.clone(),
                    })
                })
                .drag_over::<TabDrag>(move |style, _, _, _| {
                    style.text_color(drop_primary)
                })
                .on_drop::<TabDrag>(move |drag, _, cx| {
                    mgr_drop.update(cx, |m, cx| {
                        let Some(from) = m.session_index(drag.tab_id) else {
                            return;
                        };
                        m.move_session(from, i, cx);
                    });
                })
                .context_menu(move |menu, _, _cx| {
                    let mgr = mgr_menu.clone();
                    let mgr_close_all = mgr.clone();
                    let mgr_move_item = mgr_move.clone();
                    let is_home_here = is_home;
                    menu.item(
                        PopupMenuItem::new("Move tab to new window")
                            .disabled(is_home_here)
                            .on_click(move |_, _, cx| {
                                windows::move_tab_to_new_window(
                                    &mgr_move_item,
                                    i,
                                    cx,
                                );
                            }),
                    )
                    .item(
                        // The save command acts on the active session;
                        // offering it on an inactive tab would lie about
                        // its scope.
                        PopupMenuItem::new("Save…")
                            .disabled(i != active_index)
                            .on_click(|_, _, cx| {
                                cx.dispatch_action(&SaveSession);
                            }),
                    )
                    .separator()
                    .item(PopupMenuItem::new("Close").on_click(
                        move |_, window, cx| {
                            mgr.update(cx, |m, cx| {
                                m.request_close_session(i, window, cx);
                            });
                        },
                    ))
                    .item(
                        PopupMenuItem::new("Close all").on_click(
                            move |_, window, cx| {
                                mgr_close_all.update(cx, |m, cx| {
                                    m.request_close_all_sessions(window, cx);
                                });
                            },
                        ),
                    )
                });

            Tab::new()
                .child(label_area)
                .selected(i == active_index)
                .suffix(close_btn)
        })
        .collect();

    let mgr_new = session_manager.clone();
    let new_btn = Button::new("new_tab_btn")
        .icon(IconName::Plus)
        .ghost()
        .small()
        .tooltip("New compare")
        .accessibility_label("New compare")
        .on_click(move |_, _, cx| {
            mgr_new.update(cx, |m, cx| {
                m.add_new_folder_tab(cx);
            });
        });

    TabBar::new("session-tabs")
        .selected_index(active_index)
        .on_click(on_click)
        .children(tab_elements)
        .suffix(new_btn)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Toolbar row 1 (shared)
// ---------------------------------------------------------------------------

/// Preview glyph for one display-filter preset, at a rem-based icon
/// size.
///
/// The preset icons encode state in color (red newer, gray older, blue
/// orphan, hollow identical), so they render as stacked `img` layers to
/// keep the palette; the tinted `Icon` path would collapse mirrored
/// presets into the same silhouette. Every layer shares the composite's
/// viewBox, so pinning the layers to the top-left of this container at
/// the icon size reproduces the original glyph exactly.
/// [`FilterPreset::All`] has no custom glyph and uses the Lucide eye.
fn preset_icon(preset: FilterPreset, size: Rems) -> AnyElement {
    let layers = preset.icon_layers();
    if layers.is_empty() {
        // `Styled::size` (not `Sizable::with_size`, which takes the
        // component `Size` enum) keeps the rem length so the fallback
        // glyph shares the zoom axis with the custom glyphs.
        return Icon::new(IconName::Eye).size(size).into_any_element();
    }
    div()
        .id(format!("toolbar_preset_icon:{}", preset.label()))
        .relative()
        .size(size)
        .flex_shrink_0()
        .children(layers.iter().map(|path| {
            // The `img` element falls back to the image's intrinsic
            // 512px size whenever the style leaves width/height auto,
            // so pin every layer to the container's top-left at the
            // explicit icon size. Later children paint above earlier
            // ones, matching the bottom-to-top layer order from
            // `icon_layers`.
            img(SharedString::from(*path))
                .absolute()
                .top_0()
                .left_0()
                .size(size)
        }))
        .test_support()
        .into_any_element()
}

/// Transfer-op glyph for the toolbar ops group, at a rem-based icon
/// size.
///
/// The copy glyphs are amber and the move glyphs red: the stroke color
/// is what distinguishes the two operations, so they must render
/// through `img`, which keeps the SVG's own palette. The tinted
/// `Icon`/`svg` path rasterizes the glyph as an alpha mask and paints
/// it in a single color, collapsing both operations into the same
/// white silhouette. A tinted icon would fade with the button's
/// disabled foreground, so a dimmed `img` approximates that state.
fn op_icon(path: &'static str, size: Rems, dimmed: bool) -> AnyElement {
    // The `img` element cannot carry an id, so a wrapper div provides
    // the stable test handle without changing the icon's layout.
    div()
        .id(format!("toolbar_op_icon:{path}"))
        .flex_shrink_0()
        .child(
            img(SharedString::from(path))
                .flex_shrink_0()
                .size(size)
                .when(dimmed, |this| this.opacity(0.5)),
        )
        .test_support()
        .into_any_element()
}

/// Build toolbar row 1 using `gpui-component`'s [`Toolbar`].
///
/// Row 1 is shared across all views: Home, the Sessions dropdown, the
/// display-filter preset toggle group, the Context dropdown, the Ops
/// controls (copy, expand/collapse, Select, Files), Refresh, and
/// Rules. Folder-only controls disable on text tabs and
/// vice versa. `active_state` is the active folder tab's state, or
/// `None` for text-diff tabs and an empty window.
pub fn toolbar_element(
    active_state: Option<Entity<AppState>>,
    session_manager: Entity<GuiSessionManager>,
    cx: &App,
) -> AnyElement {
    let no_folder = active_state.is_none();

    // Home: activate the Home tab, opening one when none exists yet.
    let mgr_home = session_manager.clone();
    let home_btn = Button::new("toolbar_home")
        .icon(IconName::House)
        .ghost()
        .small()
        .tooltip("Home")
        .accessibility_label("Home")
        .on_click(move |_, _, cx| {
            mgr_home.update(cx, |m, cx| {
                m.open_home(cx);
            });
        });

    // Sessions: pick a saved session to open it in a new tab. The
    // dedicated dropdown button keeps the trigger visibly pressed while
    // the popup is open.
    let saved = session_manager.read(cx).recent_sessions(cx).to_vec();
    let mgr_sessions = session_manager.clone();
    let sessions_btn = DropdownButton::new("toolbar_sessions")
        .button(
            Button::new("toolbar_sessions_btn")
                .label("Sessions")
                .ghost()
                .small(),
        )
        .menu_accessibility_label("Saved sessions")
        .dropdown_menu(move |menu, _, _| {
            if saved.is_empty() {
                return menu.label("No saved sessions");
            }
            let mut menu = menu;
            for entry in saved.iter() {
                let mgr = mgr_sessions.clone();
                let config = entry.config().clone();
                menu = menu.item(
                    PopupMenuItem::new(config.name.clone()).on_click(
                        move |_, _, cx| {
                            mgr.update(cx, |m, cx| {
                                if let Err(e) =
                                    m.open_saved(config.clone(), cx)
                                {
                                    log::push(
                                        LogLevel::Error,
                                        format!("Open session failed: {e}"),
                                        cx,
                                    );
                                }
                            });
                        },
                    ),
                );
            }
            menu
        });

    // Display filter presets: an exclusive icon toggle group, one
    // icon-only button per preset in `FilterPreset::ALL` order. Every
    // preset shares the component's own selected treatment for the
    // active one; the custom icon already encodes each preset's
    // meaning, so no extra color decoration is applied.
    let current_preset = active_state
        .as_ref()
        .and_then(|state| state.read(cx).filter_preset());
    let preset_buttons: Vec<AnyElement> = FilterPreset::ALL
        .into_iter()
        .map(|preset| {
            let state = active_state.clone();
            let active = current_preset == Some(preset);
            let label: SharedString = preset.label().into();
            let button = Button::new((
                ElementId::from("toolbar_preset"),
                label.clone(),
            ))
            .small()
            .ghost()
            .child(preset_icon(preset, rems(0.875)))
            .selected(active)
            .toggled(active)
            .tooltip(label.clone())
            .accessibility_label(label)
            .disabled(no_folder);
            button
                .on_click(move |_, _, cx| {
                    if let Some(state) = &state {
                        state.update(cx, |state, cx| {
                            state.set_filter_preset(preset, cx);
                        });
                    }
                })
                .into_any_element()
        })
        .collect();

    // Context (text tabs): how many context lines stay visible around
    // each difference section.
    let text_session = session_manager.read(cx).active_text_session(cx);
    let context_depth = text_session
        .as_ref()
        .and_then(|session| session.read(cx).context_depth());
    let context_state = text_session.clone();
    let context_btn = DropdownButton::new("toolbar_context")
        .button(
            Button::new("toolbar_context_btn")
                .label("Context")
                .ghost()
                .small()
                .disabled(text_session.is_none()),
        )
        .menu_accessibility_label("Section context depth")
        .dropdown_menu(move |menu, _, _| {
            let Some(session) = context_state.clone() else {
                return menu;
            };
            let mut menu = menu;
            for (label, depth) in [
                ("Full context", None),
                ("Differences only", Some(0usize)),
                ("1 line", Some(1)),
                ("2 lines", Some(2)),
                ("3 lines", Some(3)),
            ] {
                let session = session.clone();
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .checked(context_depth == depth)
                        .on_click(move |_, _, cx| {
                            session.update(cx, |session, cx| {
                                session.set_context_depth(depth, cx);
                            });
                        }),
                );
            }
            menu
        });

    // Ops: reconcile the selected entry toward either side. The
    // confirmation flow is shared with the File menu commands.
    let can_copy_right = active_state.as_ref().is_some_and(|state| {
        state.read(cx).can_transfer(TransferAction::CopyRight)
    });
    let can_copy_left = active_state.as_ref().is_some_and(|state| {
        state.read(cx).can_transfer(TransferAction::CopyLeft)
    });
    let can_move_right = active_state.as_ref().is_some_and(|state| {
        state.read(cx).can_transfer(TransferAction::MoveRight)
    });
    let can_move_left = active_state.as_ref().is_some_and(|state| {
        state.read(cx).can_transfer(TransferAction::MoveLeft)
    });
    let copy_right_btn = Button::new("toolbar_copy_right")
        .child(op_icon(
            "icons/copy-right.svg",
            rems(0.875),
            !can_copy_right,
        ))
        .ghost()
        .small()
        .disabled(!can_copy_right)
        .tooltip("Copy to right")
        .accessibility_label("Copy to right")
        .on_click({
            let state = active_state.clone();
            move |_, window, cx| {
                if let Some(state) = &state {
                    run_transfer_action(
                        state.clone(),
                        TransferAction::CopyRight,
                        window,
                        cx,
                    );
                }
            }
        });
    let move_right_btn = Button::new("toolbar_move_right")
        .child(op_icon(
            "icons/move-right.svg",
            rems(0.875),
            !can_move_right,
        ))
        .ghost()
        .small()
        .disabled(!can_move_right)
        .tooltip("Move to right")
        .accessibility_label("Move to right")
        .on_click({
            let state = active_state.clone();
            move |_, window, cx| {
                if let Some(state) = &state {
                    run_transfer_action(
                        state.clone(),
                        TransferAction::MoveRight,
                        window,
                        cx,
                    );
                }
            }
        });
    let copy_left_btn = Button::new("toolbar_copy_left")
        .child(op_icon("icons/copy-left.svg", rems(0.875), !can_copy_left))
        .ghost()
        .small()
        .disabled(!can_copy_left)
        .tooltip("Copy to left")
        .accessibility_label("Copy to left")
        .on_click({
            let state = active_state.clone();
            move |_, window, cx| {
                if let Some(state) = &state {
                    run_transfer_action(
                        state.clone(),
                        TransferAction::CopyLeft,
                        window,
                        cx,
                    );
                }
            }
        });
    let move_left_btn = Button::new("toolbar_move_left")
        .child(op_icon("icons/move-left.svg", rems(0.875), !can_move_left))
        .ghost()
        .small()
        .disabled(!can_move_left)
        .tooltip("Move to left")
        .accessibility_label("Move to left")
        .on_click({
            let state = active_state.clone();
            move |_, window, cx| {
                if let Some(state) = &state {
                    run_transfer_action(
                        state.clone(),
                        TransferAction::MoveLeft,
                        window,
                        cx,
                    );
                }
            }
        });

    // Expand/collapse every directory of the tree in one step.
    let expand_btn = Button::new("toolbar_expand")
        .icon(Icon::default().path("icons/expand-all.svg"))
        .ghost()
        .small()
        .disabled(no_folder)
        .tooltip("Expand all directories")
        .accessibility_label("Expand all directories")
        .on_click({
            let state = active_state.clone();
            move |_, _, cx| {
                if let Some(state) = &state {
                    state.update(cx, |state, cx| state.expand_all(cx));
                }
            }
        });
    let collapse_btn = Button::new("toolbar_collapse")
        .icon(Icon::default().path("icons/collapse-all.svg"))
        .ghost()
        .small()
        .disabled(no_folder)
        .tooltip("Collapse all directories")
        .accessibility_label("Collapse all directories")
        .on_click({
            let state = active_state.clone();
            move |_, _, cx| {
                if let Some(state) = &state {
                    state.update(cx, |state, cx| state.collapse_all(cx));
                }
            }
        });

    // Select: whole-table selection commands over the visible rows.
    let select_state = active_state.clone();
    let select_btn = DropdownButton::new("toolbar_select")
        .button(
            Button::new("toolbar_select_btn")
                .label("Select")
                .ghost()
                .small()
                .disabled(no_folder),
        )
        .menu_accessibility_label("Selection commands")
        .dropdown_menu(move |menu, _, _| {
            let Some(state) = select_state.clone() else {
                return menu;
            };
            let mut menu = menu;
            for (label, action) in [
                ("Select all entries", 0usize),
                ("Invert selection", 1),
                ("Select files by filter", 2),
            ] {
                let state = state.clone();
                menu = menu.item(PopupMenuItem::new(label).on_click(
                    move |_, _, cx| {
                        state.update(cx, |state, cx| match action {
                            0 => state.select_all_entries(cx),
                            1 => state.invert_selection(cx),
                            _ => state.select_by_filter(cx),
                        });
                    },
                ));
            }
            menu
        });

    // Refresh re-reads and re-compares the active session.
    let refresh_btn = Button::new("toolbar_refresh")
        .icon(IconName::RefreshCw)
        .ghost()
        .small()
        .disabled(no_folder)
        .tooltip("Reload comparison")
        .accessibility_label("Reload comparison");
    let refresh_btn = match active_state.clone() {
        Some(state) => refresh_btn.on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.reload(cx);
            });
        }),
        None => refresh_btn,
    };

    // Toolbar personalization (spec section 7.2): the command registry
    // decides which of these controls exist at all.
    let mut nav_group = ToolbarGroup::new("toolbar-nav").label("Navigation");
    if commands::is_visible("toolbar.home", cx) {
        nav_group = nav_group.child(home_btn);
    }
    if commands::is_visible("toolbar.sessions", cx) {
        nav_group = nav_group.content(sessions_btn);
    }

    let mut display_group =
        ToolbarGroup::new("toolbar-display").label("Display filters");
    if commands::is_visible("toolbar.filters", cx) {
        display_group = display_group.content(
            h_flex().items_center().gap_0p5().children(preset_buttons),
        );
    }
    if commands::is_visible("toolbar.context", cx) {
        display_group = display_group.content(context_btn);
    }

    let mut ops_group = ToolbarGroup::new("toolbar-ops").label("Operations");
    if commands::is_visible("file.copy_right", cx) {
        ops_group = ops_group.child(copy_right_btn);
    }
    if commands::is_visible("file.move_right", cx) {
        ops_group = ops_group.child(move_right_btn);
    }
    if commands::is_visible("file.copy_left", cx) {
        ops_group = ops_group.child(copy_left_btn);
    }
    if commands::is_visible("file.move_left", cx) {
        ops_group = ops_group.child(move_left_btn);
    }
    if commands::is_visible("toolbar.expand", cx) {
        ops_group = ops_group.child(expand_btn);
    }
    if commands::is_visible("toolbar.collapse", cx) {
        ops_group = ops_group.child(collapse_btn);
    }
    if commands::is_visible("toolbar.select", cx) {
        ops_group = ops_group.content(select_btn);
    }
    if commands::is_visible("toolbar.refresh", cx) {
        ops_group = ops_group.child(refresh_btn);
    }

    Toolbar::new("main-toolbar")
        .child(nav_group)
        .child(display_group)
        .child(ops_group)
        .into_any_element()
}

/// Prompt for a path and write `text` to it; the outcome goes to the
/// log, mirroring the text view's report save.
pub(crate) fn write_export(
    text: String,
    dir: std::path::PathBuf,
    default_name: &'static str,
    what: &'static str,
    cx: &mut App,
) {
    let receiver = cx.prompt_for_new_path(&dir, Some(default_name));
    cx.spawn(async move |cx| {
        let path = match receiver.await {
            Ok(Ok(Some(path))) => path,
            // The user cancelled the save dialog.
            Ok(Ok(None)) => return,
            Ok(Err(e)) => {
                cx.update(|cx| {
                    log::push(
                        LogLevel::Error,
                        format!("{what} export failed: {e}"),
                        cx,
                    );
                });
                return;
            }
            Err(_) => return,
        };
        let for_log = path.display().to_string();
        let result = crate::runtime::spawn_on_tokio(async move {
            fs_err::tokio::write(&path, text.as_bytes())
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))
        })
        .await;
        cx.update(|cx| match result {
            Ok(Ok(())) => log::push(
                LogLevel::Info,
                format!("{what} exported: {for_log}"),
                cx,
            ),
            Ok(Err(e)) => log::push(
                LogLevel::Error,
                format!("{what} export failed: {e}"),
                cx,
            ),
            Err(e) => log::push(
                LogLevel::Error,
                format!("{what} export task panicked: {e}"),
                cx,
            ),
        });
    })
    .detach();
}

/// Open the comparison report of a folder session in a dialog that
/// mirrors the TUI's dir view layout: the two compared paths separated
/// by `⇄` in a header bar above the striped entry tree, a summary
/// status strip below it.
///
/// The table lists the comparison's entries as an indented tree, and —
/// mirroring the TUI's report flow, which writes the report to a chosen
/// destination — the footer offers saving the report to a picked file;
/// the saved text mirrors the dialog's layout
/// ([`crate::folder_report::report_file_text`]).
pub(crate) fn open_folder_report_dialog(
    state: Entity<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    // One read pass collects the snapshot; the comparison borrow must
    // not cross into the dialog closure, which re-runs on every layer
    // rebuild.
    let Some((rows, counts, left_display, right_display, dir, overrides)) =
        state.read_with(cx, |state, cx| {
            let comparison = state.comparison()?;
            Some((
                crate::folder_report::report_rows(comparison),
                crate::folder_report::ReportCounts::from_comparison(
                    comparison,
                ),
                state.left().display(),
                state.right().display(),
                // Suggest the left root as the save location.
                state.left().path().to_path_buf(),
                crate::color::merge_overrides(
                    &state.settings().color_overrides,
                    cx,
                ),
            ))
        })
    else {
        log::push(LogLevel::Info, "No comparison to report on", cx);
        return;
    };
    // The saved file mirrors the dialog's table layout.
    let text = crate::folder_report::report_file_text(
        &left_display,
        &right_display,
        &rows,
        &counts,
    );
    // The table state lives outside the dialog closure: the builder
    // re-runs on every layer rebuild, and the delegate owns the rows.
    let rem = window.rem_size();
    // The dialog is as wide as the widest name needs beside the fixed
    // columns, capped at 95% of the window so it never covers the
    // whole surface; under the cap every name shows in full.
    let mono = cx.theme().mono_font_family.clone();
    let desired =
        crate::folder_report::desired_width(&rows, rem, &mut |text| {
            crate::folder_table::measure_cell_text(text, window, rem, &mono)
        });
    let width = desired.min(window.viewport_size().width * 0.95);
    // The first frame must already show the final layout: the prepaint
    // hook below sizes the columns from the rendered width, but a
    // notify during prepaint cannot schedule the frame that would
    // repaint them, so a table sized only by the hook would show
    // placeholder widths until an unrelated event redraws the window.
    // Prime the columns from the dialog width; the hook re-measures on
    // the first prepaint and corrects if its rendered metrics differ.
    let mut delegate =
        crate::folder_report::ReportTableDelegate::new(rows, overrides, rem);
    delegate.prime_for_dialog(window, &mono, width);
    let table_state = cx.new(|cx| {
        gpui::component::table::TableState::new(delegate, window, cx)
            .row_selectable(false)
            .col_selectable(false)
            .cell_selectable(false)
            .sortable(false)
            .col_resizable(false)
            .col_movable(false)
            .loop_selection(false)
    });
    let fill_table = table_state.clone();
    window.open_dialog(cx, move |dialog, window, cx| {
        let theme = cx.theme();
        dialog
            .title("Comparison report")
            .w(width)
            .child(
                v_flex()
                    .w_full()
                    .h(rems(24.))
                    .child(crate::folder_report::render_path_header(
                        &left_display,
                        &right_display,
                        cx,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .relative()
                            // Table data reads best in the theme's
                            // monospace font, as in the compare view.
                            .font_family(theme.mono_font_family.clone())
                            // The compare view sets `text_sm` on its
                            // root and metrics the table rows for that
                            // size; the dialog has no such ancestor, so
                            // the wrapper carries it. At the base size
                            // the line height outgrows the fixed row's
                            // content box and the cell clips it.
                            .text_sm()
                            // Size the content-fitted columns and
                            // stretch the Name column to the available
                            // width; both steps only report a change
                            // when a width actually moved. The builder
                            // re-runs per rebuild, so the hook clones
                            // the table entity on every call.
                            .on_prepaint({
                                let fill_table = fill_table.clone();
                                let repaint_table = fill_table.clone();
                                move |bounds, window, cx| {
                                    let avail = bounds.size.width;
                                    let changed =
                                        fill_table.update(cx, |table, cx| {
                                            let mut changed = table
                                                .delegate_mut()
                                                .ensure_content_widths(window);
                                            changed |= table
                                                .delegate_mut()
                                                .fit_name_column(avail);
                                            if changed {
                                                table.refresh(cx);
                                            }
                                            changed
                                        });
                                    if changed {
                                        // The table view repaints only
                                        // when it is dirty, and a notify
                                        // during prepaint cannot dirty
                                        // the window — it is already
                                        // drawing, so no frame can be
                                        // scheduled from here. Without
                                        // this the corrected widths
                                        // would wait for an unrelated
                                        // event (a mouse hover) to
                                        // redraw the window. The next
                                        // frame's callback runs after
                                        // this frame, where the notify
                                        // can dirty the table and
                                        // schedule the repaint.
                                        window.on_next_frame(move |_, cx| {
                                            repaint_table.update(
                                                cx,
                                                |_, cx| {
                                                    cx.notify();
                                                },
                                            );
                                        });
                                    }
                                }
                            })
                            .child(
                                gpui::component::table::DataTable::new(
                                    &table_state,
                                )
                                .with_size(crate::folder_table::row_height(
                                    window.rem_size(),
                                ))
                                .stripe(true)
                                .bordered(false)
                                .focus_ring(false),
                            ),
                    )
                    .child(crate::folder_report::render_summary_strip(
                        &counts, cx,
                    )),
            )
            .footer(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("folder_report_close")
                            .label("Close")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("folder_report_save")
                            .label("Save to file…")
                            .primary()
                            .on_click({
                                let text = text.clone();
                                let dir = dir.clone();
                                move |_, window, cx| {
                                    window.close_dialog(cx);
                                    write_export(
                                        text.clone(),
                                        dir.clone(),
                                        "cocomo-report.txt",
                                        "Comparison report",
                                        cx,
                                    );
                                }
                            }),
                    ),
            )
    });
}

/// Open the comparison summary of a folder session: the pair paths,
/// the per-status counts over the entries the filters show, and the
/// active display filters.
pub(crate) fn open_folder_info_dialog(
    state: Entity<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    let rows = state.read_with(cx, |state, _| {
        let mut rows = vec![
            format!("Left:  {}", state.left().display()),
            format!("Right: {}", state.right().display()),
        ];
        if state.has_comparison() {
            let summary = state.visible_summary();
            rows.push(format!(
                "Entries: {} ({} files, {} directories)",
                summary.total, summary.files, summary.dirs
            ));
            rows.push(format!("Identical: {}", summary.same));
            rows.push(format!("Different: {}", summary.different));
            rows.push(format!("Orphans: {}", summary.orphans));
        } else {
            rows.push("Comparison: not loaded yet".to_string());
        }
        let preset = state
            .filter_preset()
            .map_or("Custom", |preset| preset.label());
        rows.push(format!("Filters: {preset}"));
        rows.push(format!(
            "Hidden items: {}",
            if state.show_hidden() {
                "shown"
            } else {
                "hidden"
            }
        ));
        if let Some(pattern) = state.filter_pattern() {
            rows.push(format!("Name filter: {pattern}"));
        }
        rows
    });
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Session info")
            .child(v_flex().gap_1().text_sm().children(rows.clone()))
    });
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{
        DirComparison, DirEntry, DirEntryStatus, Endpoint, EntryInfo,
    };
    use gpui::{
        Bounds, TestAppContext, WindowBounds, WindowOptions,
        component::Theme,
        point, px, size,
        test::{TestQueryExt as _, TestWindowExt as _},
    };

    use super::{toolbar_element, *};
    use crate::{
        session_manager::{GuiSessionManager, SavedSessionStore},
        state::{AppState, FilterPreset},
    };

    /// Minimal host view that renders the shared toolbar row so a
    /// headless window can exercise its controls without the full
    /// window root.
    struct ToolbarHost {
        state: Entity<AppState>,
        manager: Entity<GuiSessionManager>,
    }

    impl Render for ToolbarHost {
        fn render(
            &mut self,
            _window: &mut Window,
            cx: &mut Context<Self>,
        ) -> impl IntoElement {
            let element: AnyElement = toolbar_element(
                Some(self.state.clone()),
                self.manager.clone(),
                cx,
            );
            div().size_full().child(element)
        }
    }

    fn open_toolbar(
        cx: &mut TestAppContext,
        state: Entity<AppState>,
        manager: Entity<GuiSessionManager>,
    ) -> gpui::AnyWindowHandle {
        cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(
                        Bounds::maximized(None, cx),
                    )),
                    ..Default::default()
                },
                cx,
                |_, cx| cx.new(|_| ToolbarHost { state, manager }),
            )
            .expect("failed to open the test window")
            .0
        })
    }

    /// UI integration test: the preset toggle group is a real control.
    /// Renders the production toolbar in a headless window, clicks the
    /// "Differences only" glyph, and verifies the folder state adopts
    /// that display-filter preset.
    #[gpui::test]
    fn toolbar_preset_toggle_applies_the_display_filter(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-chrome-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let window = open_toolbar(cx, state.clone(), manager);

        let preset_btn = (
            ElementId::from("toolbar_preset"),
            "Differences only".to_string(),
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                state.read(cx).filter_preset(),
                Some(FilterPreset::All)
            );
            window.click(preset_btn, cx);
        })
        .expect("failed to click the preset toggle");

        cx.update(|cx| {
            assert_eq!(
                state.read(cx).filter_preset(),
                Some(FilterPreset::DiffNoOrphans)
            );
        });
    }

    /// Regression test for issue #61: an active filter-preset button
    /// must not be painted with the theme's `danger` hue. The
    /// "Differences only" treatment used to tint its background with
    /// `theme.danger` at hand-picked alphas, misusing a semantic status
    /// color as a selection marker. The component's own selected
    /// treatment plus the preset icon must carry the meaning instead.
    #[gpui::test]
    fn active_preset_button_is_not_painted_with_the_danger_color(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-chrome-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));
        // Activate "Differences only" before the first frame so the
        // toolbar renders with the danger-tinted decoration (on the
        // buggy revision) already selected.
        cx.update(|cx| {
            state.update(cx, |state, cx| {
                state.set_filter_preset(FilterPreset::DiffNoOrphans, cx);
            });
        });
        let window = open_toolbar(cx, state.clone(), manager);

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                state.read(cx).filter_preset(),
                Some(FilterPreset::DiffNoOrphans)
            );
            let danger = cx.theme().danger;
            let button = window.find_by_label("Differences only").bounds();
            let left = button.origin.x.as_f32();
            let top = button.origin.y.as_f32();
            let right = left + button.size.width.as_f32();
            let bottom = top + button.size.height.as_f32();
            // Painted quad bounds are scaled pixels; un-scale them so
            // they match the snapshot's pixel bounds.
            let scale = window.scale_factor();
            let painted_danger =
                window.painted_quads().into_iter().any(|quad| {
                    let Some(solid) = quad.background.as_solid() else {
                        return false;
                    };
                    // `Hsla::opacity` only varies alpha, so a
                    // danger-derived fill keeps the exact danger color
                    // in its h/s/l channels.
                    if solid.h != danger.h
                        || solid.s != danger.s
                        || solid.l != danger.l
                    {
                        return false;
                    }
                    let q = quad.bounds;
                    let q_left = q.origin.x.0 / scale;
                    let q_top = q.origin.y.0 / scale;
                    let q_right = q_left + q.size.width.0 / scale;
                    let q_bottom = q_top + q.size.height.0 / scale;
                    q_right > left
                        && q_bottom > top
                        && q_left < right
                        && q_top < bottom
                });
            assert!(
                !painted_danger,
                "the active preset button must not paint any \
                 `danger`-colored quad over its bounds"
            );
        })
        .expect("failed to inspect the painted toolbar");
    }

    /// UI integration test: with no selection the transfer buttons are
    /// rendered but inert, mirroring `can_transfer`. Also guards the
    /// registry invariant that the ops group keeps its move controls
    /// visible under the default command visibility.
    #[gpui::test]
    fn toolbar_move_buttons_are_disabled_without_selection(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-chrome-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let window = open_toolbar(cx, state.clone(), manager);

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            for id in [
                "toolbar_copy_right",
                "toolbar_move_right",
                "toolbar_copy_left",
                "toolbar_move_left",
            ] {
                // Without a selection no transfer is possible, so the
                // button must be present yet disabled.
                assert!(
                    !state.read(cx).can_transfer(match id {
                        "toolbar_copy_right" => TransferAction::CopyRight,
                        "toolbar_move_right" => TransferAction::MoveRight,
                        "toolbar_copy_left" => TransferAction::CopyLeft,
                        _ => TransferAction::MoveLeft,
                    }),
                    "{id}: expected can_transfer to be false"
                );
                let button = window
                    .try_find(id)
                    .unwrap_or_else(|| panic!("{id} is not rendered"));
                assert!(
                    button.disabled() == Some(true),
                    "{id} must be disabled without a selection"
                );
            }
        })
        .expect("failed to inspect the toolbar");
    }

    /// UI integration test: the custom-SVG toolbar glyphs (the preset
    /// composite and the transfer-op icons) must live on the same
    /// zoom axis as the `IconName` siblings, i.e. their bounds scale
    /// with the window's rem size. Fixed-px sizing leaves them pinned
    /// when the rem size doubles.
    #[gpui::test]
    fn toolbar_custom_icons_scale_with_the_rem_size(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        let state = cx.new(|cx| {
            AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            )
        });
        let store = cx.new(|_| {
            SavedSessionStore::new(std::path::PathBuf::from(
                "/tmp/cocomo-chrome-tests",
            ))
        });
        let manager = cx.new(|_| GuiSessionManager::new(store));
        let window = open_toolbar(cx, state.clone(), manager);

        let default_rem = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let rem = window.rem_size();
                let preset = window
                    .find("toolbar_preset_icon:Differences only")
                    .bounds()
                    .size;
                let op = window
                    .find("toolbar_op_icon:icons/copy-right.svg")
                    .bounds()
                    .size;
                // At the default rem size the 0.875rem glyphs measure
                // exactly the legacy 14px.
                assert_eq!(preset.width, px(14.));
                assert_eq!(preset.height, px(14.));
                assert_eq!(op.width, px(14.));
                assert_eq!(op.height, px(14.));
                rem
            })
            .expect("failed to measure the toolbar icons");

        // Zooming the root font must scale the same glyph. The window root
        // re-applies the theme font size as the rem size on every frame
        // (overwriting any direct `set_rem_size`), so driving the theme is
        // the production path (see
        // `text_diff::detail_pane_geometry_scales_with_rem_size`).
        cx.update(|cx| {
            Theme::global_mut(cx).font_size = default_rem * 2.;
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let preset = window
                .find("toolbar_preset_icon:Differences only")
                .bounds()
                .size;
            let op = window
                .find("toolbar_op_icon:icons/copy-right.svg")
                .bounds()
                .size;
            assert_eq!(
                preset.width,
                px(28.),
                "the preset glyph must scale with the rem size"
            );
            assert_eq!(
                preset.height,
                px(28.),
                "the preset glyph must scale with the rem size"
            );
            assert_eq!(
                op.width,
                px(28.),
                "the transfer-op glyph must scale with the rem size"
            );
            assert_eq!(
                op.height,
                px(28.),
                "the transfer-op glyph must scale with the rem size"
            );
        })
        .expect("failed to re-measure the toolbar icons after zooming");
    }

    /// Minimal root view: the report dialog under test is an overlay,
    /// so the window content itself is irrelevant.
    struct BareRoot;

    impl Render for BareRoot {
        fn render(
            &mut self,
            _: &mut Window,
            _: &mut Context<Self>,
        ) -> impl IntoElement {
            div()
        }
    }

    /// A comparison entry present on both sides, for the report dialog
    /// tests.
    fn report_entry(name: &str) -> DirEntry {
        let side = |root: &str| EntryInfo {
            name: name.to_string(),
            path: format!("{root}/{name}"),
            size: 1234,
            modified: "2026-01-02 03:04:05".to_string(),
            is_dir: false,
            is_symlink: false,
            hash: None,
        };
        DirEntry {
            name: name.to_string(),
            status: DirEntryStatus::EQUAL,
            left: Some(side("/left")),
            right: Some(side("/right")),
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    /// Regression test: the report dialog must show its columns at
    /// their fitted widths on the very first frame. The column fit
    /// runs from the table's prepaint hook, and a notify during
    /// prepaint cannot schedule the frame that would repaint the
    /// table — without the dialog-width priming, the first frame
    /// would show the delegate's placeholder widths (the Name column
    /// at its 16 rem minimum) until an unrelated event, such as a
    /// mouse hover, redraws the window.
    #[gpui::test]
    fn report_dialog_fits_its_columns_before_the_first_frame(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui::init(cx);
            cx.set_global(crate::options::AppOptions::default());
            cx.set_global(crate::log::LogBuffer::default());
        });
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                Endpoint::local("/left"),
                Endpoint::local("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![report_entry(
                    "a-long-entry-name-that-the-dialog-must-size-itself-for",
                )],
                counts: Default::default(),
                errors: Vec::new(),
                warnings: Vec::new(),
            });
            state
        });
        let window = cx.update(|cx| {
            gpui::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(1280.), px(800.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |_, cx| cx.new(|_| BareRoot),
            )
            .expect("failed to open the test window")
            .0
        });

        cx.update_window(window, |_, window, cx| {
            open_folder_report_dialog(state.clone(), window, cx);
            window.render_frame(cx);
            let header =
                window.find(("col-header", 0usize)).bounds().size.width;
            let cell = window.find("table-cell-0:0").bounds().size.width;
            // The header cell and the body cell lay the same column
            // width out in different containers (the header's flex row
            // versus the body's horizontal virtual list), which round a
            // fractional column width to device pixels differently —
            // allow a pixel of slack.
            assert!(
                (header - cell).abs() <= px(1.),
                "the Name header cell ({header}) must match the column's \
                 width ({cell})"
            );
            assert!(
                cell > px(256.),
                "the Name column must show its fitted width ({cell}), not \
                 the delegate's 16 rem placeholder"
            );
        })
        .expect("failed to render the report dialog");
    }
}
