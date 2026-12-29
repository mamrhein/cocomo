// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Nested menu tree: the single source of truth for the menu structure.
//!
//! Mirrors the [`crate::keys`] pattern: the static [`MENUS`] table defines
//! every bar title, Alt accelerator, and dropdown entry, and each leaf
//! carries the [`Cmd`] its keyboard counterpart executes, so the menu bar
//! and the keymap cannot drift apart.
//!
//! A dropdown row is a [`MenuEntry`]: a command leaf, a submenu parent with
//! its children, or a group separator. Every [`MenuDef`] and [`MenuItemDef`]
//! carries a [`MenuViews`] mask of the session views it shows in, so the
//! bar can be composed per tab ([`bar_indices`]) and view-restricted items
//! can be dimmed and skipped elsewhere.
//!
//! [`MenuState`] encodes the open menu, its highlighted entry, and the open
//! submenu flyout; its navigation operations are pure, so the whole dropdown
//! state machine is unit-testable without a terminal. The controller is the
//! only caller that applies them to the global atom.

use cocomo_lib::{CopyOptions, filter::DisplayFilters};

use crate::{
    keys::Cmd,
    state::{
        ChunkFilter, ChunkStatus, SessionContent, StatusFilter, TextSide,
        TransferChoice, TransferMenuState, TransferOp,
    },
};

/// The session view a menu bar is composed for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuView {
    /// Folder comparison tab.
    Dir,
    /// Text diff tab.
    Text,
    /// Welcome screen (no active session).
    Welcome,
}

impl MenuView {
    /// Bit of this view in a [`MenuViews`] mask.
    const fn bit(self) -> u8 {
        match self {
            Self::Dir => 1,
            Self::Text => 2,
            Self::Welcome => 4,
        }
    }

    /// The menu view the session `content` belongs to.
    pub fn from_content(content: &SessionContent) -> Self {
        match content {
            SessionContent::Dir(_) => Self::Dir,
            SessionContent::Text(_) => Self::Text,
        }
    }
}

/// Bitmask of the [`MenuView`]s a menu or item shows in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuViews(u8);

impl MenuViews {
    /// Folder comparison view only.
    pub const DIR: Self = Self(MenuView::Dir.bit());
    /// Text diff view only.
    pub const TEXT: Self = Self(MenuView::Text.bit());
    /// Welcome screen only.
    pub const WELCOME: Self = Self(MenuView::Welcome.bit());
    /// Every view, including the welcome screen.
    pub const ALL: Self = Self(
        MenuView::Dir.bit() | MenuView::Text.bit() | MenuView::Welcome.bit(),
    );
    /// Both session views; dimmed on the welcome screen.
    pub const SESSION: Self = Self(MenuView::Dir.bit() | MenuView::Text.bit());

    /// Whether `view` is part of this mask.
    pub const fn contains(self, view: MenuView) -> bool {
        self.0 & view.bit() != 0
    }
}

/// A leaf entry of a dropdown menu.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuItemDef {
    /// Label shown in the dropdown. Toggle items store only their noun
    /// phrase ("equal items"); [`item_label`] prefixes it with the current
    /// `show`/`hide` verb.
    pub label: &'static str,
    /// Command run when the item is confirmed. This is the same command
    /// the keyboard counterpart executes, so both entry points share one
    /// dispatch path.
    pub cmd: Cmd,
    /// Views the item is available in. Outside them the item renders
    /// dimmed and confirming it is a no-op.
    pub views: MenuViews,
}

impl MenuItemDef {
    /// Whether the item's view mask admits it while `view` is active
    /// (`None` on the welcome screen, where only items that include the
    /// welcome bit stay lit).
    fn shows_in(&self, view: Option<MenuView>) -> bool {
        // Membership alone: items lit on the welcome screen are exactly
        // the ones whose mask carries the welcome bit.
        self.views.contains(view.unwrap_or(MenuView::Welcome))
    }

    /// Whether the item can run in `view` for the selection `transfers`
    /// describes.
    ///
    /// A per-entry transfer command needs both its view and a selection
    /// that can actually run it, so an option the selection denies dims
    /// here exactly as the matching option of the `c`/`d`/`v` dialog
    /// does.
    pub fn available(
        &self,
        view: Option<MenuView>,
        transfers: &TransferMenuState,
    ) -> bool {
        if !self.shows_in(view) {
            return false;
        }
        match self.cmd {
            Cmd::TransferExecute(op, choice) => {
                transfers.is_enabled(op, choice)
            }
            _ => true,
        }
    }
}

/// One row of a dropdown: a command leaf, a submenu parent, or a group
/// separator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MenuEntry {
    /// A command leaf.
    Item(MenuItemDef),
    /// A parent row whose children open in a flyout.
    SubMenu {
        label: &'static str,
        children: &'static [MenuEntry],
    },
    /// A non-selectable group divider.
    Separator,
}

impl MenuEntry {
    /// The command of a leaf row, `None` for parents and separators.
    pub fn cmd(&self) -> Option<Cmd> {
        match self {
            Self::Item(item) => Some(item.cmd),
            _ => None,
        }
    }

    /// The children of a submenu parent, `None` for other rows.
    pub fn children(&self) -> Option<&'static [MenuEntry]> {
        match self {
            Self::SubMenu { children, .. } => Some(children),
            _ => None,
        }
    }

    /// Whether the keyboard highlight can rest on this row. Separators
    /// are skipped by navigation.
    pub fn selectable(&self) -> bool {
        !matches!(self, Self::Separator)
    }

    /// Whether the row can run in `view` for the selection `transfers`
    /// describes. A submenu is available when at least one child is, so a
    /// parent dims exactly when every one of its children does.
    pub fn available(
        &self,
        view: Option<MenuView>,
        transfers: &TransferMenuState,
    ) -> bool {
        match self {
            Self::Item(item) => item.available(view, transfers),
            Self::SubMenu { children, .. } => children
                .iter()
                .any(|child| child.available(view, transfers)),
            Self::Separator => true,
        }
    }
}

/// A top-level menu bar entry with its dropdown entries.
#[derive(Clone, Copy, Debug)]
pub struct MenuDef {
    /// Menu bar title.
    pub title: &'static str,
    /// Alt accelerator: `Alt+<accel>` opens this menu directly. The
    /// keymap derives its `Cmd::MenuOpen` bindings from this table.
    pub accel: char,
    /// Views this menu appears on the bar in.
    pub views: MenuViews,
    /// Dropdown entries in display order.
    pub entries: &'static [MenuEntry],
}

impl MenuDef {
    /// Whether the menu shows on the bar of `view` (`None` is the welcome
    /// screen, which shows every menu).
    pub fn shows_in(&self, view: Option<MenuView>) -> bool {
        view.is_none_or(|v| self.views.contains(v))
    }
}

/// Shorthand for a leaf entry in the [`MENUS`] table.
const fn item(label: &'static str, cmd: Cmd, views: MenuViews) -> MenuEntry {
    MenuEntry::Item(MenuItemDef { label, cmd, views })
}

/// Every menu, in bar order: Session, File, Edit, Sync, Search, View,
/// Options, Help.
///
/// The File menu groups the per-entry reconcile transfers
/// (Copy, Move, Delete) in submenus; the Edit menu carries their
/// content-level counterparts (Copy, Move, Delete on the selected line
/// range of one side of a text diff), which only exist in the text
/// view; the Sync menu carries the
/// whole-comparison sync commands (Update, Mirror), which each plan a
/// dry-run and show a confirmation dialog before anything changes on
/// disk, while the transfers act on the current selection directly,
/// with the same enablement rules as the accelerators of the
/// copy/delete/move dialogs. Both operate on entries of the folder
/// comparison, so the File-menu transfers, the sync commands and the
/// View and Options menus are folder-view only.
pub const MENUS: &[MenuDef] = &[
    MenuDef {
        title: "Session",
        accel: 's',
        views: MenuViews::ALL,
        entries: &[
            item(
                "New comparison\u{2026}",
                Cmd::StartNewSession,
                MenuViews::ALL,
            ),
            item("Open\u{2026}", Cmd::OpenSessionBrowser, MenuViews::ALL),
            item("Profiles\u{2026}", Cmd::OpenProfiles, MenuViews::ALL),
            item("Save\u{2026}", Cmd::StartSaveSession, MenuViews::SESSION),
            MenuEntry::Separator,
            item(
                "Session settings\u{2026}",
                Cmd::OpenSettings,
                MenuViews::SESSION,
            ),
            MenuEntry::Separator,
            item("Swap sides", Cmd::SwapSides, MenuViews::SESSION),
            item("Reload", Cmd::Reload, MenuViews::SESSION),
            item(
                "Capture snapshot\u{2026}",
                Cmd::CaptureSnapshot,
                MenuViews::DIR,
            ),
            item(
                "Snapshots\u{2026}",
                Cmd::OpenSnapshotBrowser,
                MenuViews::DIR,
            ),
            item("Go up", Cmd::GoUp, MenuViews::DIR),
            MenuEntry::Separator,
            item("Report\u{2026}", Cmd::OpenReport, MenuViews::DIR),
            item("Export patch\u{2026}", Cmd::ExportPatch, MenuViews::TEXT),
            item("Apply patch\u{2026}", Cmd::ApplyPatch, MenuViews::TEXT),
            item("Info\u{2026}", Cmd::OpenSessionInfo, MenuViews::SESSION),
            MenuEntry::Separator,
            item("Close tab", Cmd::CloseTab, MenuViews::ALL),
            item(
                "Close all sessions",
                Cmd::CloseAllSessions,
                MenuViews::SESSION,
            ),
            MenuEntry::Separator,
            item("Save workspace", Cmd::SaveWorkspace, MenuViews::ALL),
            item("Restore workspace", Cmd::RestoreWorkspace, MenuViews::ALL),
            item("Quit", Cmd::Quit, MenuViews::ALL),
        ],
    },
    MenuDef {
        title: "File",
        accel: 'f',
        views: MenuViews::ALL,
        entries: &[
            item("Open entry", Cmd::OpenEntry, MenuViews::DIR),
            MenuEntry::Separator,
            // Per-entry transfers on the folder-view selection; a text
            // session has no entry selection, so these dim in the text
            // view and on the welcome screen.
            MenuEntry::SubMenu {
                label: "Copy",
                children: &[
                    item(
                        "Left to right",
                        Cmd::TransferExecute(
                            TransferOp::Copy,
                            TransferChoice::Left,
                        ),
                        MenuViews::DIR,
                    ),
                    item(
                        "Right to left",
                        Cmd::TransferExecute(
                            TransferOp::Copy,
                            TransferChoice::Right,
                        ),
                        MenuViews::DIR,
                    ),
                ],
            },
            MenuEntry::SubMenu {
                label: "Move",
                children: &[
                    item(
                        "Left to right",
                        Cmd::TransferExecute(
                            TransferOp::Move,
                            TransferChoice::Left,
                        ),
                        MenuViews::DIR,
                    ),
                    item(
                        "Right to left",
                        Cmd::TransferExecute(
                            TransferOp::Move,
                            TransferChoice::Right,
                        ),
                        MenuViews::DIR,
                    ),
                ],
            },
            MenuEntry::SubMenu {
                label: "Delete",
                children: &[
                    item(
                        "Left",
                        Cmd::TransferExecute(
                            TransferOp::Delete,
                            TransferChoice::Left,
                        ),
                        MenuViews::DIR,
                    ),
                    item(
                        "Right",
                        Cmd::TransferExecute(
                            TransferOp::Delete,
                            TransferChoice::Right,
                        ),
                        MenuViews::DIR,
                    ),
                    item(
                        "Both",
                        Cmd::TransferExecute(
                            TransferOp::Delete,
                            TransferChoice::Both,
                        ),
                        MenuViews::DIR,
                    ),
                ],
            },
        ],
    },
    MenuDef {
        title: "Edit",
        accel: 'e',
        views: MenuViews::TEXT,
        entries: &[
            // Content-level counterparts of the File-menu transfers:
            // they act on the selected line range of the source side
            // (issue #114), so they only exist in the text view. Copy
            // and Move address their source side ("Left to right"
            // copies the selection of the left file into the right
            // one); Delete names the side whose lines it drops.
            MenuEntry::SubMenu {
                label: "Copy",
                children: &[
                    item(
                        "Left to right",
                        Cmd::TextCopy(TextSide::Left),
                        MenuViews::TEXT,
                    ),
                    item(
                        "Right to left",
                        Cmd::TextCopy(TextSide::Right),
                        MenuViews::TEXT,
                    ),
                ],
            },
            MenuEntry::SubMenu {
                label: "Move",
                children: &[
                    item(
                        "Left to right",
                        Cmd::TextMove(TextSide::Left),
                        MenuViews::TEXT,
                    ),
                    item(
                        "Right to left",
                        Cmd::TextMove(TextSide::Right),
                        MenuViews::TEXT,
                    ),
                ],
            },
            MenuEntry::SubMenu {
                label: "Delete",
                children: &[
                    item(
                        "Left",
                        Cmd::TextDelete(TextSide::Left),
                        MenuViews::TEXT,
                    ),
                    item(
                        "Right",
                        Cmd::TextDelete(TextSide::Right),
                        MenuViews::TEXT,
                    ),
                ],
            },
        ],
    },
    MenuDef {
        title: "Sync",
        accel: 'y',
        views: MenuViews::DIR,
        entries: &[
            // Whole-comparison sync commands; labels state the transfer
            // direction (matching the Copy and Move sub-menus), so
            // "Left to right" updates or mirrors the right panel from
            // the left one.
            MenuEntry::SubMenu {
                label: "Update",
                children: &[
                    item("Right to left", Cmd::SyncUpdateLeft, MenuViews::DIR),
                    item(
                        "Left to right",
                        Cmd::SyncUpdateRight,
                        MenuViews::DIR,
                    ),
                    item("Both", Cmd::SyncBoth, MenuViews::DIR),
                ],
            },
            MenuEntry::SubMenu {
                label: "Mirror",
                children: &[
                    item("Right to left", Cmd::SyncRightLeft, MenuViews::DIR),
                    item("Left to right", Cmd::SyncLeftRight, MenuViews::DIR),
                ],
            },
        ],
    },
    MenuDef {
        title: "Search",
        accel: '/',
        views: MenuViews::ALL,
        entries: &[
            item("Find filename\u{2026}", Cmd::StartSearch, MenuViews::DIR),
            item("Next difference", Cmd::NextDiff, MenuViews::ALL),
            item("Previous difference", Cmd::PrevDiff, MenuViews::ALL),
        ],
    },
    MenuDef {
        title: "View",
        accel: 'v',
        // Both session views carry the menu: the folder view its expand and
        // status group, the text view the chunk group below.
        views: MenuViews::SESSION,
        entries: &[
            item("Expand directory", Cmd::ExpandDir, MenuViews::DIR),
            item("Collapse directory", Cmd::CollapseDir, MenuViews::DIR),
            item("Expand all", Cmd::ExpandAllDirs, MenuViews::DIR),
            item("Collapse all", Cmd::CollapseAllDirs, MenuViews::DIR),
            MenuEntry::Separator,
            item("Filter panel\u{2026}", Cmd::OpenFilterPanel, MenuViews::DIR),
            item("hidden items", Cmd::ToggleHidden, MenuViews::DIR),
            item(
                "equal items",
                Cmd::ToggleStatusFilter(StatusFilter::Equal),
                MenuViews::DIR,
            ),
            item(
                "different items",
                Cmd::ToggleStatusFilter(StatusFilter::Different),
                MenuViews::DIR,
            ),
            item(
                "left newer items",
                Cmd::ToggleStatusFilter(StatusFilter::LeftNewer),
                MenuViews::DIR,
            ),
            item(
                "right newer items",
                Cmd::ToggleStatusFilter(StatusFilter::RightNewer),
                MenuViews::DIR,
            ),
            item(
                "orphan items",
                Cmd::ToggleStatusFilter(StatusFilter::Orphans),
                MenuViews::DIR,
            ),
            item(
                "left-only items",
                Cmd::ToggleStatusFilter(StatusFilter::LeftOnly),
                MenuViews::DIR,
            ),
            item(
                "right-only items",
                Cmd::ToggleStatusFilter(StatusFilter::RightOnly),
                MenuViews::DIR,
            ),
            MenuEntry::Separator,
            // The text view's chunk group: the same toggles the `2`–`5`
            // keys run, with the dir group above dimmed there.
            item(
                "identical lines",
                Cmd::ToggleChunkFilter(ChunkFilter::Equal),
                MenuViews::TEXT,
            ),
            item(
                "changed lines",
                Cmd::ToggleChunkFilter(ChunkFilter::Different),
                MenuViews::TEXT,
            ),
            item(
                "left-only lines",
                Cmd::ToggleChunkFilter(ChunkFilter::LeftOnly),
                MenuViews::TEXT,
            ),
            item(
                "right-only lines",
                Cmd::ToggleChunkFilter(ChunkFilter::RightOnly),
                MenuViews::TEXT,
            ),
            item("Show all", Cmd::ShowAllFilters, MenuViews::SESSION),
        ],
    },
    MenuDef {
        title: "Options",
        accel: 'o',
        views: MenuViews::DIR,
        entries: &[
            item(
                "Compare content on/off",
                Cmd::ToggleCompareContent,
                MenuViews::DIR,
            ),
            item(
                "Follow links on/off",
                Cmd::ToggleFollowLinks,
                MenuViews::DIR,
            ),
            MenuEntry::Separator,
            // The global `cp`-like copy defaults; `item_label` renders them
            // as `Preserve …`/`Don't preserve …` state verbs, and toggling
            // persists to the shared `config.toml`.
            item("links", Cmd::ToggleCopyPreserveLinks, MenuViews::DIR),
            item("mode", Cmd::ToggleCopyPreserveMode, MenuViews::DIR),
            item(
                "timestamps",
                Cmd::ToggleCopyPreserveTimestamps,
                MenuViews::DIR,
            ),
        ],
    },
    MenuDef {
        title: "Help",
        accel: 'h',
        views: MenuViews::ALL,
        entries: &[
            item("Toggle help bar", Cmd::ToggleHelp, MenuViews::ALL),
            item("Keyboard shortcuts", Cmd::ToggleShortcuts, MenuViews::ALL),
        ],
    },
];

/// Number of menus on the bar.
pub fn count() -> usize {
    MENUS.len()
}

/// Bar indices (into [`MENUS`]) of the menus shown for `view` (`None` is
/// the welcome screen, which shows the full bar).
pub fn bar_indices(view: Option<MenuView>) -> Vec<usize> {
    bar_indices_in(MENUS, view)
}

fn bar_indices_in(menus: &[MenuDef], view: Option<MenuView>) -> Vec<usize> {
    menus
        .iter()
        .enumerate()
        .filter_map(|(index, def)| def.shows_in(view).then_some(index))
        .collect()
}

/// The dropdown label of `item`, resolved against the active session's
/// display filters, its text chunk show-mask and the app's global copy
/// defaults.
///
/// Visibility toggle items read `Show …` while their group is filtered
/// out and `Hide …` while it is shown (a partial umbrella — one sub-bit
/// shown, its sibling hidden — counts as filtered out). The copy-default
/// toggles follow the same "label names the action" rule: they read
/// `Don't preserve …` while the global default preserves and `Preserve …`
/// while it does not. Every other item renders its static label. Without
/// the state a toggle reads (`display` / `chunks` is `None` on a view that
/// has none) the toggles advertise `Show …`, matching their dimmed no-op
/// state.
pub fn item_label(
    item: &MenuItemDef,
    display: Option<&DisplayFilters>,
    chunks: Option<ChunkStatus>,
    copy: &CopyOptions,
) -> String {
    let preserved = match item.cmd {
        Cmd::ToggleCopyPreserveLinks => Some(copy.preserve_links),
        Cmd::ToggleCopyPreserveMode => Some(copy.preserve_mode),
        Cmd::ToggleCopyPreserveTimestamps => Some(copy.preserve_timestamps),
        _ => None,
    };
    if let Some(preserved) = preserved {
        let verb = if preserved {
            "Don't preserve"
        } else {
            "Preserve"
        };
        return format!("{verb} {}", item.label);
    }
    let shown = match item.cmd {
        Cmd::ToggleHidden => display.is_some_and(|d| d.show_hidden),
        Cmd::ToggleStatusFilter(filter) => {
            display.is_some_and(|d| filter.is_shown(d.show_statuses))
        }
        Cmd::ToggleChunkFilter(filter) => {
            chunks.is_some_and(|c| filter.is_shown(c))
        }
        _ => return item.label.to_string(),
    };
    format!("{} {}", if shown { "Hide" } else { "Show" }, item.label)
}

/// Return the menu with the given bar index, if it exists.
pub fn menu_at(bar_index: usize) -> Option<&'static MenuDef> {
    MENUS.get(bar_index)
}

/// Index of the menu whose accelerator is `c` (case-insensitive).
///
/// Used by the shell's `Esc`-prefix fallback (`Esc s` as a stand-in for
/// `Alt+S`) in terminals that cannot report the Alt modifier.
pub fn menu_index_by_accel(c: char) -> Option<usize> {
    MENUS.iter().position(|m| m.accel.eq_ignore_ascii_case(&c))
}

/// The open menu of the menu bar.
///
/// `None` in [`crate::state::AppState::menu`] means no dropdown is open;
/// `Some` means the dropdown of `bar_index` is open with entry `item`
/// highlighted. While `sub` is `Some`, the submenu flyout of that entry is
/// open with child `sub` highlighted. The App shell treats an open menu as
/// owning the keyboard, exactly like a modal input layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuState {
    /// Index of the open menu on the bar.
    pub bar_index: usize,
    /// Index of the highlighted entry in that menu's dropdown.
    pub item: usize,
    /// Index of the highlighted child in the open submenu flyout, `None`
    /// while no flyout is open.
    pub sub: Option<usize>,
}

impl MenuState {
    /// Open the menu at `bar_index` with its first selectable entry
    /// highlighted; `None` for an unknown index.
    pub fn open(bar_index: usize) -> Option<Self> {
        open_in(MENUS, bar_index)
    }

    /// The definition of the open menu.
    pub fn menu(&self) -> Option<&'static MenuDef> {
        menu_at(self.bar_index)
    }

    /// The highlighted top-level dropdown entry, regardless of whether a
    /// submenu flyout is open below it.
    pub fn current_entry(&self) -> Option<&'static MenuEntry> {
        self.menu()?.entries.get(self.item)
    }

    /// The children of the highlighted submenu parent, `None` when that
    /// row is not a parent. Callers gate on [`Self::sub`] to know whether
    /// the flyout is actually open.
    pub fn sub_entries(&self) -> Option<&'static [MenuEntry]> {
        self.current_entry()?.children()
    }

    /// The highlighted command leaf, if the state addresses one. Returns
    /// `None` on separators and on a submenu parent whose flyout is not
    /// open yet.
    pub fn current(&self) -> Option<&'static MenuItemDef> {
        current_in(MENUS, self)
    }

    /// Move the item highlight by `delta`, skipping separators and
    /// wrapping at both ends. While a submenu flyout is open, the
    /// highlight moves within its children instead.
    pub fn move_item(&mut self, delta: isize) {
        move_item_in(MENUS, self, delta);
    }

    /// Open the submenu flyout of the highlighted parent row; `false`
    /// when that row has no children or the flyout is already open.
    pub fn enter_submenu(&mut self) -> bool {
        enter_submenu_in(MENUS, self)
    }

    /// Close the open submenu flyout; `false` when none was open.
    pub fn leave_submenu(&mut self) -> bool {
        self.sub.take().is_some()
    }

    /// Switch to the next (`delta > 0`) or previous menu in `bar` (the
    /// bar indices of the current view, from [`bar_indices`]), wrapping
    /// around the bar, and highlight its first selectable entry.
    pub fn switch_menu(&mut self, delta: isize, bar: &[usize]) {
        switch_menu_in(MENUS, self, delta, bar);
    }
}

fn open_in(menus: &'static [MenuDef], bar_index: usize) -> Option<MenuState> {
    let def = menus.get(bar_index)?;
    Some(MenuState {
        bar_index,
        item: first_selectable(def.entries).unwrap_or(0),
        sub: None,
    })
}

fn current_in(
    menus: &'static [MenuDef],
    menu: &MenuState,
) -> Option<&'static MenuItemDef> {
    let def = menus.get(menu.bar_index)?;
    let entry = def.entries.get(menu.item)?;
    let entry = match menu.sub {
        Some(sub) => entry.children()?.get(sub)?,
        None => entry,
    };
    match entry {
        MenuEntry::Item(item) => Some(item),
        _ => None,
    }
}

fn move_item_in(
    menus: &'static [MenuDef],
    menu: &mut MenuState,
    delta: isize,
) {
    let Some(def) = menus.get(menu.bar_index) else {
        return;
    };
    if let Some(sub) = menu.sub {
        if let Some(children) =
            def.entries.get(menu.item).and_then(MenuEntry::children)
        {
            menu.sub = Some(step(children, sub, delta));
            return;
        }
        // The highlighted row no longer has a flyout; drop the stale one
        // and navigate the dropdown itself.
        menu.sub = None;
    }
    menu.item = step(def.entries, menu.item, delta);
}

fn enter_submenu_in(menus: &'static [MenuDef], menu: &mut MenuState) -> bool {
    if menu.sub.is_some() {
        return false;
    }
    let Some(def) = menus.get(menu.bar_index) else {
        return false;
    };
    let Some(children) =
        def.entries.get(menu.item).and_then(MenuEntry::children)
    else {
        return false;
    };
    menu.sub = Some(first_selectable(children).unwrap_or(0));
    true
}

fn switch_menu_in(
    menus: &'static [MenuDef],
    menu: &mut MenuState,
    delta: isize,
    bar: &[usize],
) {
    if bar.is_empty() {
        return;
    }
    menu.bar_index = match bar.iter().position(|&i| i == menu.bar_index) {
        Some(pos) => {
            bar[(pos as isize + delta).rem_euclid(bar.len() as isize) as usize]
        }
        // The bar no longer contains the open menu (its view changed
        // while the dropdown was open); snap back to its first slot.
        None => bar[0],
    };
    menu.item = menus
        .get(menu.bar_index)
        .and_then(|def| first_selectable(def.entries))
        .unwrap_or(0);
    menu.sub = None;
}

fn first_selectable(entries: &[MenuEntry]) -> Option<usize> {
    entries.iter().position(MenuEntry::selectable)
}

/// Advance a highlight by `delta` selectable entries, wrapping around and
/// skipping separators.
fn step(entries: &[MenuEntry], from: usize, delta: isize) -> usize {
    let selectable = entries.iter().filter(|e| e.selectable()).count();
    if selectable == 0 {
        return from;
    }
    // A negative `delta` is equivalent to walking forward its remainder
    // modulo the selectable count, so one forward loop covers both.
    let steps = delta.rem_euclid(selectable as isize);
    let mut index = from % entries.len();
    for _ in 0..steps {
        loop {
            index = (index + 1) % entries.len();
            if entries[index].selectable() {
                break;
            }
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use cocomo_lib::DirEntryStatus;

    use super::*;
    use crate::state::TransferTarget;

    /// Synthetic table exercising separators, submenus, and view masks.
    /// The navigation cores resolve against an injected table so the state
    /// machine is tested independently from the real [`MENUS`] table.
    static TEST_MENUS: &[MenuDef] = &[
        MenuDef {
            title: "Alpha",
            accel: 'a',
            views: MenuViews::ALL,
            entries: &[
                item("a one", Cmd::Quit, MenuViews::ALL),
                MenuEntry::Separator,
                MenuEntry::SubMenu {
                    label: "group",
                    children: &[
                        item("g dir", Cmd::CloseTab, MenuViews::DIR),
                        item("g all", Cmd::ToggleHelp, MenuViews::ALL),
                    ],
                },
                MenuEntry::Separator,
                item("a two", Cmd::ToggleShortcuts, MenuViews::ALL),
            ],
        },
        MenuDef {
            title: "Beta",
            accel: 'b',
            views: MenuViews::DIR,
            entries: &[item("b one", Cmd::MenuClose, MenuViews::ALL)],
        },
    ];

    /// The leaf with `cmd`, panicking when `entries` do not list it.
    fn leaf(entries: &[MenuEntry], cmd: Cmd) -> MenuItemDef {
        entries
            .iter()
            .find_map(|entry| match entry {
                MenuEntry::Item(item) if item.cmd == cmd => Some(*item),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no item for {cmd:?}"))
    }

    /// Whether any top-level entry is the leaf `cmd`.
    fn lists(entries: &[MenuEntry], cmd: Cmd) -> bool {
        entries.iter().any(|entry| entry.cmd() == Some(cmd))
    }

    /// The children of the submenu parent with `label`, panicking when
    /// `entries` do not list it.
    fn submenu(
        entries: &'static [MenuEntry],
        label: &str,
    ) -> &'static [MenuEntry] {
        entries
            .iter()
            .find_map(|entry| match entry {
                MenuEntry::SubMenu { label: l, children } if *l == label => {
                    Some(*children)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no submenu {label}"))
    }

    fn check_labels(entries: &[MenuEntry]) {
        for entry in entries {
            match entry {
                MenuEntry::Item(item) => assert!(!item.label.is_empty()),
                MenuEntry::SubMenu { label, children } => {
                    assert!(!label.is_empty());
                    assert!(
                        !children.is_empty(),
                        "submenu {label} lists no children"
                    );
                    check_labels(children);
                }
                MenuEntry::Separator => {}
            }
        }
    }

    #[test]
    fn menu_bar_is_wellformed() {
        assert!(!MENUS.is_empty());
        let mut accels: Vec<(char, &str)> = Vec::new();
        for menu in MENUS {
            assert!(!menu.title.is_empty());
            assert!(
                !menu.entries.is_empty(),
                "menu {} lists no entries",
                menu.title
            );
            assert!(
                menu.entries.iter().any(MenuEntry::selectable),
                "menu {} lists no selectable entry",
                menu.title
            );
            check_labels(menu.entries);
            assert!(
                accels.iter().all(|(a, _)| *a != menu.accel),
                "menus {} and {} share the accel {}",
                accels
                    .iter()
                    .find(|(a, _)| *a == menu.accel)
                    .map(|(_, t)| *t)
                    .unwrap_or_default(),
                menu.title,
                menu.accel
            );
            accels.push((menu.accel, menu.title));
        }
    }

    #[test]
    fn session_menu_lists_the_lifecycle_commands() {
        let sessions = MENUS
            .iter()
            .find(|m| m.title == "Session")
            .expect("no Session menu");
        // The new-comparison prompt and the open browser work from every
        // view; the rest of the lifecycle tools need a session, and the
        // report needs a folder session.
        for cmd in [
            Cmd::StartNewSession,
            Cmd::OpenSessionBrowser,
            Cmd::StartSaveSession,
            Cmd::OpenSettings,
            Cmd::SwapSides,
            Cmd::Reload,
            Cmd::GoUp,
            Cmd::OpenSessionInfo,
            Cmd::CloseTab,
            Cmd::SaveWorkspace,
            Cmd::RestoreWorkspace,
            Cmd::Quit,
        ] {
            assert!(
                lists(sessions.entries, cmd),
                "Session menu misses the {cmd:?} item",
            );
        }
        let report = leaf(sessions.entries, Cmd::OpenReport);
        assert!(
            report
                .available(Some(MenuView::Dir), &TransferMenuState::default())
        );
        assert!(
            !report.available(
                Some(MenuView::Text),
                &TransferMenuState::default()
            )
        );
        // Export patch is the text-view counterpart of the report: it
        // dims in the folder view and on the welcome screen.
        let export_patch = leaf(sessions.entries, Cmd::ExportPatch);
        assert!(
            export_patch.available(
                Some(MenuView::Text),
                &TransferMenuState::default()
            )
        );
        assert!(
            !export_patch
                .available(Some(MenuView::Dir), &TransferMenuState::default())
        );
        assert!(!export_patch.available(None, &TransferMenuState::default()));
        // Apply patch mirrors the export item's availability exactly.
        let apply_patch = leaf(sessions.entries, Cmd::ApplyPatch);
        assert!(
            apply_patch.available(
                Some(MenuView::Text),
                &TransferMenuState::default()
            )
        );
        assert!(
            !apply_patch
                .available(Some(MenuView::Dir), &TransferMenuState::default())
        );
        assert!(!apply_patch.available(None, &TransferMenuState::default()));
        // Swap sides, reload, save, the settings dialog, the info modal,
        // and close-all run in either session view but stay dimmed on the
        // welcome screen (where there is nothing to save, configure, or
        // close).
        for cmd in [
            Cmd::StartSaveSession,
            Cmd::OpenSettings,
            Cmd::SwapSides,
            Cmd::Reload,
            Cmd::OpenSessionInfo,
            Cmd::CloseAllSessions,
        ] {
            let entry = leaf(sessions.entries, cmd);
            assert!(entry.available(
                Some(MenuView::Dir),
                &TransferMenuState::default()
            ));
            assert!(entry.available(
                Some(MenuView::Text),
                &TransferMenuState::default()
            ));
            assert!(
                !entry.available(None, &TransferMenuState::default()),
                "{cmd:?} must stay dimmed on the welcome screen"
            );
        }
        // Go up is a folder-view command: it stays lit in the dir view
        // and dims in the text view and on the welcome screen.
        let go_up = leaf(sessions.entries, Cmd::GoUp);
        assert!(
            go_up
                .available(Some(MenuView::Dir), &TransferMenuState::default())
        );
        assert!(
            !go_up.available(
                Some(MenuView::Text),
                &TransferMenuState::default()
            )
        );
        assert!(!go_up.available(None, &TransferMenuState::default()));
        // The File menu no longer carries Go up.
        let file = MENUS
            .iter()
            .find(|m| m.title == "File")
            .expect("no File menu");
        assert!(!lists(file.entries, Cmd::GoUp));
        // The workspace commands run everywhere: saving without an open
        // session is a harmless no-op, and restoring is exactly what the
        // welcome screen is for.
        for cmd in [Cmd::SaveWorkspace, Cmd::RestoreWorkspace] {
            let entry = leaf(sessions.entries, cmd);
            assert!(entry.available(
                Some(MenuView::Dir),
                &TransferMenuState::default()
            ));
            assert!(entry.available(
                Some(MenuView::Text),
                &TransferMenuState::default()
            ));
            assert!(
                entry.available(None, &TransferMenuState::default()),
                "{cmd:?} must also run from the welcome screen"
            );
        }
        // The new-comparison prompt and the open browser are app-level:
        // both also run from the welcome screen, where creating the first
        // session is exactly what the user is there for.
        for cmd in [Cmd::StartNewSession, Cmd::OpenSessionBrowser] {
            let entry = leaf(sessions.entries, cmd);
            assert!(
                entry.available(None, &TransferMenuState::default()),
                "{cmd:?} must also run from the welcome screen"
            );
        }
    }

    #[test]
    fn file_menu_lists_the_reconcile_submenus() {
        let file = MENUS
            .iter()
            .find(|m| m.title == "File")
            .expect("no File menu");
        let transfers: [(&str, &[Cmd]); 3] = [
            (
                "Copy",
                &[
                    Cmd::TransferExecute(
                        TransferOp::Copy,
                        TransferChoice::Left,
                    ),
                    Cmd::TransferExecute(
                        TransferOp::Copy,
                        TransferChoice::Right,
                    ),
                ],
            ),
            (
                "Move",
                &[
                    Cmd::TransferExecute(
                        TransferOp::Move,
                        TransferChoice::Left,
                    ),
                    Cmd::TransferExecute(
                        TransferOp::Move,
                        TransferChoice::Right,
                    ),
                ],
            ),
            (
                "Delete",
                &[
                    Cmd::TransferExecute(
                        TransferOp::Delete,
                        TransferChoice::Left,
                    ),
                    Cmd::TransferExecute(
                        TransferOp::Delete,
                        TransferChoice::Right,
                    ),
                    Cmd::TransferExecute(
                        TransferOp::Delete,
                        TransferChoice::Both,
                    ),
                ],
            ),
        ];
        for (parent, cmds) in transfers {
            let children = submenu(file.entries, parent);
            // Copy and Move address their source side ("Left to right",
            // "Right to left"); Delete also offers "Both".
            assert_eq!(children.len(), cmds.len(), "submenu {parent}");
            for cmd in cmds {
                assert!(
                    lists(children, *cmd),
                    "submenu {parent} misses the transfer {cmd:?}",
                );
            }
            assert_eq!(
                leaf(children, cmds[0]).label,
                if parent == "Delete" {
                    "Left"
                } else {
                    "Left to right"
                },
            );
        }
    }

    #[test]
    fn edit_menu_lists_the_content_submenus() {
        let edit = MENUS
            .iter()
            .find(|m| m.title == "Edit")
            .expect("no Edit menu");
        let ops: [(&str, &[Cmd]); 3] = [
            (
                "Copy",
                &[
                    Cmd::TextCopy(TextSide::Left),
                    Cmd::TextCopy(TextSide::Right),
                ],
            ),
            (
                "Move",
                &[
                    Cmd::TextMove(TextSide::Left),
                    Cmd::TextMove(TextSide::Right),
                ],
            ),
            (
                "Delete",
                &[
                    Cmd::TextDelete(TextSide::Left),
                    Cmd::TextDelete(TextSide::Right),
                ],
            ),
        ];
        for (parent, cmds) in ops {
            let children = submenu(edit.entries, parent);
            // Copy and Move address their source side ("Left to right"
            // applies the left selection to the right file); Delete
            // names the side whose lines it drops.
            assert_eq!(children.len(), cmds.len(), "submenu {parent}");
            for cmd in cmds {
                assert!(
                    lists(children, *cmd),
                    "submenu {parent} misses the content op {cmd:?}",
                );
            }
            assert_eq!(
                leaf(children, cmds[0]).label,
                if parent == "Delete" {
                    "Left"
                } else {
                    "Left to right"
                },
            );
            // Content ops address lines of a text diff: they light up
            // only in the text view.
            for cmd in cmds {
                let entry = leaf(children, *cmd);
                assert!(
                    entry.available(
                        Some(MenuView::Text),
                        &TransferMenuState::default()
                    ),
                    "{cmd:?} must run in the text view"
                );
                assert!(
                    !entry.available(
                        Some(MenuView::Dir),
                        &TransferMenuState::default()
                    ),
                    "{cmd:?} must stay dimmed in the folder view"
                );
                assert!(
                    !entry.available(None, &TransferMenuState::default()),
                    "{cmd:?} must stay dimmed on the welcome screen"
                );
            }
        }
    }

    #[test]
    fn sync_menu_lists_the_direction_labeled_submenus() {
        let sync = MENUS
            .iter()
            .find(|m| m.title == "Sync")
            .expect("no Sync menu");
        let update = submenu(sync.entries, "Update");
        for cmd in [Cmd::SyncUpdateLeft, Cmd::SyncUpdateRight, Cmd::SyncBoth] {
            assert!(
                lists(update, cmd),
                "Update submenu misses the command {cmd:?}",
            );
        }
        // Sync submenu items state the transfer direction (matching
        // the Copy and Move sub-menus): "Left to right" updates or
        // mirrors the right panel from the left one.
        assert_eq!(leaf(update, Cmd::SyncUpdateRight).label, "Left to right");
        assert_eq!(leaf(update, Cmd::SyncUpdateLeft).label, "Right to left");
        assert_eq!(leaf(update, Cmd::SyncBoth).label, "Both");
        let mirror = submenu(sync.entries, "Mirror");
        assert_eq!(leaf(mirror, Cmd::SyncLeftRight).label, "Left to right");
        assert_eq!(leaf(mirror, Cmd::SyncRightLeft).label, "Right to left");
    }

    #[test]
    fn search_menu_lists_find_and_difference_commands() {
        let search = MENUS
            .iter()
            .find(|m| m.title == "Search")
            .expect("no Search menu");
        for cmd in [Cmd::StartSearch, Cmd::NextDiff, Cmd::PrevDiff] {
            assert!(
                lists(search.entries, cmd),
                "Search menu misses the {cmd:?} item",
            );
        }
    }

    #[test]
    fn options_menu_lists_content_and_copy_toggles() {
        let options = MENUS
            .iter()
            .find(|m| m.title == "Options")
            .expect("no Options menu");
        assert!(
            lists(options.entries, Cmd::ToggleCompareContent),
            "Options menu misses the content toggle",
        );
        assert!(
            lists(options.entries, Cmd::ToggleFollowLinks),
            "Options menu misses the Follow links toggle",
        );
        for cmd in [
            Cmd::ToggleCopyPreserveLinks,
            Cmd::ToggleCopyPreserveMode,
            Cmd::ToggleCopyPreserveTimestamps,
        ] {
            assert!(
                lists(options.entries, cmd),
                "Options menu misses the {cmd:?} item",
            );
        }
    }

    #[test]
    fn view_menu_lists_the_tree_commands() {
        let view = MENUS
            .iter()
            .find(|m| m.title == "View")
            .expect("no View menu");
        for cmd in [
            Cmd::ExpandDir,
            Cmd::CollapseDir,
            Cmd::ExpandAllDirs,
            Cmd::CollapseAllDirs,
        ] {
            assert!(
                lists(view.entries, cmd),
                "View menu misses the {cmd:?} item",
            );
        }
    }

    #[test]
    fn view_menu_lists_every_visibility_command() {
        let view = MENUS
            .iter()
            .find(|m| m.title == "View")
            .expect("no View menu");
        for cmd in [
            Cmd::OpenFilterPanel,
            Cmd::ToggleHidden,
            Cmd::ToggleStatusFilter(StatusFilter::Equal),
            Cmd::ToggleStatusFilter(StatusFilter::Different),
            Cmd::ToggleStatusFilter(StatusFilter::LeftNewer),
            Cmd::ToggleStatusFilter(StatusFilter::RightNewer),
            Cmd::ToggleStatusFilter(StatusFilter::Orphans),
            Cmd::ToggleStatusFilter(StatusFilter::LeftOnly),
            Cmd::ToggleStatusFilter(StatusFilter::RightOnly),
            Cmd::ShowAllFilters,
        ] {
            assert!(
                lists(view.entries, cmd),
                "View menu misses the {cmd:?} item",
            );
        }
    }

    #[test]
    fn view_menu_carries_the_chunk_group_for_the_text_view() {
        let view = MENUS
            .iter()
            .find(|m| m.title == "View")
            .expect("no View menu");
        // The View menu itself shows on both session views so the chunk
        // toggles are reachable on a text tab.
        assert!(view.shows_in(Some(MenuView::Text)));
        let none = TransferMenuState::default();
        for filter in ChunkFilter::ALL {
            let item = leaf(view.entries, Cmd::ToggleChunkFilter(filter));
            assert!(item.available(Some(MenuView::Text), &none));
            // The chunk group is text-only, like the folder group is
            // folder-only.
            assert!(!item.available(Some(MenuView::Dir), &none));
        }
        // The folder group dims out on a text tab, while Show all works on
        // both views.
        let expand = leaf(view.entries, Cmd::ExpandDir);
        assert!(!expand.available(Some(MenuView::Text), &none));
        let show_all = leaf(view.entries, Cmd::ShowAllFilters);
        assert!(show_all.available(Some(MenuView::Text), &none));
        assert!(show_all.available(Some(MenuView::Dir), &none));
    }

    #[test]
    fn chunk_items_switch_between_show_and_hide() {
        let view = MENUS
            .iter()
            .find(|m| m.title == "View")
            .expect("no View menu");
        let identical =
            leaf(view.entries, Cmd::ToggleChunkFilter(ChunkFilter::Equal));
        let copy = CopyOptions::default();
        assert_eq!(
            item_label(&identical, None, Some(ChunkStatus::ALL), &copy),
            "Hide identical lines"
        );
        let no_equal = ChunkStatus::ALL - ChunkStatus::EQUAL;
        assert_eq!(
            item_label(&identical, None, Some(no_equal), &copy),
            "Show identical lines"
        );
        // A folder session has no mask, so the item advertises showing.
        assert_eq!(
            item_label(&identical, None, None, &copy),
            "Show identical lines"
        );
        // The folder toggles are unaffected by the chunk mask.
        let hidden = leaf(view.entries, Cmd::ToggleHidden);
        assert_eq!(
            item_label(&hidden, None, Some(ChunkStatus::ALL), &copy),
            "Show hidden items"
        );
    }

    #[test]
    fn view_items_switch_between_show_and_hide() {
        let view = MENUS
            .iter()
            .find(|m| m.title == "View")
            .expect("no View menu");
        let hidden = leaf(view.entries, Cmd::ToggleHidden);
        let different = leaf(
            view.entries,
            Cmd::ToggleStatusFilter(StatusFilter::Different),
        );

        // Shown groups offer "Hide …", hidden ones "Show …".
        let all = DisplayFilters::all();
        let copy = CopyOptions::default();
        assert_eq!(
            item_label(&hidden, Some(&all), None, &copy),
            "Hide hidden items"
        );
        assert_eq!(
            item_label(&different, Some(&all), None, &copy),
            "Hide different items"
        );
        let off = DisplayFilters {
            show_statuses: DirEntryStatus::all(),
            show_hidden: false,
            suppress_content_filters: false,
        };
        assert_eq!(
            item_label(&hidden, Some(&off), None, &copy),
            "Show hidden items"
        );

        // A partial umbrella reads unchecked, so the item offers "Show".
        let partial = DisplayFilters {
            show_statuses: DirEntryStatus::all() - DirEntryStatus::RightNewer,
            show_hidden: true,
            suppress_content_filters: false,
        };
        assert_eq!(
            item_label(&different, Some(&partial), None, &copy),
            "Show different items"
        );

        // Static items keep their label; without a session the toggles
        // advertise "Show".
        let open = leaf(view.entries, Cmd::OpenFilterPanel);
        assert_eq!(
            item_label(&open, None, None, &copy),
            "Filter panel\u{2026}"
        );
        assert_eq!(
            item_label(&hidden, None, None, &copy),
            "Show hidden items"
        );
    }

    #[test]
    fn copy_items_switch_between_preserve_and_dont_preserve() {
        let options = MENUS
            .iter()
            .find(|m| m.title == "Options")
            .expect("no Options menu");
        let links = leaf(options.entries, Cmd::ToggleCopyPreserveLinks);
        let mode = leaf(options.entries, Cmd::ToggleCopyPreserveMode);
        let timestamps =
            leaf(options.entries, Cmd::ToggleCopyPreserveTimestamps);

        // The label names the action the item performs, i.e. the opposite
        // of the current default.
        let on = CopyOptions {
            preserve_links: true,
            preserve_mode: false,
            preserve_timestamps: true,
            ..CopyOptions::default()
        };
        assert_eq!(
            item_label(&links, None, None, &on),
            "Don't preserve links"
        );
        assert_eq!(item_label(&mode, None, None, &on), "Preserve mode");
        assert_eq!(
            item_label(&timestamps, None, None, &on),
            "Don't preserve timestamps"
        );
        let off = CopyOptions {
            preserve_links: false,
            preserve_mode: true,
            preserve_timestamps: false,
            ..CopyOptions::default()
        };
        assert_eq!(item_label(&links, None, None, &off), "Preserve links");
        assert_eq!(item_label(&mode, None, None, &off), "Don't preserve mode");
        assert_eq!(
            item_label(&timestamps, None, None, &off),
            "Preserve timestamps"
        );
    }

    #[test]
    fn help_menu_lists_both_help_entry_points() {
        let help = MENUS
            .iter()
            .find(|m| m.title == "Help")
            .expect("no Help menu");
        for cmd in [Cmd::ToggleHelp, Cmd::ToggleShortcuts] {
            assert!(
                lists(help.entries, cmd),
                "Help menu misses the {cmd:?} item",
            );
        }
    }

    #[test]
    fn open_rejects_unknown_menus() {
        assert!(MenuState::open(MENUS.len()).is_none());
        assert_eq!(
            MenuState::open(0),
            Some(MenuState {
                bar_index: 0,
                item: 0,
                sub: None,
            })
        );
    }

    #[test]
    fn every_accel_resolves_to_its_menu() {
        for (index, menu) in MENUS.iter().enumerate() {
            assert_eq!(menu_index_by_accel(menu.accel), Some(index));
            assert_eq!(
                menu_index_by_accel(menu.accel.to_ascii_uppercase()),
                Some(index)
            );
        }
        assert_eq!(menu_index_by_accel('x'), None);
    }

    #[test]
    fn item_navigation_wraps_at_both_ends() {
        let sessions =
            MENUS.iter().position(|m| m.title == "Session").unwrap();
        // The wrap counts selectable entries, while `item` addresses
        // entry indices (the Session menu has separators), so the
        // expectations look up the selectable entry indices.
        let entries = &menu_at(sessions).unwrap().entries;
        let selectable: Vec<usize> = (0..entries.len())
            .filter(|&i| entries[i].selectable())
            .collect();
        let mut menu = MenuState::open(sessions).unwrap();
        // One step up from the first item lands on the last one.
        menu.move_item(-1);
        assert_eq!(menu.item, *selectable.last().unwrap());
        // And back down wraps to the first.
        menu.move_item(1);
        assert_eq!(menu.item, selectable[0]);
        // Large deltas wrap modulo the selectable item count.
        menu.move_item(selectable.len() as isize);
        assert_eq!(menu.item, selectable[0]);
        menu.move_item(selectable.len() as isize + 2);
        assert_eq!(menu.item, selectable[2 % selectable.len()]);
    }

    #[test]
    fn menu_navigation_wraps_and_resets_the_item() {
        let bar = bar_indices(None);
        let mut menu = MenuState::open(0).unwrap();
        menu.move_item(2);
        assert_ne!(menu.item, 0);
        menu.switch_menu(1, &bar);
        assert_eq!(menu.bar_index, 1);
        assert_eq!(menu.item, 0);
        menu.switch_menu(-2, &bar);
        assert_eq!(menu.bar_index, count() - 1);
        assert_eq!(menu.item, 0);
    }

    #[test]
    fn current_addresses_the_highlighted_item() {
        let menu = MenuState::open(0).unwrap();
        let MenuEntry::Item(first) = MENUS[0].entries[0] else {
            panic!("first Session entry is not a leaf");
        };
        assert_eq!(menu.current().copied(), Some(first));
        let mut menu = menu;
        menu.move_item(1);
        let MenuEntry::Item(second) = MENUS[0].entries[1] else {
            panic!("second Session entry is not a leaf");
        };
        assert_eq!(menu.current().copied(), Some(second));
    }

    #[test]
    fn separators_are_skipped_by_navigation() {
        let mut menu = open_in(TEST_MENUS, 0).unwrap();
        assert_eq!(menu.item, 0);
        move_item_in(TEST_MENUS, &mut menu, 1);
        assert_eq!(menu.item, 2, "a separator row got highlighted");
        move_item_in(TEST_MENUS, &mut menu, 1);
        assert_eq!(menu.item, 4);
        // Wrapping past the last entry lands on the first selectable one.
        move_item_in(TEST_MENUS, &mut menu, 1);
        assert_eq!(menu.item, 0);
        // Backward stepping skips separators too.
        move_item_in(TEST_MENUS, &mut menu, -1);
        assert_eq!(menu.item, 4);
    }

    #[test]
    fn submenu_navigation_drives_the_flyout() {
        let mut menu = open_in(TEST_MENUS, 0).unwrap();
        menu.item = 2;
        // The parent row highlights but addresses no command.
        assert!(current_in(TEST_MENUS, &menu).is_none());
        assert!(enter_submenu_in(TEST_MENUS, &mut menu));
        assert_eq!(menu.sub, Some(0));
        assert_eq!(
            current_in(TEST_MENUS, &menu).map(|i| i.cmd),
            Some(Cmd::CloseTab)
        );
        // Stepping moves within the children only, wrapping at the ends.
        move_item_in(TEST_MENUS, &mut menu, 1);
        assert_eq!(menu.sub, Some(1));
        move_item_in(TEST_MENUS, &mut menu, 1);
        assert_eq!(menu.sub, Some(0));
        // A second enter is inert while the flyout is open.
        assert!(!enter_submenu_in(TEST_MENUS, &mut menu));
        // Leaving closes the flyout and reports whether one was open; the
        // parent row stays highlighted.
        assert!(menu.leave_submenu());
        assert!(!menu.leave_submenu());
        assert_eq!(menu.item, 2);
    }

    #[test]
    fn bar_composition_follows_the_view_mask() {
        assert_eq!(
            bar_indices_in(TEST_MENUS, Some(MenuView::Dir)),
            vec![0, 1]
        );
        assert_eq!(bar_indices_in(TEST_MENUS, Some(MenuView::Text)), vec![0]);
        // The welcome screen shows the full bar.
        assert_eq!(bar_indices_in(TEST_MENUS, None), vec![0, 1]);
        // The real table: Sync and Options are dir-only menus and Edit is
        // a text-only menu, so both tabs show a reduced bar. View carries
        // both views — its chunk group only exists on a text tab, so the
        // menu has to appear there.
        let full: Vec<usize> = (0..MENUS.len()).collect();
        assert_eq!(bar_indices(None), full);
        assert_eq!(
            bar_indices(Some(MenuView::Dir)),
            vec![0, 1, 3, 4, 5, 6, 7]
        );
        assert_eq!(bar_indices(Some(MenuView::Text)), vec![0, 1, 2, 4, 5, 7]);
    }

    #[test]
    fn switch_menu_stays_within_the_view_bar() {
        let mut menu = open_in(TEST_MENUS, 0).unwrap();
        // A one-menu bar cannot be left.
        switch_menu_in(TEST_MENUS, &mut menu, 1, &[0]);
        assert_eq!(menu.bar_index, 0);
        let bar = bar_indices_in(TEST_MENUS, Some(MenuView::Dir));
        switch_menu_in(TEST_MENUS, &mut menu, 1, &bar);
        assert_eq!(menu.bar_index, 1);
        switch_menu_in(TEST_MENUS, &mut menu, 1, &bar);
        assert_eq!(menu.bar_index, 0);
        // Switching closes an open submenu and highlights the first
        // selectable entry of the new menu.
        menu.item = 2;
        assert!(enter_submenu_in(TEST_MENUS, &mut menu));
        switch_menu_in(TEST_MENUS, &mut menu, 1, &bar);
        assert_eq!(menu.bar_index, 1);
        assert_eq!(menu.item, 0);
        assert_eq!(menu.sub, None);
    }

    #[test]
    fn items_are_available_only_in_their_views() {
        let MenuEntry::SubMenu { children, .. } = TEST_MENUS[0].entries[2]
        else {
            panic!("entry 2 is not a submenu");
        };
        let none = TransferMenuState::default();
        let dir_only = leaf(children, Cmd::CloseTab);
        assert!(dir_only.available(Some(MenuView::Dir), &none));
        assert!(!dir_only.available(Some(MenuView::Text), &none));
        // On the welcome screen only view-independent items stay lit.
        assert!(!dir_only.available(None, &none));
        let any_view = leaf(children, Cmd::ToggleHelp);
        assert!(any_view.available(Some(MenuView::Dir), &none));
        assert!(any_view.available(Some(MenuView::Text), &none));
        assert!(any_view.available(None, &none));
        // A submenu is available when at least one child is.
        let group = MenuEntry::SubMenu {
            label: "group",
            children,
        };
        assert!(group.available(Some(MenuView::Dir), &none));
        assert!(group.available(Some(MenuView::Text), &none));
    }

    #[test]
    fn transfer_items_need_a_selection_that_can_run_them() {
        let file = MENUS
            .iter()
            .find(|m| m.title == "File")
            .expect("no File menu");
        let copy_left = leaf(
            submenu(file.entries, "Copy"),
            Cmd::TransferExecute(TransferOp::Copy, TransferChoice::Left),
        );
        let copy_right = leaf(
            submenu(file.entries, "Copy"),
            Cmd::TransferExecute(TransferOp::Copy, TransferChoice::Right),
        );
        let delete_left = leaf(
            submenu(file.entries, "Delete"),
            Cmd::TransferExecute(TransferOp::Delete, TransferChoice::Left),
        );
        let delete_right = leaf(
            submenu(file.entries, "Delete"),
            Cmd::TransferExecute(TransferOp::Delete, TransferChoice::Right),
        );
        let view = Some(MenuView::Dir);
        // Without a selection no transfer command is available, so the
        // welcome screen dims every transfer submenu.
        let none = TransferMenuState::default();
        assert!(!copy_left.available(view, &none));
        assert!(!delete_right.available(view, &none));
        assert!(!submenu(file.entries, "Copy")[0].available(view, &none));
        // A left-only entry can be copied to the right and deleted on the
        // left, but nothing exists on the right to copy from or delete.
        let orphan = TransferMenuState::from_targets(&[TransferTarget {
            has_right: false,
            ..pair_target()
        }]);
        assert!(copy_left.available(view, &orphan));
        assert!(!copy_right.available(view, &orphan));
        assert!(delete_left.available(view, &orphan));
        assert!(!delete_right.available(view, &orphan));
        // The parent follows its children: it stays lit while one child
        // can run and dims once none of them can.
        let copy = MenuEntry::SubMenu {
            label: "Copy",
            children: submenu(file.entries, "Copy"),
        };
        assert!(copy.available(view, &orphan));
        let equal = TransferMenuState::from_targets(&[TransferTarget {
            is_equal: true,
            ..pair_target()
        }]);
        assert!(!copy.available(view, &equal));
        let delete = MenuEntry::SubMenu {
            label: "Delete",
            children: submenu(file.entries, "Delete"),
        };
        assert!(delete.available(view, &equal));
    }

    #[test]
    fn file_menu_transfers_are_dir_view_only() {
        // Per the design, the File-menu transfers act on the selection of
        // the folder view; a text session does not transfer its compared
        // files through them, so the items dim even for a selection that
        // could run them.
        let file = MENUS
            .iter()
            .find(|m| m.title == "File")
            .expect("no File menu");
        let runnable = TransferMenuState::from_targets(&[pair_target()]);
        for parent in ["Copy", "Move", "Delete"] {
            for child in submenu(file.entries, parent) {
                assert!(
                    child.available(Some(MenuView::Dir), &runnable),
                    "submenu {parent} dims a runnable transfer in the folder \
                     view"
                );
                assert!(
                    !child.available(Some(MenuView::Text), &runnable),
                    "submenu {parent} must dim in the text view"
                );
                assert!(
                    !child.available(None, &runnable),
                    "submenu {parent} must dim on the welcome screen"
                );
            }
        }
    }

    /// A pair present on both sides with differing content, so every
    /// transfer command has something to do.
    fn pair_target() -> TransferTarget {
        TransferTarget {
            name: "a".into(),
            rel_path: "a".into(),
            is_dir: false,
            has_left: true,
            has_right: true,
            same_side: false,
            name_conflict: false,
            is_equal: false,
            note: None,
        }
    }
}
