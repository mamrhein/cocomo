// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
// details please read the file LICENSE.TXT provided together
// with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Single comparison table for the folder compare view.
//!
//! Replaces the former two mirrored panes with one [`DataTable`] whose
//! columns read left-to-right as the left side's `Name`, `Size`,
//! `Modified`, an unlabeled status symbol, then the right side's `Name`,
//! `Size`, `Modified`. Above the table a base-dir bar shows the left
//! path on the leading edge and the right path on the trailing edge.
//! Rows alternate backgrounds (the table's `stripe`, themed by
//! `table_even`), and nested entries are indented with drawn tree guides
//! that run through the center of each entry's icon column. Columns are
//! not user-resizable: `Size` and `Modified` are measured to their
//! worst-case cell content, and the two `Name` columns split the
//! remaining width equally so the table always fills the viewport.
//!
//! [`AppState`] owns rows, expansion, selection, sort, and filters; the
//! [`FolderTableDelegate`] is a thin view over it and stores no data of
//! its own.

use cocomo_lib::{DirEntry, DirEntryStatus, Endpoint, format_size};
use gpui::{
    AnyElement, App, Bounds, Edges, Element, ElementId, Entity, ExternalPaths,
    Font, FontWeight, GlobalElementId, Hsla, InspectorElementId, IntoElement,
    LayoutId, Pixels, SharedString, Style, TestSupportExt as _, TextRun,
    Window,
    base::ElementExt as _,
    component::{
        ActiveTheme, FocusableExt as _, Sizable as _, Theme,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Input, InputState},
        menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
        spinner::Spinner,
        table::{Column, DataTable, TableDelegate, TableState},
        v_flex,
    },
    div, fill, point,
    prelude::*,
    px, relative, rems, size,
};

use crate::{
    color::{self, Side},
    log::{self, LogLevel},
    state::{AppState, MergeRowStatus, SortKey, TreeRow, entry_endpoints},
    ui::{
        CompareContentsHash, CompareContentsMeta, CopyFilename, CopyToFolder,
        CopyToLeft, CopyToOtherSide, CopyToRight, DeleteBothSide,
        DeleteLeftSide, DeleteRightSide, ExchangeEntry, ExcludeEntry,
        MoveToFolder, MoveToLeft, MoveToRight, NewFolder, OpenDirDiff,
        OpenFileDiff, OpenMerge, QuickCompare, RefreshSelection, RenameEntry,
        RevealInExplorer, SetBaseBoth, SetBaseLeft, SetBaseRight, SetSidePath,
        ShowAttributes, SyncMirrorLeft, SyncMirrorRight, SyncUpdateBoth,
        SyncUpdateLeft, SyncUpdateRight, ToggleIgnored, TouchEntry,
    },
};

/// Indentation per tree depth, in rems. Each depth level is one slot;
/// the entry's icon sits centered in the slot of its own level, so a
/// guide line drawn at a slot's center runs exactly beneath the ancestor
/// icons above.
const INDENT_REMS: f32 = 0.875;

/// Column keys, matched in [`FolderTableDelegate::render_td`].
const COL_NAME_L: &str = "name_l";
const COL_SIZE_L: &str = "size_l";
const COL_DATE_L: &str = "date_l";
const COL_STATUS: &str = "status";
const COL_NAME_R: &str = "name_r";
const COL_SIZE_R: &str = "size_r";
const COL_DATE_R: &str = "date_r";

/// Index of the left side's Name column.
const LEFT_NAME_IX: usize = 0;

/// Index of the right side's Name column. Together with
/// [`LEFT_NAME_IX`] these are the stretchable filler columns that make
/// the row content fill the table's width.
const RIGHT_NAME_IX: usize = 4;

/// Width of the table's trailing empty column, mirrored by
/// [`FolderTableDelegate::render_last_empty_col`] as its minimum.
pub(crate) const LAST_EMPTY_COL: Pixels = px(12.);

/// Comparison table row height, derived from the base font so
/// rem-scaled cell content never clips. Denser than the component
/// library's `xsmall` (26 px at the default rem) to fit more entries on
/// screen: `rems(1.5)`, i.e. 24 px at the default 16 px rem.
pub(crate) fn row_height(rem: Pixels) -> Pixels {
    px(rem.as_f32() * 1.5)
}

/// Total horizontal cell padding (left plus right) the table applies
/// inside every cell. Rem-derived so it tracks the rem-scaled content:
/// `rems(1.)`, i.e. 16 px at the default 16 px rem, mirroring the
/// component library's custom-`Size` cell padding (`sizing.rs`:
/// `table_cell_padding`'s 8 px on each side). Counted when sizing a
/// column to its text.
pub(crate) fn cell_pad_x(rem: Pixels) -> Pixels {
    px(rem.as_f32())
}

/// Vertical padding of the same cells. Tree guides extend by it above
/// and below the cell content so the lines run continuously from row to
/// row instead of breaking at each cell's padding. Rem-derived like
/// [`cell_pad_x`]: `rems(0.25)`, i.e. 4 px at the default rem.
pub(crate) fn cell_pad_y(rem: Pixels) -> Pixels {
    px(rem.as_f32() * 0.25)
}

/// The widest size text [`format_size`] can produce (four digits,
/// decimal point, digit, unit letter), one per unit, so the `Size`
/// column fits every unit the formatter may pick.
pub(crate) const WORST_SIZES: [&str; 4] =
    ["0000.0B", "0000.0K", "0000.0M", "0000.0G"];

/// The widest date text [`crate::ui::format_modified`] can produce
/// (`YYYY-MM-DD HH:MM:SS`).
pub(crate) const WORST_DATE: &str = "0000-00-00 00:00:00";

/// Render the folder comparison: the base-dir bar above the striped
/// comparison table.
///
/// `left_path` and `right_path` are the editable path fields; pressing
/// Enter in one reloads that side of the compared pair. Dropping a
/// folder onto the leading (trailing) half of the table repoints the
/// left (right) side.
pub(crate) fn render_folder_table(
    state: &Entity<AppState>,
    table_state: &Entity<TableState<FolderTableDelegate>>,
    left_path: &Entity<InputState>,
    right_path: &Entity<InputState>,
    rem: Pixels,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    // The base-dir bar's left half spans exactly the table's left group
    // (Name, Size, Modified) and its right half lines up with the
    // table's right group, with the status lane's width kept as a gap
    // between the two halves.
    let delegate = table_state.read(cx).delegate();
    let left_group = delegate.left_group_width();
    let status_lane = delegate.status_width();
    let fill_table = table_state.clone();

    v_flex()
        .size_full()
        .min_h_0()
        .bg(theme.background)
        .child(render_base_dir_bar(
            state,
            left_path,
            right_path,
            left_group,
            status_lane,
            &theme,
            cx,
        ))
        .child(
            div()
                .flex_1()
                .min_h_0()
                .relative()
                // Table data reads best in the theme's monospace font;
                // the rest of the UI keeps the proportional font.
                .font_family(theme.mono_font_family.clone())
                // Size the content-fitted columns and stretch both Name
                // columns to the available width. The hook runs every
                // frame; both steps only report a change when a width
                // actually moved, so a steady table is not repainted.
                .on_prepaint({
                    let repaint_table = fill_table.clone();
                    move |bounds, window, cx| {
                        let avail = bounds.size.width;
                        let changed = fill_table.update(cx, |table, cx| {
                            let mut changed = table
                                .delegate_mut()
                                .ensure_content_widths(window);
                            changed |=
                                table.delegate_mut().fit_name_columns(avail);
                            if changed {
                                table.refresh(cx);
                            }
                            changed
                        });
                        if changed {
                            // The table view repaints only when it is
                            // dirty, and a notify during prepaint cannot
                            // dirty the window — it is already drawing,
                            // so no frame can be scheduled from here.
                            // Without this the corrected widths would
                            // wait for an unrelated event to redraw the
                            // window. The next frame's callback runs
                            // after this frame, where the notify can
                            // dirty the table and schedule the repaint.
                            window.on_next_frame(move |_, cx| {
                                repaint_table.update(cx, |_, cx| {
                                    cx.notify();
                                });
                            });
                        }
                    }
                })
                .child(
                    DataTable::new(table_state)
                        .with_size(row_height(rem))
                        .stripe(true)
                        .bordered(false)
                        .focus_ring(false),
                )
                .children(drop_zones(state, &theme)),
        )
        .into_any_element()
}

/// The base-dir bar above the table: the left path on the leading edge,
/// the right path on the trailing edge, each editable and with its own
/// history dropdown and new-folder command.
///
/// `left_width` is the table's left-group width (without the status
/// lane) and `gap_width` the status lane's width; together they make the
/// left half stop where the status lane begins and the right half start
/// where the table's right side's Name column starts.
fn render_base_dir_bar(
    state: &Entity<AppState>,
    left_path: &Entity<InputState>,
    right_path: &Entity<InputState>,
    left_width: Pixels,
    gap_width: Pixels,
    theme: &Theme,
    cx: &mut App,
) -> AnyElement {
    h_flex()
        .items_center()
        .bg(theme.muted)
        .border_b_1()
        .border_color(theme.border)
        .child(path_cell(
            Side::Left,
            state,
            left_path,
            Some(left_width),
            cx,
        ))
        // The gap above the table's status lane, separating the two
        // path halves.
        .child(div().w(gap_width).flex_shrink_0())
        .child(path_cell(Side::Right, state, right_path, None, cx))
        .into_any_element()
}

/// One editable side of the base-dir bar.
///
/// `width` fixes the cell's width (used for the left half, to align it
/// with the table columns); `None` lets the cell fill the remaining
/// space.
fn path_cell(
    side: Side,
    state: &Entity<AppState>,
    path_input: &Entity<InputState>,
    width: Option<Pixels>,
    cx: &mut App,
) -> AnyElement {
    let side_name = side_name(side);
    let history: Vec<String> = state.read(cx).side_path_history(side);

    let history_btn = Button::new((
        ElementId::from("path-history"),
        SharedString::from(side_name),
    ))
    .icon(gpui::assets::IconName::ChevronDown)
    .ghost()
    .xsmall()
    .tooltip("Path history")
    .accessibility_label("Path history")
    .dropdown_menu(move |menu, _, _| {
        let mut menu = menu;
        for path in &history {
            let action = Box::new(SetSidePath {
                side,
                path: path.clone(),
            });
            menu = menu.menu(path.clone(), action);
        }
        if history.is_empty() {
            menu = menu.menu("(no history)", Box::new(Noop));
        }
        menu
    });

    let new_folder_btn = Button::new((
        ElementId::from("new-folder"),
        SharedString::from(side_name),
    ))
    .icon(gpui::assets::IconName::Folder)
    .ghost()
    .xsmall()
    .tooltip("New folder")
    .accessibility_label("New folder")
    .on_click({
        let state = state.clone();
        move |_, _, cx| {
            state.update(cx, |state, cx| state.new_folder(side, cx));
        }
    });

    h_flex()
        .when_some(width, |el, w| el.w(w).flex_shrink_0())
        .when(width.is_none(), |el| el.flex_1())
        .min_w_0()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(path_input).small()),
        )
        .child(history_btn)
        .child(new_folder_btn)
        .into_any_element()
}

/// The two invisible halves that receive folder drops over the table.
///
/// They carry no click handlers, so row clicks, hover, and scrolling all
/// pass through to the table underneath; only the drop listener on each
/// half claims a dropped folder for its side.
fn drop_zones(state: &Entity<AppState>, theme: &Theme) -> [AnyElement; 2] {
    [Side::Left, Side::Right].map(|side| {
        let drop_state = state.clone();
        let primary = theme.primary;
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .w_1_2()
            .when(side == Side::Right, |this| this.right_0())
            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                style.bg(primary.opacity(0.1))
            })
            .on_drop::<ExternalPaths>(move |paths, _, cx| {
                accept_side_drop(side, &drop_state, paths, cx);
            })
            .into_any_element()
    })
}

/// Point `side` at the first dropped path, when it is a directory.
///
/// A drop that cannot be honored says why in the log and as a
/// notification; silently ignoring a dropped item reads as a broken drop
/// target.
fn accept_side_drop(
    side: Side,
    state: &Entity<AppState>,
    paths: &ExternalPaths,
    cx: &mut App,
) {
    let Some(path) = paths.paths().first() else {
        return;
    };
    match fs_err::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            let message = format!("{} is not a directory.", path.display());
            log::push(LogLevel::Error, message.clone(), cx);
            crate::menus::notify_error(message, cx);
            return;
        }
        Err(e) => {
            let message = format!("Couldn't read {}: {e}", path.display());
            log::push(LogLevel::Error, message.clone(), cx);
            crate::menus::notify_error(message, cx);
            return;
        }
    }
    state.update(cx, |state, cx| {
        state.set_side_path(side, &path.to_string_lossy(), cx);
    });
}

/// Stable id part distinguishing a side's controls.
fn side_name(side: Side) -> &'static str {
    match side {
        Side::Left => "left",
        Side::Right => "right",
    }
}

// ---------------------------------------------------------------------------
// Table delegate
// ---------------------------------------------------------------------------

/// Thin [`TableDelegate`] view over [`AppState`].
///
/// The delegate stores the column definitions and the measured content
/// widths of the `Size` / `Modified` columns; every cell reads the state
/// lazily, so a [`TableState::refresh`] after a state change is enough
/// to repaint the table.
pub(crate) struct FolderTableDelegate {
    state: Entity<AppState>,
    columns: Vec<Column>,
    /// Measured widths of the `Size` and `Modified` columns and the rem
    /// basis they were measured at, sized from the worst-case cell
    /// content so they never move as data changes. `None` until the
    /// first prepaint measures them; a changed rem basis (a zoom)
    /// re-measures.
    content_widths: Option<(Pixels, Pixels, Pixels)>,
}

impl FolderTableDelegate {
    pub(crate) fn new(state: Entity<AppState>, rem: gpui::Pixels) -> Self {
        let base_rem = rem;
        let rem = |r: f32| rems(r).to_pixels(rem);
        // Columns are never resized by hand, so the Name columns carry
        // no maximum: they take whatever width the viewport leaves.
        let name = |key: &str| {
            Column::new(key, "Name")
                .width(rem(16.))
                .min_width(rem(8.))
                .resizable(false)
                .movable(false)
        };
        // Placeholder widths for the content-sized columns; the real
        // values are measured from the worst-case cell content on the
        // first prepaint.
        let size = |key: &str| {
            Column::new(key, "Size")
                .width(rem(5.))
                .text_right()
                .resizable(false)
                .movable(false)
        };
        let date = |key: &str| {
            Column::new(key, "Modified")
                .width(rem(11.))
                .text_right()
                .resizable(false)
                .movable(false)
        };
        let mut delegate = Self {
            state,
            columns: vec![
                name(COL_NAME_L),
                size(COL_SIZE_L),
                date(COL_DATE_L),
                // The unlabeled status lane: a single glyph, centered.
                Column::new(COL_STATUS, "")
                    .width(rem(1.75))
                    .text_center()
                    .resizable(false)
                    .movable(false),
                name(COL_NAME_R),
                size(COL_SIZE_R),
                date(COL_DATE_R),
            ],
            content_widths: None,
        };
        delegate.apply_column_paddings(base_rem);
        delegate
    }

    /// The row data for `row_ix`, or `None` when the index no longer
    /// resolves (rows can shrink between a state change and the repaint).
    fn row_at(&self, row_ix: usize, cx: &App) -> Option<TableRow> {
        let overrides = color::merge_overrides(
            &self.state.read(cx).settings().color_overrides,
            cx,
        );
        let state = self.state.read(cx);
        let row = state.row_at(row_ix)?;
        let entry = state.entry_at(row_ix)?;
        Some(TableRow::new(row_ix, row, entry, state, &overrides))
    }

    /// Width of the table's left group: the left side's `Name`, `Size`,
    /// and `Modified` columns, without the status lane. The base-dir
    /// bar uses it to size its left half.
    pub(crate) fn left_group_width(&self) -> Pixels {
        self.columns[..RIGHT_NAME_IX - 1]
            .iter()
            .fold(px(0.), |sum, col| sum + col.width)
    }

    /// Width of the unlabeled status lane between the two sides' column
    /// groups. The base-dir bar uses it as the gap between its halves.
    pub(crate) fn status_width(&self) -> Pixels {
        self.columns
            .iter()
            .find(|col| col.key == COL_STATUS)
            .expect("column defined in `new`")
            .width
    }

    /// Size the `Size` and `Modified` columns to the worst-case cell
    /// text, headers included, and keep every column's rendered cell
    /// padding in sync with the rem basis.
    ///
    /// Runs from the table's prepaint hook — the only place with a
    /// `Window` for text measurement. The widths depend on the cell
    /// format and the rem basis, not on the current data, so they are
    /// computed once per rem basis: only a changed `window.rem_size()`
    /// (a zoom) re-measures and re-sizes the columns. Returns whether
    /// any column width moved.
    fn ensure_content_widths(&mut self, window: &Window) -> bool {
        let rem = window.rem_size();
        if self
            .content_widths
            .is_some_and(|(_, _, measured_rem)| measured_rem == rem)
        {
            return false;
        }
        let (size_w, date_w) = self
            .worst_case_widths(rem, &mut |text| measure_text(text, window));
        self.apply_column_paddings(rem);
        let changed = self.apply_content_widths(size_w, date_w);
        self.content_widths = Some((size_w, date_w, rem));
        changed
    }

    /// Give every column the rem-derived cell padding so the library
    /// applies scaled padding to rendered cells instead of its fixed-px
    /// `table_cell_padding` for custom row sizes (a column's
    /// `paddings` replaces, not adds to, that size padding in the
    /// library's cell rendering). The halves together match
    /// [`cell_pad_x`], the total the width math counts.
    fn apply_column_paddings(&mut self, rem: Pixels) {
        let pad_x = cell_pad_x(rem) / 2.;
        let pad_y = cell_pad_y(rem);
        for col in &mut self.columns {
            col.paddings = Some(Edges {
                left: pad_x,
                right: pad_x,
                top: pad_y,
                bottom: pad_y,
            });
        }
    }

    /// The column widths that fit the widest `Size` and `Modified`
    /// text the formatters can produce at the `rem` basis, measured
    /// with `measure` (text metrics, so tests can substitute a stand-in
    /// for the window's text system).
    fn worst_case_widths(
        &self,
        rem: Pixels,
        measure: &mut dyn FnMut(&str) -> Pixels,
    ) -> (Pixels, Pixels) {
        // The header must fit too: its label plus the sort arrow (a
        // 1 rem icon behind a `gap_1`) the active column shows.
        let header_arrow = px(rem.as_f32() * 1.25);
        let size_w = WORST_SIZES
            .iter()
            .map(|worst| measure(worst))
            .max()
            .unwrap_or_default()
            .max(measure("Size") + header_arrow);
        let date_w =
            measure(WORST_DATE).max(measure("Modified") + header_arrow);
        (size_w + cell_pad_x(rem), date_w + cell_pad_x(rem))
    }

    /// Apply measured `Size` / `Modified` widths to both sides. Returns
    /// whether any width actually changed.
    fn apply_content_widths(
        &mut self,
        size_w: Pixels,
        date_w: Pixels,
    ) -> bool {
        let mut changed = false;
        for (key, width) in [
            (COL_SIZE_L, size_w),
            (COL_DATE_L, date_w),
            (COL_SIZE_R, size_w),
            (COL_DATE_R, date_w),
        ] {
            let col = self
                .columns
                .iter_mut()
                .find(|col| col.key == key)
                .expect("column defined in `new`");
            if col.width != width {
                col.width = width;
                changed = true;
            }
        }
        changed
    }

    /// Give both Name columns the same share of `avail` so the row
    /// content fills the table width, leaving [`LAST_EMPTY_COL`] as
    /// trailing padding.
    ///
    /// Returns `true` only when a width actually changed, so the
    /// per-frame measurement hook does not repaint a steady table.
    fn fit_name_columns(&mut self, avail: Pixels) -> bool {
        let fixed =
            self.columns
                .iter()
                .enumerate()
                .fold(px(0.), |sum, (ix, col)| {
                    if ix == LEFT_NAME_IX || ix == RIGHT_NAME_IX {
                        sum
                    } else {
                        sum + col.width
                    }
                });
        let min = self.columns[LEFT_NAME_IX].min_width;
        let name = ((avail - fixed - LAST_EMPTY_COL) / 2.).max(min);
        let mut changed = false;
        for ix in [LEFT_NAME_IX, RIGHT_NAME_IX] {
            if self.columns[ix].width != name {
                self.columns[ix].width = name;
                changed = true;
            }
        }
        changed
    }
}

impl TableDelegate for FolderTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, cx: &App) -> usize {
        self.state.read(cx).entry_count()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns[col_ix].clone()
    }

    fn render_last_empty_col(
        &mut self,
        _: &mut Window,
        _: &mut gpui::Context<TableState<Self>>,
    ) -> impl IntoElement {
        // Trailing filler: absorbs any rounding left by the stretched
        // right Name column so row content always reaches the table's
        // edge, and shrinks away when the columns overflow.
        h_flex().flex_1().min_w(LAST_EMPTY_COL).h_full()
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut gpui::Context<TableState<Self>>,
    ) -> impl IntoElement {
        let key = self.columns[col_ix].key.as_ref();
        let state = self.state.clone();
        match key {
            COL_NAME_L | COL_NAME_R => {
                let side = if key == COL_NAME_R { "Right" } else { "Left" };
                sort_header(&state, "Name", side, SortKey::Name, false, cx)
            }
            COL_SIZE_L | COL_SIZE_R => {
                let (side, sort_key) = if key == COL_SIZE_R {
                    ("Right", SortKey::SizeRight)
                } else {
                    ("Left", SortKey::SizeLeft)
                };
                sort_header(&state, "Size", side, sort_key, true, cx)
            }
            COL_DATE_L | COL_DATE_R => {
                let (side, sort_key) = if key == COL_DATE_R {
                    ("Right", SortKey::DateRight)
                } else {
                    ("Left", SortKey::DateLeft)
                };
                sort_header(&state, "Modified", side, sort_key, true, cx)
            }
            _ => div().into_any_element(),
        }
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        cx: &mut gpui::Context<TableState<Self>>,
    ) -> gpui::Stateful<gpui::Div> {
        let path = self
            .state
            .read(cx)
            .row_at(row_ix)
            .map(|row| row.path().to_string())
            .unwrap_or_default();
        let is_selected = self.state.read(cx).is_row_selected(row_ix);
        // Only paint a background when selected. The table applies this
        // style *after* its own stripe background, so setting a
        // background unconditionally would erase the zebra stripes.
        // Hover feedback is not painted here: the framework's own row
        // `.hover()` paints the muted `table_hover` fill and skips it
        // while the row is selected (issue #57).
        div()
            .id(ElementId::from(path))
            .when(is_selected, |this| this.bg(cx.theme().list_active))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        window: &mut Window,
        cx: &mut gpui::Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(data) = self.row_at(row_ix, cx) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let key = self.columns[col_ix].key.as_ref();
        match key {
            COL_NAME_L | COL_NAME_R => {
                let side = if key == COL_NAME_R {
                    Side::Right
                } else {
                    Side::Left
                };
                render_name_cell(&data, side, theme, window.rem_size())
                    .into_any_element()
            }
            COL_SIZE_L | COL_SIZE_R => {
                let side = if key == COL_SIZE_R {
                    Side::Right
                } else {
                    Side::Left
                };
                let size = if side == Side::Right {
                    data.right_size
                } else {
                    data.left_size
                };
                let role = side_role(&data, side);
                div()
                    .size_full()
                    .text_color(role.resolve(theme, &data.overrides))
                    .child(size.map(format_size).unwrap_or_default())
                    .into_any_element()
            }
            COL_DATE_L | COL_DATE_R => {
                let side = if key == COL_DATE_R {
                    Side::Right
                } else {
                    Side::Left
                };
                let modified = if side == Side::Right {
                    data.right_modified.as_deref()
                } else {
                    data.left_modified.as_deref()
                };
                let role = side_role(&data, side);
                div()
                    .size_full()
                    .text_color(role.resolve(theme, &data.overrides))
                    .child(
                        modified
                            .map(crate::ui::format_modified)
                            .unwrap_or_default(),
                    )
                    .into_any_element()
            }
            _ => {
                let connector = connector_span(data.has_left, data.has_right)
                    .map(|span| {
                        div().absolute().inset_0().child(Connector {
                            id: ElementId::Name(
                                format!("folder-connector-{}", data.path)
                                    .into(),
                            ),
                            color: theme.border,
                            span,
                        })
                    });
                // The merge-decision glyph rides along right of the
                // status glyph, tinted by its own role.
                let merge_glyph = data.merge_glyph.map(|(glyph, role)| {
                    div()
                        .flex_shrink_0()
                        .text_color(role.resolve(theme, &data.overrides))
                        .child(glyph)
                });
                // The status glyph carries the lib symbol, tinted by its
                // color role, as in the TUI's status column.
                let (glyph, role) = data.status_glyph;
                let status_glyph = div()
                    .flex_shrink_0()
                    .text_color(role.resolve(theme, &data.overrides))
                    .child(glyph);
                div()
                    .size_full()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .font_weight(FontWeight(700.))
                    .children(connector)
                    .child(status_glyph)
                    .children(merge_glyph)
                    .into_any_element()
            }
        }
    }

    fn cell_label(
        &self,
        row_ix: usize,
        col_ix: usize,
        cx: &App,
    ) -> Option<SharedString> {
        let data = self.row_at(row_ix, cx)?;
        let key = self.columns[col_ix].key.as_ref();
        match key {
            COL_NAME_L => Some(data.name.clone()),
            COL_NAME_R => Some(if data.has_right {
                data.name.clone()
            } else {
                SharedString::default()
            }),
            COL_SIZE_L => data.left_size.map(|s| format_size(s).into()),
            COL_SIZE_R => data.right_size.map(|s| format_size(s).into()),
            COL_DATE_L => data
                .left_modified
                .as_deref()
                .map(|m| format_modified_label(m).into()),
            COL_DATE_R => data
                .right_modified
                .as_deref()
                .map(|m| format_modified_label(m).into()),
            COL_STATUS => {
                let mut label = data.status_glyph.0.to_string();
                if let Some((glyph, _)) = data.merge_glyph {
                    if !label.is_empty() {
                        label.push(' ');
                    }
                    label.push_str(glyph);
                }
                Some(label.into())
            }
            _ => None,
        }
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut gpui::Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(data) = self.row_at(row_ix, cx) else {
            return menu;
        };
        build_row_menu(&data, menu, window, cx)
    }

    fn loading(&self, cx: &App) -> bool {
        self.state.read(cx).is_loading()
    }

    fn render_loading(
        &mut self,
        _: gpui::component::Size,
        _: &mut Window,
        cx: &mut gpui::Context<TableState<Self>>,
    ) -> impl IntoElement {
        let label = self
            .state
            .read(cx)
            .busy_label()
            .unwrap_or("Loading comparison…")
            .to_string();
        h_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .text_color(cx.theme().muted_foreground)
            .child(Spinner::new().small())
            .child(label)
            .into_any_element()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut gpui::Context<TableState<Self>>,
    ) -> impl IntoElement {
        let has_comparison = self.state.read(cx).comparison().is_some();
        let (title, hint) = if has_comparison {
            ("No entries", "Adjust the display filters to see entries.")
        } else {
            (
                "No comparison loaded",
                "Drop a folder onto either half, or edit a path above.",
            )
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_1()
            .text_color(cx.theme().muted_foreground)
            .child(div().child(title))
            .child(div().text_xs().child(hint))
            .into_any_element()
    }
}

/// Compact display for a modification stamp, shared by the date cells
/// and their accessibility labels.
fn format_modified_label(modified: &str) -> String {
    crate::ui::format_modified(modified)
}

/// Width of `text` in the table's inherited text style.
///
/// Cells inherit the table wrapper's monospace font family at a 1 rem
/// size, and the measurement runs inside that wrapper's text style, so
/// measuring with the window's current text style reproduces the
/// rendered metrics of a size or date cell.
pub(crate) fn measure_text(text: &str, window: &Window) -> Pixels {
    let style = window.text_style();
    let font_size = style.font_size.to_pixels(window.rem_size());
    let run = TextRun {
        len: text.len(),
        font: Font {
            family: style.font_family.clone(),
            features: style.font_features.clone(),
            fallbacks: style.font_fallbacks.clone(),
            weight: style.font_weight,
            style: style.font_style,
        },
        color: style.color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .layout_line(text, font_size, &[run], None)
        .width
}

/// Width of `text` in the comparison tables' cell style: the given
/// monospace family at the `text_sm` size (0.875 rem), with the
/// window's current text style's weight, style, features, and
/// fallbacks.
///
/// [`measure_text`] measures inside the table wrapper's own style
/// during prepaint; this variant reproduces the same cell metrics
/// outside that wrapper, for sizing a surface — the report dialog —
/// from the cell content before the table exists in it.
pub(crate) fn measure_cell_text(
    text: &str,
    window: &Window,
    rem: Pixels,
    family: &SharedString,
) -> Pixels {
    let style = window.text_style();
    let font_size = rems(0.875).to_pixels(rem);
    let run = TextRun {
        len: text.len(),
        font: Font {
            family: family.clone(),
            features: style.font_features.clone(),
            fallbacks: style.font_fallbacks.clone(),
            weight: style.font_weight,
            style: style.font_style,
        },
        color: style.color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .layout_line(text, font_size, &[run], None)
        .width
}

/// The color role of `side`'s data in `row`.
fn side_role(row: &TableRow, side: Side) -> color::ColorRole {
    match side {
        Side::Left => row.left_role,
        Side::Right => row.right_role,
    }
}

/// The merge-decision glyph for a row's status lane.
///
/// A resolved decision (`L`/`R`) is an informational side marker, a
/// conflict is an important alert. `None` (outside merge mode, or a path
/// the ancestor scans do not cover) and `Unchanged` render no extra
/// glyph.
fn merge_glyph(
    status: Option<MergeRowStatus>,
) -> Option<(&'static str, color::ColorRole)> {
    match status {
        Some(MergeRowStatus::TakeLeft) => {
            Some(("L", color::ColorRole::Orphan))
        }
        Some(MergeRowStatus::TakeRight) => {
            Some(("R", color::ColorRole::Orphan))
        }
        Some(MergeRowStatus::Conflict) => {
            Some(("!", color::ColorRole::Important))
        }
        Some(MergeRowStatus::Unchanged) | None => None,
    }
}

/// The fill the folder table paints as hover feedback.
///
/// Kept as a helper so the color decision (issue #57) is pinned by a
/// test in one place: hover is subtle pointer feedback and must be a
/// muted token, distinct from the accent and the selection fill.
pub(crate) fn row_hover_fill(theme: &Theme) -> Hsla {
    theme.list_hover
}

/// One clickable column header, driving [`AppState::set_sort`].
///
/// `side` (`"Left"` / `"Right"`) distinguishes the two halves of the
/// comparison in the element id and the accessible name, since both
/// halves carry the same visible label.
///
/// The table's own sort handling stays off; the sort state lives in
/// `AppState`, which also keeps the selection on the same entry across
/// the reorder.
fn sort_header(
    state: &Entity<AppState>,
    label: &'static str,
    side: &'static str,
    key: SortKey,
    align_end: bool,
    cx: &App,
) -> AnyElement {
    let (sort_key, descending) = {
        let state = state.read(cx);
        (state.sort_key(), state.is_sort_descending())
    };
    let is_active = sort_key == key;
    let state = state.clone();
    h_flex()
        .id((ElementId::from("sort_header"), format!("{side}:{label}")))
        .size_full()
        .items_center()
        .gap_1()
        .when(align_end, |this| this.justify_end())
        .text_color(if is_active {
            cx.theme().foreground
        } else {
            cx.theme().muted_foreground
        })
        .hover(|this| this.bg(row_hover_fill(cx.theme())))
        .role(gpui::Role::Button)
        .aria_label(format!("Sort by {label} ({})", side.to_lowercase()))
        .on_click(move |_, _, cx| {
            state.update(cx, |state, cx| state.set_sort(key, cx));
        })
        .child(label)
        .when(is_active, |this| {
            this.child(div().flex_shrink_0().child(if descending {
                gpui::assets::IconName::ArrowDown
            } else {
                gpui::assets::IconName::ArrowUp
            }))
        })
        .test_support()
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Table row
// ---------------------------------------------------------------------------

/// Everything one comparison row needs to render, for both sides.
#[derive(Clone)]
pub(crate) struct TableRow {
    /// One flag per indent slot (levels `0..depth`): whether a vertical
    /// tree guide is drawn there. The last slot belongs to the row's
    /// parent: its line always reaches the row's center and continues
    /// below it only while a sibling follows.
    guides: Vec<bool>,
    /// Whether this row is the last sibling at its depth (its parent's
    /// guide line closes at the row's center).
    last: bool,
    /// Whether a visible child row follows this one, so the tree line
    /// continues from below the row's icon into its subtree.
    has_child_row: bool,
    name: SharedString,
    status: DirEntryStatus,
    is_dir: bool,
    expanded: bool,
    ignored: bool,
    left_size: Option<u64>,
    right_size: Option<u64>,
    left_modified: Option<SharedString>,
    right_modified: Option<SharedString>,
    left_role: color::ColorRole,
    right_role: color::ColorRole,
    overrides: cocomo_lib::ColorOverrides,
    /// Status glyph (`≡`, `=`, `▶`, `◀`, `?`, `!`, plus the GUI-only `≠`
    /// and `*`) and its color role, as resolved by the lib's
    /// [`DirEntryStatus::symbol`] so the lane matches the TUI's status
    /// column.
    status_glyph: (&'static str, color::ColorRole),
    /// Merge-decision glyph (`L`, `R`, `!`) and its color role, set only
    /// in merge mode for paths the ancestor scans cover.
    merge_glyph: Option<(&'static str, color::ColorRole)>,
    has_left: bool,
    has_right: bool,
    left_is_dir: bool,
    right_is_dir: bool,
    name_conflict: bool,
    /// Root-relative tree path of the row, used as the stable identity of
    /// the row's connector line.
    path: SharedString,
    left_endpoint: Endpoint,
    right_endpoint: Endpoint,
}

impl TableRow {
    pub(crate) fn new(
        index: usize,
        row: &TreeRow,
        entry: &DirEntry,
        state: &AppState,
        overrides: &cocomo_lib::ColorOverrides,
    ) -> Self {
        let (guides, last) = tree_guides(state, index, row.depth());
        let ignored = state.is_ignored(&entry.name);
        let (left_endpoint, right_endpoint) =
            entry_endpoints(entry, state.left(), state.right());
        // The tree path is exactly the key `merge_status` is stored
        // under, so the row's own path resolves its merge decision.
        let merge_status = state
            .is_merge_mode()
            .then(|| state.merge_row_status(row.path()))
            .flatten();
        Self {
            guides,
            last,
            has_child_row: state
                .row_at(index + 1)
                .is_some_and(|next| next.depth() > row.depth()),
            name: SharedString::from(entry.name.clone()),
            status: entry.status,
            is_dir: entry.left.as_ref().is_some_and(|l| l.is_dir)
                || entry.right.as_ref().is_some_and(|r| r.is_dir),
            expanded: state.is_expanded(row.path()),
            ignored,
            left_size: entry.left.as_ref().map(|s| s.size),
            right_size: entry.right.as_ref().map(|s| s.size),
            left_modified: entry
                .left
                .as_ref()
                .map(|s| SharedString::from(s.modified.clone())),
            right_modified: entry
                .right
                .as_ref()
                .map(|s| SharedString::from(s.modified.clone())),
            left_role: color::side_role(entry, Side::Left, ignored),
            right_role: color::side_role(entry, Side::Right, ignored),
            overrides: overrides.clone(),
            status_glyph: color::status_glyph(entry, ignored),
            merge_glyph: merge_glyph(merge_status),
            has_left: entry.left.is_some(),
            has_right: entry.right.is_some(),
            left_is_dir: entry.left.as_ref().is_some_and(|l| l.is_dir),
            right_is_dir: entry.right.as_ref().is_some_and(|r| r.is_dir),
            name_conflict: entry.name_conflict,
            path: SharedString::from(row.path()),
            left_endpoint,
            right_endpoint,
        }
    }

    /// The action the row context menu's `Open` dispatches: nested dir
    /// compare for directories, text diff for files.
    pub(crate) fn open_action(&self) -> Box<dyn gpui::Action> {
        if self.is_dir {
            Box::new(OpenDirDiff {
                left_path: self.left_endpoint.clone(),
                right_path: self.right_endpoint.clone(),
            })
        } else {
            Box::new(OpenFileDiff {
                left_path: self.left_endpoint.clone(),
                right_path: self.right_endpoint.clone(),
            })
        }
    }
}

/// The name cell of one side: drawn tree guides, the entry's folder or
/// file icon, and the entry name.
///
/// Each depth level is one slot and the icon sits centered in the slot
/// of its own level, so an ancestor's guide line runs exactly beneath
/// that ancestor's icon. The line in the parent's column always reaches
/// the row's center and continues below it only while a sibling follows
/// — the drawn equivalent of `├─`/`└─`. The side of an orphan that has
/// no entry renders blank; the row's other side carries the comparison.
fn render_name_cell(
    row: &TableRow,
    side: Side,
    theme: &Theme,
    rem: gpui::Pixels,
) -> impl IntoElement {
    let present = if side == Side::Right {
        row.has_right
    } else {
        row.has_left
    };
    let role = side_role(row, side);
    let row_color: Hsla = role.resolve(theme, &row.overrides);
    let slot = rems(INDENT_REMS).to_pixels(rem);
    // The slot center, as the left edge of the 1 px guide hairline.
    let line_x = (slot - px(1.)) / 2.;
    // The icon renders at the cell's `text_xs` size.
    let icon_h = rems(0.75).to_pixels(rem);
    let depth = row.guides.len();
    // Row landmarks in cell-content coordinates: the cell's vertical
    // padding sits outside this box, so lines reach `cell_pad_y(rem)`
    // beyond both ends to join with the neighbouring rows.
    let pad_y = cell_pad_y(rem);
    let row_top = -pad_y;
    let row_h = row_height(rem);
    let center = row_h / 2. - pad_y;

    h_flex()
        .size_full()
        .items_stretch()
        .whitespace_nowrap()
        .text_color(row_color)
        .when(present, |this| {
            let mut this = this;
            for (level, active) in row.guides.iter().enumerate() {
                let slot_el = div().w(slot).flex_shrink_0().relative();
                this = this.child(if level + 1 == depth {
                    // The parent's column: connect the row to the
                    // structure above, close at the center for the last
                    // sibling, and tick over to the icon.
                    slot_el
                        .child(guide_vline(
                            line_x,
                            row_top,
                            row_h / 2.,
                            theme.border,
                        ))
                        .when(!row.last, |d| {
                            d.child(guide_vline(
                                line_x,
                                center,
                                row_h / 2.,
                                theme.border,
                            ))
                        })
                        .child(
                            div()
                                .absolute()
                                .top(center)
                                .h_px()
                                .left(line_x)
                                .right_0()
                                .bg(theme.border),
                        )
                } else {
                    slot_el.when(*active, |d| {
                        d.child(guide_vline(
                            line_x,
                            row_top,
                            row_h,
                            theme.border,
                        ))
                    })
                });
            }
            this.child(
                div()
                    .w(slot)
                    .flex_shrink_0()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    // The line continues from the icon down into an
                    // open subtree; the children's own guide slots
                    // carry it from the next row on.
                    .when(row.has_child_row, |d| {
                        d.child(guide_vline(
                            line_x,
                            center + icon_h / 2.,
                            row_h / 2. - icon_h / 2.,
                            theme.border,
                        ))
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(if row.is_dir {
                                if row.expanded {
                                    gpui::assets::IconName::FolderOpen
                                } else {
                                    gpui::assets::IconName::Folder
                                }
                            } else {
                                gpui::assets::IconName::File
                            }),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .pl_1()
                    .child(div().truncate().child(row.name.clone())),
            )
        })
}

/// A drawn tree-guide segment: a 1 px vertical hairline at `x`, from
/// `top` down for `height`, in cell-content coordinates.
fn guide_vline(
    x: Pixels,
    top: Pixels,
    height: Pixels,
    color: Hsla,
) -> AnyElement {
    div()
        .absolute()
        .top(top)
        .h(height)
        .w_px()
        .left(x)
        .bg(color)
        .into_any_element()
}

/// Which indent slots of the row at `index` carry a vertical tree guide,
/// and whether the row is the last sibling at its depth.
///
/// A slot `l` (0-based, `0..depth`) belongs to the row's ancestor at
/// depth `l`; its guide continues exactly while the row directly below
/// is deeper than `l` — that row is still inside the ancestor's subtree.
/// The `last` flag closes the parent's guide line at the row's center
/// instead of continuing below it: the row is last when the next row at
/// its depth or shallower is strictly shallower (or there is none), i.e.
/// it has no sibling below. Because rows are in depth-first order,
/// descendants are skipped while scanning.
fn tree_guides(
    state: &AppState,
    index: usize,
    depth: usize,
) -> (Vec<bool>, bool) {
    if depth == 0 {
        return (Vec::new(), false);
    }
    let next_depth = state.row_at(index + 1).map(|row| row.depth());
    let guides = (0..depth)
        .map(|level| next_depth.is_some_and(|d| d > level))
        .collect();
    let mut last = true;
    let mut next = index + 1;
    while let Some(row) = state.row_at(next) {
        let row_depth = row.depth();
        if row_depth <= depth {
            last = row_depth < depth;
            break;
        }
        next += 1;
    }
    (guides, last)
}

/// Append a context-menu command unless the user hid it in the Options
/// dialog.
///
/// The command registry is the single source for visibility (spec
/// section 7.4-4), so a hidden command disappears from the menu bar and
/// this context menu alike.
fn cmd(
    menu: PopupMenu,
    id: &'static str,
    label: &'static str,
    action: Box<dyn gpui::Action>,
    cx: &App,
) -> PopupMenu {
    if crate::commands::is_visible(id, cx) {
        menu.menu(label, action)
    } else {
        menu
    }
}

/// Build the rich row context menu of spec section 4.4.
fn build_row_menu(
    row: &TableRow,
    menu: PopupMenu,
    window: &mut Window,
    cx: &mut gpui::Context<TableState<FolderTableDelegate>>,
) -> PopupMenu {
    let differs = !row.status.intersection(!DirEntryStatus::EQUAL).is_empty();
    let menu = cmd(menu, "folder.open", "Open", row.open_action(), cx);
    let mut menu = cmd(
        menu,
        "folder.quick_compare",
        "Quick Compare",
        Box::new(QuickCompare),
        cx,
    );
    // A file present on both sides can be merged, two-way or (picking
    // an ancestor file in a prompt) three-way.
    if !row.is_dir && row.has_left && row.has_right {
        menu = cmd(
            menu,
            "session.merge",
            "Merge…",
            Box::new(OpenMerge {
                left_path: row.left_endpoint.clone(),
                right_path: row.right_endpoint.clone(),
                ask_ancestor: false,
            }),
            cx,
        );
        menu = cmd(
            menu,
            "session.merge_ancestor",
            "Merge with ancestor…",
            Box::new(OpenMerge {
                left_path: row.left_endpoint.clone(),
                right_path: row.right_endpoint.clone(),
                ask_ancestor: true,
            }),
            cx,
        );
    }
    // The delegate hands us a `Context<TableState<_>>`, not a
    // `Context<PopupMenu>`, so submenus are built as standalone entities
    // and attached as items.
    let show_hash = crate::commands::is_visible("folder.compare_hash", cx);
    let show_meta = crate::commands::is_visible("folder.compare_meta", cx);
    if show_hash || show_meta {
        let compare_contents = PopupMenu::build(window, cx, |menu, _, _cx| {
            let mut menu = menu;
            if show_hash {
                menu = menu
                    .menu("By content (hash)", Box::new(CompareContentsHash));
            }
            if show_meta {
                menu =
                    menu.menu("By size & date", Box::new(CompareContentsMeta));
            }
            menu
        });
        menu = menu.item(PopupMenuItem::submenu(
            "Compare Contents",
            compare_contents,
        ));
    }
    let mut menu = menu.separator();
    // Reconcile toward each side, following the entry's shape.
    if differs && !row.name_conflict {
        if row.has_left {
            menu = cmd(
                menu,
                "file.copy_right",
                "Copy to right",
                Box::new(CopyToRight),
                cx,
            );
            menu = cmd(
                menu,
                "file.move_right",
                "Move to right",
                Box::new(MoveToRight),
                cx,
            );
        }
        if row.has_right {
            menu = cmd(
                menu,
                "file.copy_left",
                "Copy to left",
                Box::new(CopyToLeft),
                cx,
            );
            menu = cmd(
                menu,
                "file.move_left",
                "Move to left",
                Box::new(MoveToLeft),
                cx,
            );
        }
        if row.has_left && row.has_right {
            menu = cmd(
                menu,
                "file.exchange",
                "Exchange",
                Box::new(ExchangeEntry),
                cx,
            );
        }
    }
    if row.has_left ^ row.has_right {
        menu = cmd(
            menu,
            "file.copy_to_other_side",
            "Copy to other side",
            Box::new(CopyToOtherSide),
            cx,
        );
    }
    menu = cmd(
        menu,
        "file.copy_to_folder",
        "Copy to folder…",
        Box::new(CopyToFolder),
        cx,
    );
    menu = cmd(
        menu,
        "file.move_to_folder",
        "Move to folder…",
        Box::new(MoveToFolder),
        cx,
    );
    if differs && !row.name_conflict {
        if row.has_left {
            menu = cmd(
                menu,
                "file.delete_left",
                "Delete from left",
                Box::new(DeleteLeftSide),
                cx,
            );
        }
        if row.has_right {
            menu = cmd(
                menu,
                "file.delete_right",
                "Delete from right",
                Box::new(DeleteRightSide),
                cx,
            );
        }
        if row.has_left && row.has_right {
            menu = cmd(
                menu,
                "file.delete_both",
                "Delete from both sides",
                Box::new(DeleteBothSide),
                cx,
            );
        }
    }
    menu = cmd(
        menu.separator(),
        "folder.rename",
        "Rename…",
        Box::new(RenameEntry),
        cx,
    );
    menu = cmd(
        menu,
        "folder.attributes",
        "Attributes",
        Box::new(ShowAttributes),
        cx,
    );
    menu = cmd(menu, "folder.touch", "Touch", Box::new(TouchEntry), cx);
    menu = cmd(
        menu.separator(),
        "folder.exclude",
        "Exclude",
        Box::new(ExcludeEntry),
        cx,
    );
    if crate::commands::is_visible("folder.ignored", cx) {
        menu = menu.menu_with_check(
            "Ignored",
            row.ignored,
            Box::new(ToggleIgnored),
        );
    }
    menu = cmd(
        menu,
        "folder.new_folder",
        "New Folder",
        Box::new(NewFolder),
        cx,
    );
    menu = cmd(
        menu,
        "folder.copy_filename",
        "Copy Filename",
        Box::new(CopyFilename),
        cx,
    );
    menu = cmd(
        menu,
        "folder.refresh",
        "Refresh Selection",
        Box::new(RefreshSelection),
        cx,
    );
    let sync_ids = [
        "file.sync_update_right",
        "file.sync_update_left",
        "file.sync_update_both",
        "file.sync_mirror_right",
        "file.sync_mirror_left",
    ];
    if sync_ids
        .iter()
        .any(|id| crate::commands::is_visible(id, cx))
    {
        let synchronize = PopupMenu::build(window, cx, |menu, _, cx| {
            let mut menu = menu;
            if crate::commands::is_visible("file.sync_update_right", cx) {
                menu = menu.menu("Update Right", Box::new(SyncUpdateRight));
            }
            if crate::commands::is_visible("file.sync_update_left", cx) {
                menu = menu.menu("Update Left", Box::new(SyncUpdateLeft));
            }
            if crate::commands::is_visible("file.sync_update_both", cx) {
                menu = menu.menu("Update Both", Box::new(SyncUpdateBoth));
            }
            menu = menu.separator();
            if crate::commands::is_visible("file.sync_mirror_right", cx) {
                menu = menu.menu("Mirror to Right", Box::new(SyncMirrorRight));
            }
            if crate::commands::is_visible("file.sync_mirror_left", cx) {
                menu = menu.menu("Mirror to Left", Box::new(SyncMirrorLeft));
            }
            menu
        });
        menu = menu.item(PopupMenuItem::submenu("Synchronize", synchronize));
    }
    if row.left_is_dir || row.right_is_dir {
        menu = cmd(
            menu,
            "folder.reveal",
            crate::fsops::reveal_label(),
            Box::new(RevealInExplorer),
            cx,
        );
        menu = menu.separator();
        if row.left_is_dir {
            menu = cmd(
                menu,
                "folder.set_base_left",
                "Set as base folder (left)",
                Box::new(SetBaseLeft),
                cx,
            );
        }
        if row.right_is_dir {
            menu = cmd(
                menu,
                "folder.set_base_right",
                "Set as base folder (right)",
                Box::new(SetBaseRight),
                cx,
            );
        }
        if row.left_is_dir && row.right_is_dir {
            menu = cmd(
                menu,
                "folder.set_base_both",
                "Set as base folder (both)",
                Box::new(SetBaseBoth),
                cx,
            );
        }
    } else {
        menu = cmd(
            menu,
            "folder.reveal",
            crate::fsops::reveal_label(),
            Box::new(RevealInExplorer),
            cx,
        );
    }
    menu
}

// ---------------------------------------------------------------------------
// Gutter connector
// ---------------------------------------------------------------------------

/// Which part of the status lane a row's connector line spans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectorSpan {
    /// Both sides carry an entry: the line runs across the whole lane,
    /// broken only by the status glyph.
    Matched,
    /// Only the left side carries an entry: the line runs from the
    /// leading edge to the glyph.
    LeftOnly,
    /// Only the right side carries an entry: the line runs from the
    /// glyph to the trailing edge.
    RightOnly,
}

/// The connector span implied by a row's sides.
///
/// A row with neither side is not a comparison row and gets no line.
fn connector_span(has_left: bool, has_right: bool) -> Option<ConnectorSpan> {
    match (has_left, has_right) {
        (true, true) => Some(ConnectorSpan::Matched),
        (true, false) => Some(ConnectorSpan::LeftOnly),
        (false, true) => Some(ConnectorSpan::RightOnly),
        (false, false) => None,
    }
}

/// The hairline linking a row's two halves across the status lane.
///
/// The unified table guarantees the row alignment a two-pane layout
/// would draw connector lines for (spec section 4.1); this element paints
/// the same relationship inside the gutter: a one-device-pixel line at
/// the row's vertical center, with the middle left open so the status
/// glyph sits in a break rather than on top of the stroke.
struct Connector {
    id: ElementId,
    color: Hsla,
    span: ConnectorSpan,
}

impl Element for Connector {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(
        &self,
    ) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        let leading = bounds.origin.x;
        let trailing = leading + bounds.size.width;
        let center = leading + bounds.size.width / 2.;
        // Half the lane stays open for the glyph; the break is wide
        // enough for any status symbol at the table's text size.
        let half_gap = bounds.size.width / 4.;
        let y = bounds.origin.y + bounds.size.height / 2.;
        let mut segment = |from: Pixels, to: Pixels| {
            if to <= from {
                return;
            }
            window.paint_quad(fill(
                Bounds {
                    origin: point(from, y),
                    size: size(to - from, px(1.)),
                },
                self.color,
            ));
        };
        match self.span {
            ConnectorSpan::Matched => {
                segment(leading, center - half_gap);
                segment(center + half_gap, trailing);
            }
            ConnectorSpan::LeftOnly => segment(leading, center - half_gap),
            ConnectorSpan::RightOnly => segment(center + half_gap, trailing),
        }
    }
}

/// Placeholder action for an empty history dropdown.
#[derive(gpui::Action, Clone, Debug, PartialEq)]
#[action(namespace = folder_table, no_json)]
struct Noop;

#[cfg(test)]
mod tests {
    use cocomo_lib::{
        DirComparison, DirEntryStatus, EntryInfo, LocalEndpoints,
    };
    use gpui::TestAppContext;

    use super::*;
    use crate::state::TreeRow;

    fn info(path: &str, is_dir: bool) -> EntryInfo {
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

    fn entry(
        name: &str,
        status: DirEntryStatus,
        left: Option<EntryInfo>,
        right: Option<EntryInfo>,
    ) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            status,
            left,
            right,
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    /// Build a table row over `entry` against a state rooted at
    /// `/left` ↔ `/right`.
    fn row(entry: &DirEntry, cx: &mut TestAppContext) -> TableRow {
        row_in(&LocalEndpoints::new(), entry, cx)
    }

    fn row_in(
        local_scope: &LocalEndpoints,
        entry: &DirEntry,
        cx: &mut TestAppContext,
    ) -> TableRow {
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![entry.clone()],
                counts: Default::default(),
                errors: Vec::new(),
                warnings: Vec::new(),
            });
            state
        });
        cx.update(|cx| {
            let read = state.read(cx);
            TableRow::new(
                0,
                &TreeRow::new_for_test(0, entry.name.as_str()),
                entry,
                read,
                &cocomo_lib::ColorOverrides::default(),
            )
        })
    }

    #[test]
    fn merge_glyph_maps_every_merge_row_status() {
        assert_eq!(merge_glyph(None), None);
        assert_eq!(merge_glyph(Some(MergeRowStatus::Unchanged)), None);
        assert_eq!(
            merge_glyph(Some(MergeRowStatus::TakeLeft)),
            Some(("L", color::ColorRole::Orphan))
        );
        assert_eq!(
            merge_glyph(Some(MergeRowStatus::TakeRight)),
            Some(("R", color::ColorRole::Orphan))
        );
        assert_eq!(
            merge_glyph(Some(MergeRowStatus::Conflict)),
            Some(("!", color::ColorRole::Important))
        );
    }

    #[gpui::test]
    fn table_row_endpoints_join_side_paths_onto_the_comparison_root(
        cx: &mut TestAppContext,
    ) {
        let entry = entry(
            "sub",
            DirEntryStatus::Same,
            Some(info("sub", true)),
            Some(info("other/sub", true)),
        );
        let data = row(&entry, cx);
        assert_eq!(data.left_endpoint.display(), "/left/sub");
        assert_eq!(data.right_endpoint.display(), "/right/other/sub");
    }

    #[gpui::test]
    fn table_row_endpoints_fall_back_to_name_for_missing_side(
        cx: &mut TestAppContext,
    ) {
        let entry = entry(
            "orphan.txt",
            DirEntryStatus::LeftOrphan,
            Some(info("orphan.txt", false)),
            None,
        );
        let data = row(&entry, cx);
        assert!(data.has_left);
        assert!(!data.has_right);
    }

    #[test]
    fn connector_span_follows_the_present_sides() {
        assert_eq!(connector_span(true, true), Some(ConnectorSpan::Matched));
        assert_eq!(connector_span(true, false), Some(ConnectorSpan::LeftOnly));
        assert_eq!(
            connector_span(false, true),
            Some(ConnectorSpan::RightOnly)
        );
        // A row with neither side is not a comparison row.
        assert_eq!(connector_span(false, false), None);
    }

    #[gpui::test]
    fn open_action_opens_dir_diff_for_directories(cx: &mut TestAppContext) {
        let local_scope = LocalEndpoints::new();
        let entry = entry(
            "sub",
            DirEntryStatus::Same,
            Some(info("sub", true)),
            Some(info("sub", true)),
        );
        let expected = OpenDirDiff {
            left_path: local_scope.endpoint("/left/sub"),
            right_path: local_scope.endpoint("/right/sub"),
        };
        assert!(
            row_in(&local_scope, &entry, cx)
                .open_action()
                .partial_eq(&expected)
        );
    }

    #[gpui::test]
    fn open_action_opens_file_diff_with_both_sides(cx: &mut TestAppContext) {
        let local_scope = LocalEndpoints::new();
        let entry = entry(
            "a.txt",
            DirEntryStatus::DIFFERENT,
            Some(info("a.txt", false)),
            Some(info("a.txt", false)),
        );
        let expected = OpenFileDiff {
            left_path: local_scope.endpoint("/left/a.txt"),
            right_path: local_scope.endpoint("/right/a.txt"),
        };
        assert!(
            row_in(&local_scope, &entry, cx)
                .open_action()
                .partial_eq(&expected)
        );
    }

    #[gpui::test]
    fn open_action_mirrors_the_missing_right_side(cx: &mut TestAppContext) {
        let local_scope = LocalEndpoints::new();
        let entry = entry(
            "only-left.txt",
            DirEntryStatus::LeftOrphan,
            Some(info("only-left.txt", false)),
            None,
        );
        // The missing side addresses the mirrored path, so opening the
        // entry shows an empty file there instead of duplicating the
        // left file (issue #39).
        let expected = OpenFileDiff {
            left_path: local_scope.endpoint("/left/only-left.txt"),
            right_path: local_scope.endpoint("/right/only-left.txt"),
        };
        assert!(
            row_in(&local_scope, &entry, cx)
                .open_action()
                .partial_eq(&expected)
        );
    }

    #[gpui::test]
    fn table_row_carries_both_sides_data(cx: &mut TestAppContext) {
        let mut left = info("a.txt", false);
        left.size = 10;
        let mut right = info("a.txt", false);
        right.size = 20;
        let entry =
            entry("a.txt", DirEntryStatus::DIFFERENT, Some(left), Some(right));
        let data = row(&entry, cx);
        assert_eq!(data.left_size, Some(10));
        assert_eq!(data.right_size, Some(20));
    }

    #[gpui::test]
    fn table_row_marks_the_absent_side_of_an_orphan(cx: &mut TestAppContext) {
        let entry = entry(
            "orphan.txt",
            DirEntryStatus::LeftOrphan,
            Some(info("orphan.txt", false)),
            None,
        );
        let data = row(&entry, cx);
        assert!(data.has_left);
        assert!(!data.has_right);
    }

    #[gpui::test]
    fn status_glyphs_match_the_tui_symbols(cx: &mut TestAppContext) {
        let left_orphan = entry(
            "orphan.txt",
            DirEntryStatus::LeftOrphan,
            Some(info("orphan.txt", false)),
            None,
        );
        assert_eq!(
            row(&left_orphan, cx).status_glyph,
            ("▶", color::ColorRole::Orphan)
        );

        let right_orphan = entry(
            "orphan.txt",
            DirEntryStatus::RightOrphan,
            None,
            Some(info("orphan.txt", false)),
        );
        assert_eq!(
            row(&right_orphan, cx).status_glyph,
            ("◀", color::ColorRole::Orphan)
        );

        // A matched difference carries the lib's direction marker.
        let left_newer = entry(
            "a.txt",
            DirEntryStatus::LeftNewer,
            Some(info("a.txt", false)),
            Some(info("a.txt", false)),
        );
        assert_eq!(
            row(&left_newer, cx).status_glyph,
            ("▶", color::ColorRole::Important)
        );

        let same = entry(
            "a.txt",
            DirEntryStatus::Same,
            Some(info("a.txt", false)),
            Some(info("a.txt", false)),
        );
        assert_eq!(
            row(&same, cx).status_glyph,
            ("≡", color::ColorRole::Neutral)
        );
    }

    #[gpui::test]
    fn tree_guides_continue_while_a_level_has_more_siblings(
        cx: &mut TestAppContext,
    ) {
        let local_scope = LocalEndpoints::new();
        // Visible tree after expanding `a` and `a/a1`:
        //   a
        //     a1
        //       x
        //     a2
        //   b
        let x_sub = DirComparison {
            entries: vec![entry(
                "x",
                DirEntryStatus::Same,
                Some(info("a/a1/x", false)),
                Some(info("a/a1/x", false)),
            )],
            counts: Default::default(),
            errors: Vec::new(),
            warnings: Vec::new(),
        };
        let mut a1 = entry(
            "a1",
            DirEntryStatus::Same,
            Some(info("a/a1", true)),
            Some(info("a/a1", true)),
        );
        a1.sub_entries = Some(std::sync::Arc::new(x_sub));
        let sub = DirComparison {
            entries: vec![
                a1,
                entry(
                    "a2",
                    DirEntryStatus::Same,
                    Some(info("a/a2", false)),
                    Some(info("a/a2", false)),
                ),
            ],
            counts: Default::default(),
            errors: Vec::new(),
            warnings: Vec::new(),
        };
        let mut a = entry(
            "a",
            DirEntryStatus::Same,
            Some(info("a", true)),
            Some(info("a", true)),
        );
        a.sub_entries = Some(std::sync::Arc::new(sub));
        let b = entry(
            "b",
            DirEntryStatus::Same,
            Some(info("b", false)),
            Some(info("b", false)),
        );
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![a, b],
                counts: Default::default(),
                errors: Vec::new(),
                warnings: Vec::new(),
            });
            state
        });
        state.update(cx, |state, cx| {
            state.toggle_expanded("a", cx);
            state.toggle_expanded("a/a1", cx);
        });
        cx.update(|cx| {
            let read = state.read(cx);
            assert_eq!(read.entry_count(), 5);
            // Root rows carry no indent slots.
            assert_eq!(tree_guides(read, 0, 0), (vec![], false));
            // `a1` sits under the still-open `a`: its guide continues,
            // and a sibling (`a2`) follows, so it is not last.
            assert_eq!(tree_guides(read, 1, 1), (vec![true], false));
            // `x` is `a1`'s only child: `a`'s guide continues through
            // its row, `a1`'s line closes at `x`'s center.
            assert_eq!(tree_guides(read, 2, 2), (vec![true, false], true));
            // `a2` is the last child: its parent's line closes at the
            // center, so nothing continues below.
            assert_eq!(tree_guides(read, 3, 1), (vec![false], true));
            // `b` is a root entry: no indent slots.
            assert_eq!(tree_guides(read, 4, 0), (vec![], false));
        });
    }

    #[gpui::test]
    fn delegate_rows_count_tracks_the_visible_tree(cx: &mut TestAppContext) {
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            let mut state = AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            );
            state.set_comparison_for_test(DirComparison {
                entries: vec![entry(
                    "a.txt",
                    DirEntryStatus::Same,
                    Some(info("a.txt", false)),
                    Some(info("a.txt", false)),
                )],
                counts: Default::default(),
                errors: Vec::new(),
                warnings: Vec::new(),
            });
            state
        });
        let delegate = cx.update(|_cx| {
            FolderTableDelegate::new(state.clone(), gpui::px(16.0))
        });
        cx.update(|cx| {
            assert_eq!(delegate.rows_count(cx), state.read(cx).entry_count());
            assert_eq!(delegate.columns_count(cx), 7);
        });
    }

    /// A delegate over an empty comparison, with a 16 px rem basis.
    fn test_delegate(cx: &mut TestAppContext) -> FolderTableDelegate {
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            )
        });
        cx.update(|_cx| FolderTableDelegate::new(state, gpui::px(16.)))
    }

    #[gpui::test]
    fn left_group_width_and_status_width_split_the_left_half(
        cx: &mut TestAppContext,
    ) {
        let delegate = test_delegate(cx);
        // Name (16) + Size (5) + Modified (11) rems at a 16 px rem
        // basis, without the status lane. The Size and Modified entries
        // are the placeholders; the real widths are measured from the
        // data.
        assert_eq!(delegate.left_group_width(), px(512.));
        // The status lane (1.75 rems) is the bar's gap; together the
        // two widths still end where the right Name column starts.
        assert_eq!(delegate.status_width(), px(28.));
        assert_eq!(
            delegate.left_group_width() + delegate.status_width(),
            px(540.)
        );
    }

    #[gpui::test]
    fn fit_name_columns_splits_the_remaining_width_equally(
        cx: &mut TestAppContext,
    ) {
        let mut delegate = test_delegate(cx);
        // The fixed group (Size, Modified on both sides plus the status
        // lane: 540 px) and the trailing filler (12 px) stay put; both
        // Name columns take the rest, equally.
        assert!(delegate.fit_name_columns(px(1200.)));
        assert_eq!(delegate.columns[LEFT_NAME_IX].width, px(324.));
        assert_eq!(delegate.columns[RIGHT_NAME_IX].width, px(324.));
        // An unchanged available width is a no-op, so the per-frame
        // hook does not repaint the table.
        assert!(!delegate.fit_name_columns(px(1200.)));
        // A too-narrow viewport clamps both columns at their minimum and
        // the table scrolls horizontally instead.
        assert!(delegate.fit_name_columns(px(200.)));
        assert_eq!(
            delegate.columns[LEFT_NAME_IX].width,
            delegate.columns[LEFT_NAME_IX].min_width
        );
        assert_eq!(
            delegate.columns[RIGHT_NAME_IX].width,
            delegate.columns[RIGHT_NAME_IX].min_width
        );
    }

    #[gpui::test]
    fn content_widths_fit_the_worst_case_cell_and_the_header(
        cx: &mut TestAppContext,
    ) {
        let local_scope = LocalEndpoints::new();
        let state = cx.new(|cx| {
            AppState::new(
                local_scope.endpoint("/left"),
                local_scope.endpoint("/right"),
                "test".into(),
                cx,
            )
        });
        let delegate =
            cx.update(|_cx| FolderTableDelegate::new(state, gpui::px(16.)));
        // A stand-in text system: 10 px per glyph, so widths are exact
        // arithmetic. The worst-case size text ("0000.0M", 70 px)
        // exceeds the size header ("Size", 40 px, plus the 20 px sort
        // arrow at the default rem), and so does the worst-case date
        // ("0000-00-00 00:00:00", 190 px) versus the date header
        // ("Modified", 80 px, plus 20 px).
        let (size_w, date_w) = delegate
            .worst_case_widths(px(16.), &mut |t| px(10. * t.len() as f32));
        assert_eq!(size_w, px(70.) + cell_pad_x(px(16.)));
        assert_eq!(date_w, px(190.) + cell_pad_x(px(16.)));
        // A doubled rem doubles the rem-sized parts of the widths: the
        // cell padding and the sort arrow. (The stand-in's glyph widths
        // do not scale; in a real window the measured text grows too.)
        // The worst-case size text is now overtaken by the size header
        // (40 px + 40 px arrow), while the worst-case date still wins.
        let (size_w, date_w) = delegate
            .worst_case_widths(px(32.), &mut |t| px(10. * t.len() as f32));
        assert_eq!(size_w, px(80.) + cell_pad_x(px(32.)));
        assert_eq!(date_w, px(190.) + cell_pad_x(px(32.)));
    }

    #[test]
    fn row_height_scales_with_rem() {
        // At the default rem the documented dense intent holds: 24 px,
        // denser than the library's `xsmall` (26 px).
        assert_eq!(row_height(px(16.)), px(24.));
        // Larger base fonts grow the row so rem-scaled content stops
        // clipping.
        assert_eq!(row_height(px(20.)), px(30.));
    }

    #[test]
    fn cell_padding_scales_with_rem() {
        // At the default rem the documented library mirror holds: 16 px
        // total horizontal, 4 px vertical.
        assert_eq!(cell_pad_x(px(16.)), px(16.));
        assert_eq!(cell_pad_y(px(16.)), px(4.));
        // Larger base fonts grow the padding alongside the rem-scaled
        // content it surrounds.
        assert_eq!(cell_pad_x(px(24.)), px(24.));
        assert_eq!(cell_pad_y(px(24.)), px(6.));
    }

    /// Hover feedback must use the muted list-hover token, never the
    /// accent or the selection fill: those are reserved for the
    /// persistent selected state (issue #57).
    #[gpui::test]
    fn hover_fill_is_muted_and_distinct_from_selection(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui::init(cx);
            let theme = cx.theme();
            assert_eq!(row_hover_fill(theme), theme.list_hover);
            assert_ne!(row_hover_fill(theme), theme.accent);
            assert_ne!(row_hover_fill(theme), theme.list_active);
        });
    }
}
