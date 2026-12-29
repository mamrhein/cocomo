// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Read-only comparison report table for the report dialog.
//!
//! The dialog mirrors the TUI's dir view layout: a path header bar
//! with the two compared roots separated by `⇄`, the striped entry
//! table as an indented tree, and a summary status strip.
//! [`ReportTableDelegate`] is a plain view over the flat row list
//! [`report_rows`] derives from the comparison — the dialog shows a
//! snapshot of one comparison, so there is no state to observe, no
//! selection, and no sorting.
//!
//! The dialog's file export renders the same layout as a plain-text
//! table ([`report_file_text`]).

use std::fmt::Write as _;

use cocomo_lib::{
    ColorOverrides, DirComparison, DirEntry, DirEntryStatus, sanitize_name,
};
use gpui::{
    AnyElement, App, Context, Div, ElementId, FontWeight, IntoElement, Pixels,
    SharedString, Stateful, StatefulInteractiveElement as _,
    TestSupportExt as _, Window,
    base::TestTextExt as _,
    component::{
        ActiveTheme, h_flex,
        status_bar::StatusBar,
        table::{Column, TableDelegate, TableState},
        tooltip::Tooltip,
        v_flex,
    },
    div,
    prelude::*,
    px, rems,
};

use crate::{
    color::{self, Side},
    folder_table,
    ui::{format_modified, status_count},
};

/// Column keys, matched in [`ReportTableDelegate::render_td`].
const COL_NAME: &str = "name";
const COL_SIZE_L: &str = "size_l";
const COL_DATE_L: &str = "date_l";
const COL_STATUS: &str = "status";
const COL_SIZE_R: &str = "size_r";
const COL_DATE_R: &str = "date_r";

/// Index of the stretchable Name column.
const NAME_IX: usize = 0;

/// The Name column's minimum width, in rems: the stretchable column
/// never shrinks below this, and the dialog width honours it so the
/// table never overflows its surface.
const NAME_MIN_REMS: f32 = 16.;

/// The report dialog's horizontal chrome the table width math must
/// clear: the dialog surface's 16 px body padding on each side plus
/// its 1 px border. The dialog component applies both around the
/// content; its overlay scrollbar takes no layout width.
const DIALOG_CHROME: Pixels = px(34.);

/// The status glyphs the report's `S` lane can show: the set of
/// [`DirEntryStatus::symbol`] plus the name-clash `≠` of
/// [`crate::color::status_glyph`]. The report reaches the glyph with
/// `ignored == false`, so the ignored entry's `*` never appears. The
/// column is measured to the widest of them, so a single symbol always
/// fits.
const STATUS_GLYPHS: [&str; 8] = ["≡", "=", "▶", "◀", "¿", "?", "!", "≠"];

/// Summary counts for the report dialog's status strip.
///
/// Owned rather than borrowed from the comparison: the dialog closure
/// outlives the borrow of the session state it was built from.
pub(crate) struct ReportCounts {
    /// Total number of reported entries.
    pub total: usize,
    /// Entries identical on both sides.
    pub same: usize,
    /// Entries differing between the sides.
    pub different: usize,
    /// Entries existing on only one side.
    pub orphans: usize,
    /// Filesystem errors encountered during the comparison.
    pub errors: usize,
    /// Non-fatal provider warnings, already formatted and sanitized for
    /// display.
    pub warnings: Vec<String>,
}

impl ReportCounts {
    /// Collect the summary counts of `comparison`.
    pub(crate) fn from_comparison(comparison: &DirComparison) -> Self {
        Self {
            total: comparison.total(),
            same: comparison.same_count(),
            different: comparison.different_count(),
            orphans: comparison.orphan_count(),
            errors: comparison.errors.len(),
            warnings: comparison
                .warnings
                .iter()
                .map(|warning| {
                    format!(
                        "provider `{}` skipped rejected entry `{}`",
                        sanitize_name(&warning.provider),
                        sanitize_name(&warning.entry),
                    )
                })
                .collect(),
        }
    }
}

/// One report row: a comparison entry plus its tree position.
pub(crate) struct ReportRow {
    /// The comparison entry the row shows.
    entry: DirEntry,
    /// The box-drawing tree prefix, empty at the top level — the same
    /// indicators as `cocomo-cli`'s tree output and the TUI's dir view.
    tree_prefix: SharedString,
}

impl ReportRow {
    /// The name cell's text: the tree prefix followed by the entry
    /// name.
    fn display_name(&self) -> String {
        format!("{}{}", self.tree_prefix, self.entry.name)
    }
}

/// Flatten `comparison` into the report's rows: depth-first, one row
/// per listed entry, each carrying the tree prefix its depth earns.
///
/// The report dialog lists the full comparison tree — the listing
/// [`cocomo_lib::report::ReportConfig::all`] produces: every entry the
/// report's status masks match, recursed into every subdirectory. A
/// changed dialog configuration must be mirrored in [`report_listed`].
pub(crate) fn report_rows(comparison: &DirComparison) -> Vec<ReportRow> {
    let mut rows = Vec::new();
    collect_report_rows(&comparison.entries, "", 0, &mut rows);
    rows
}

/// Recursively append the rows of one comparison level.
///
/// The listing filter applies at every depth, and the tree indicators
/// are computed after filtering, so `└─` always marks the last *listed*
/// sibling, exactly as in `cocomo-cli`'s tree rendering and the TUI's
/// dir view.
fn collect_report_rows(
    entries: &[DirEntry],
    prefix: &str,
    depth: usize,
    rows: &mut Vec<ReportRow>,
) {
    let listed: Vec<&DirEntry> = entries
        .iter()
        .filter(|entry| report_listed(entry))
        .collect();
    let count = listed.len();
    for (ix, entry) in listed.into_iter().enumerate() {
        // Box-drawing indicator and continuation, as in `cocomo-cli`:
        // the top-most level is flush left, deeper levels carry a
        // 3-character connector.
        let (indicator, continuation) = if depth == 0 {
            ("", "")
        } else if ix == count - 1 {
            ("\u{2514}\u{2500} ", "   ") // └─
        } else {
            ("\u{251c}\u{2500} ", "\u{2502}  ") // ├─ and │
        };
        rows.push(ReportRow {
            entry: (*entry).clone(),
            tree_prefix: SharedString::from(format!("{prefix}{indicator}")),
        });
        if let Some(sub) = &entry.sub_entries {
            collect_report_rows(
                &sub.entries,
                &format!("{prefix}{continuation}"),
                depth + 1,
                rows,
            );
        }
    }
}

/// The column widths that fit the widest `Size`, `Modified`, and `S`
/// cell text the formatters can produce plus the wider header,
/// measured with `measure` (text metrics, so tests can substitute a
/// stand-in for the window's text system).
fn worst_case_widths(
    rem: Pixels,
    measure: &mut dyn FnMut(&str) -> Pixels,
) -> (Pixels, Pixels, Pixels) {
    // The report table is not sortable, so the headers carry no
    // sort arrow; the header label alone must fit.
    let size_w = folder_table::WORST_SIZES
        .iter()
        .map(|worst| measure(worst))
        .max()
        .unwrap_or_default()
        .max(measure("Size"))
        + folder_table::cell_pad_x(rem);
    let date_w = measure(folder_table::WORST_DATE).max(measure("Modified"))
        + folder_table::cell_pad_x(rem);
    let status_w = STATUS_GLYPHS
        .iter()
        .map(|glyph| measure(glyph))
        .max()
        .unwrap_or_default()
        .max(measure("S"))
        + folder_table::cell_pad_x(rem);
    (size_w, date_w, status_w)
}

/// The report dialog's width that shows every entry name in full:
/// the fixed columns at their worst-case widths, the widest name cell
/// (tree prefix included) but never less than the Name column's
/// minimum, the trailing filler, and the dialog's chrome.
///
/// `measure` produces cell-text widths in the table's style. The
/// caller caps the result at the window width fraction the dialog may
/// cover; under that cap the Name column then fits the widest name
/// exactly.
pub(crate) fn desired_width(
    rows: &[ReportRow],
    rem: Pixels,
    measure: &mut dyn FnMut(&str) -> Pixels,
) -> Pixels {
    let (size_w, date_w, status_w) = worst_case_widths(rem, measure);
    let fixed = size_w * 2. + date_w * 2. + status_w;
    let name_w = rows
        .iter()
        .map(|row| measure(&row.display_name()))
        .max()
        .unwrap_or_default()
        + folder_table::cell_pad_x(rem);
    let name_w = name_w.max(rems(NAME_MIN_REMS).to_pixels(rem));
    fixed + name_w + folder_table::LAST_EMPTY_COL + DIALOG_CHROME
}

/// Whether the report lists `entry`: the status masks of the dialog's
/// [`cocomo_lib::report::ReportConfig::all`] — equal, different, and
/// orphan — cover every status bitmap except a lone
/// [`DirEntryStatus::Unresolvable`] link.
fn report_listed(entry: &DirEntry) -> bool {
    entry.status.intersects(
        DirEntryStatus::EQUAL
            | DirEntryStatus::DIFFERENT
            | DirEntryStatus::ORPHAN,
    )
}

/// Read-only [`TableDelegate`] over a fixed list of report rows.
///
/// The columns read left-to-right as `Name`, `Size`, `Modified`, `S`,
/// `Size`, `Modified`, mirroring the TUI's dir view: the Name column
/// carries the tree prefix and stretches over the remaining width, the
/// two size columns are right-aligned and measured to their worst-case
/// cell content, the two Modified columns carry left-aligned dates
/// under a left-aligned header, and the `S` lane is a single centered
/// glyph. Every header's alignment matches its column's data. The
/// sizing follows [`crate::folder_table::FolderTableDelegate`]'s
/// pattern.
pub(crate) struct ReportTableDelegate {
    rows: Vec<ReportRow>,
    columns: Vec<Column>,
    /// The session's color overrides merged over the global ones at
    /// construction, so the dialog paints with the colors the session
    /// was configured with.
    overrides: ColorOverrides,
    /// Measured widths of the `Size`, `Modified`, and `S` columns and
    /// the rem basis they were measured at, sized from the worst-case
    /// cell content so the columns never move as data changes. `None`
    /// until the first prepaint measures them; a changed rem basis (a
    /// zoom) re-measures.
    content_widths: Option<(Pixels, Pixels, Pixels, Pixels)>,
}

impl ReportTableDelegate {
    /// Create a delegate over `rows`, painting with `overrides`.
    ///
    /// `rem` is the window's rem size at construction; the cell paddings
    /// derive from it so they track zoom.
    pub(crate) fn new(
        rows: Vec<ReportRow>,
        overrides: ColorOverrides,
        rem: Pixels,
    ) -> Self {
        let base_rem = rem;
        let rem = |r: f32| rems(r).to_pixels(rem);
        // Placeholder widths for the content-sized columns; the real
        // values are measured from the worst-case cell content on the
        // first prepaint. The Name column carries no maximum: it takes
        // whatever width the viewport leaves.
        let size = |key: &str| {
            Column::new(key, "Size")
                .width(rem(5.))
                .text_right()
                .resizable(false)
                .movable(false)
        };
        let date = |key: &str| {
            // Left-aligned like the date cells, so the header sits
            // directly above the column's data (see `render_td`).
            Column::new(key, "Modified")
                .width(rem(11.))
                .resizable(false)
                .movable(false)
        };
        let mut delegate = Self {
            rows,
            columns: vec![
                // The stretchable name column: the tree prefix indents
                // the entry name by its depth.
                Column::new(COL_NAME, "Name")
                    .width(rem(16.))
                    .min_width(rem(NAME_MIN_REMS))
                    .resizable(false)
                    .movable(false),
                size(COL_SIZE_L),
                date(COL_DATE_L),
                // The single-glyph status lane between the two sides'
                // data columns.
                Column::new(COL_STATUS, "S")
                    .width(rem(1.75))
                    .text_center()
                    .resizable(false)
                    .movable(false),
                size(COL_SIZE_R),
                date(COL_DATE_R),
            ],
            overrides,
            content_widths: None,
        };
        delegate.apply_column_paddings(base_rem);
        delegate
    }

    /// Size the content-fitted columns to the worst-case cell text,
    /// headers included, and keep every column's rendered cell padding
    /// in sync with the rem basis.
    ///
    /// Runs from the table's prepaint hook — the only place with a
    /// `Window` for text measurement. The width depends on the cell
    /// format and the rem basis, not on the current data, so it is
    /// computed once per rem basis: only a changed `window.rem_size()`
    /// (a zoom) re-measures and re-sizes the columns. Returns whether
    /// any column width moved.
    pub(crate) fn ensure_content_widths(&mut self, window: &Window) -> bool {
        let rem = window.rem_size();
        if self
            .content_widths
            .is_some_and(|(_, _, _, measured_rem)| measured_rem == rem)
        {
            return false;
        }
        let (size_w, date_w, status_w) = worst_case_widths(rem, &mut |text| {
            folder_table::measure_text(text, window)
        });
        self.apply_column_paddings(rem);
        let changed = self.apply_content_widths(size_w, date_w, status_w);
        self.content_widths = Some((size_w, date_w, status_w, rem));
        changed
    }

    /// Size every column for the dialog's first frame, before the
    /// table is ever rendered: the content-fitted columns to the
    /// worst-case cell text and the Name column to what the dialog's
    /// width leaves for it.
    ///
    /// The first frame must already show the final layout. The
    /// prepaint hook sizes the columns from the rendered width, but a
    /// notify during prepaint cannot schedule the frame that would
    /// repaint them — a table sized only by the hook would show
    /// placeholder widths until an unrelated event (a mouse hover)
    /// redraws the window.
    ///
    /// The columns are measured with the cell's own text metrics —
    /// the monospace family at the `text_sm` size, the same basis
    /// [`desired_width`] uses for the dialog width — because the
    /// window's inherited style outside the table wrapper differs
    /// from the style the hook measures with. The measurement cache
    /// stays empty: the first prepaint re-measures with the rendered
    /// metrics and corrects these widths through its change reporting
    /// if they differ.
    pub(crate) fn prime_for_dialog(
        &mut self,
        window: &Window,
        mono: &SharedString,
        dialog_width: Pixels,
    ) {
        let rem = window.rem_size();
        let (size_w, date_w, status_w) = worst_case_widths(rem, &mut |text| {
            folder_table::measure_cell_text(text, window, rem, mono)
        });
        self.apply_column_paddings(rem);
        self.apply_content_widths(size_w, date_w, status_w);
        self.fit_name_column(dialog_width - DIALOG_CHROME);
    }

    /// Give the Name column the space `avail` leaves after the fixed
    /// columns, so the row content fills the table width and
    /// [`folder_table::LAST_EMPTY_COL`] stays as trailing padding.
    ///
    /// Returns `true` only when the width actually changed, so the
    /// per-frame measurement hook does not repaint a steady table.
    pub(crate) fn fit_name_column(&mut self, avail: Pixels) -> bool {
        let fixed =
            self.columns
                .iter()
                .enumerate()
                .fold(px(0.), |sum, (ix, col)| {
                    if ix == NAME_IX { sum } else { sum + col.width }
                });
        let min = self.columns[NAME_IX].min_width;
        let name = (avail - fixed - folder_table::LAST_EMPTY_COL).max(min);
        if self.columns[NAME_IX].width != name {
            self.columns[NAME_IX].width = name;
            true
        } else {
            false
        }
    }

    /// Give every column the rem-derived cell padding so the library
    /// applies scaled padding to rendered cells instead of its
    /// fixed-px default, following [`crate::folder_table`]'s cell
    /// metrics. The halves together match [`folder_table::cell_pad_x`],
    /// the total the width math counts.
    fn apply_column_paddings(&mut self, rem: Pixels) {
        let pad_x = folder_table::cell_pad_x(rem) / 2.;
        let pad_y = folder_table::cell_pad_y(rem);
        for col in &mut self.columns {
            col.paddings = Some(gpui::Edges {
                left: pad_x,
                right: pad_x,
                top: pad_y,
                bottom: pad_y,
            });
        }
    }

    /// Apply the measured widths to the two size, two date, and status
    /// columns. Returns whether any width actually changed.
    fn apply_content_widths(
        &mut self,
        size_w: Pixels,
        date_w: Pixels,
        status_w: Pixels,
    ) -> bool {
        let mut changed = false;
        for (key, width) in [
            (COL_SIZE_L, size_w),
            (COL_DATE_L, date_w),
            (COL_STATUS, status_w),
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
}

impl TableDelegate for ReportTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns[col_ix].clone()
    }

    fn render_last_empty_col(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        // Trailing filler: absorbs any rounding left by the stretched
        // Name column so row content always reaches the table's edge.
        h_flex()
            .flex_1()
            .min_w(folder_table::LAST_EMPTY_COL)
            .h_full()
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        // The row id derives from the entry's domain path, falling back
        // to its name when neither side carries one.
        let id = self
            .rows
            .get(row_ix)
            .map(|row| {
                row.entry
                    .left
                    .as_ref()
                    .map(|info| info.path.clone())
                    .or_else(|| {
                        row.entry.right.as_ref().map(|info| info.path.clone())
                    })
                    .unwrap_or_else(|| row.entry.name.clone())
            })
            .unwrap_or_default();
        div().id(ElementId::from(id))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(row) = self.rows.get(row_ix) else {
            return div().into_any_element();
        };
        let entry = &row.entry;
        let theme = cx.theme();
        match self.columns[col_ix].key.as_ref() {
            COL_STATUS => {
                // The report is a snapshot of the comparison; the
                // session's ignore list is display state that the saved
                // report does not carry, so every entry keeps its
                // comparison verdict.
                let (glyph, role) = color::status_glyph(entry, false);
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_weight(FontWeight(700.))
                    .child(
                        div()
                            .text_color(role.resolve(theme, &self.overrides))
                            .child(glyph),
                    )
                    .into_any_element()
            }
            // The tree prefix indents the entry by its depth, as in the
            // TUI's dir view. The line box can outgrow the row's fixed
            // content height, so a `size_full` truncate box would clip
            // the glyphs; centering a content-sized box keeps the text
            // inside the row for any font metrics.
            COL_NAME => {
                let name = row.display_name();
                h_flex()
                    .size_full()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(name.clone().test_text(name)),
                    )
                    .into_any_element()
            }
            COL_SIZE_L | COL_SIZE_R => {
                let side = if self.columns[col_ix].key.as_ref() == COL_SIZE_R {
                    Side::Right
                } else {
                    Side::Left
                };
                let size = match side {
                    Side::Left => entry.left.as_ref().map(|info| info.size),
                    Side::Right => entry.right.as_ref().map(|info| info.size),
                };
                let role = color::side_role(entry, side, false);
                let label = size_label(size);
                // Right-aligned like the text report; centered
                // vertically so the line box cannot sit low in the row.
                h_flex()
                    .size_full()
                    .items_center()
                    .justify_end()
                    .text_color(role.resolve(theme, &self.overrides))
                    .child(label.clone().test_text(label))
                    .into_any_element()
            }
            COL_DATE_L | COL_DATE_R => {
                let side = if self.columns[col_ix].key.as_ref() == COL_DATE_R {
                    Side::Right
                } else {
                    Side::Left
                };
                let modified = match side {
                    Side::Left => {
                        entry.left.as_ref().map(|info| info.modified.as_str())
                    }
                    Side::Right => {
                        entry.right.as_ref().map(|info| info.modified.as_str())
                    }
                };
                let role = color::side_role(entry, side, false);
                // The absent side of an orphan stays blank, as in the
                // TUI's dir view. Left-aligned under the left-aligned
                // header; centered vertically so the line box cannot
                // sit low in the row.
                let label = modified.map(format_modified).unwrap_or_default();
                h_flex()
                    .size_full()
                    .items_center()
                    .justify_start()
                    .text_color(role.resolve(theme, &self.overrides))
                    .child(label.clone().test_text(label))
                    .into_any_element()
            }
            _ => div().into_any_element(),
        }
    }

    fn cell_label(
        &self,
        row_ix: usize,
        col_ix: usize,
        _: &App,
    ) -> Option<SharedString> {
        let row = self.rows.get(row_ix)?;
        let entry = &row.entry;
        match self.columns[col_ix].key.as_ref() {
            COL_STATUS => Some(color::status_glyph(entry, false).0.into()),
            // The tree prefix is decoration; the label names the entry.
            COL_NAME => Some(entry.name.as_str().into()),
            COL_SIZE_L => Some(
                size_label(entry.left.as_ref().map(|info| info.size)).into(),
            ),
            COL_SIZE_R => Some(
                size_label(entry.right.as_ref().map(|info| info.size)).into(),
            ),
            COL_DATE_L => entry
                .left
                .as_ref()
                .map(|info| format_modified(&info.modified).into()),
            COL_DATE_R => entry
                .right
                .as_ref()
                .map(|info| format_modified(&info.modified).into()),
            _ => None,
        }
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_1()
            .text_color(cx.theme().muted_foreground)
            .child(div().child("No entries"))
            .child(
                div()
                    .text_xs()
                    .child("The compared folders have nothing to report."),
            )
            .into_any_element()
    }
}

/// The size cell text: the human-readable size, or `-` when the entry
/// has no data on that side, as in the text report.
fn size_label(size: Option<u64>) -> String {
    size.map(folder_table::format_size)
        .unwrap_or_else(|| "-".to_string())
}

/// The path header bar above the report table: the two compared paths
/// separated by `⇄`, as the TUI's dir view titles its table. Each path
/// truncates and carries the full path as a tooltip.
pub(crate) fn render_path_header(
    left: &str,
    right: &str,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .items_center()
        .bg(theme.muted)
        .border_b_1()
        .border_color(theme.border)
        .child(path_half(left, "report-path-left"))
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.muted_foreground)
                .child("⇄"),
        )
        .child(path_half(right, "report-path-right"))
        .into_any_element()
}

/// One side of the path header: the truncated path with the full path
/// as a tooltip.
fn path_half(path: &str, id: &'static str) -> Div {
    let tooltip_path = path.to_string();
    h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .px_2()
        .py_1()
        .child(
            div()
                .id(ElementId::Name(id.into()))
                .truncate()
                .tooltip(move |window, cx| {
                    Tooltip::new(tooltip_path.clone()).build(window, cx)
                })
                .child(path.to_string())
                // Observed so UI tests can assert the path header
                // reached the screen; a no-op outside test builds.
                .test_support(),
        )
}

/// The summary status strip below the report table, mirroring the
/// folder view's status bar: the comparison's entry counts on the left,
/// and an error count in the danger color on the right when the
/// comparison reported errors.
pub(crate) fn render_summary_strip(
    counts: &ReportCounts,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let mut bar = StatusBar::new().left(
        h_flex()
            .items_center()
            .gap_3()
            .child(status_count("Total", counts.total, theme))
            .child(status_count("Same", counts.same, theme))
            .child(status_count("Diff", counts.different, theme))
            .child(status_count("Orphans", counts.orphans, theme)),
    );
    let mut status = Vec::new();
    if counts.errors > 0 {
        status.push(
            div()
                .text_color(theme.danger)
                .child(format!("Errors: {}", counts.errors))
                .into_any_element(),
        );
    }
    if !counts.warnings.is_empty() {
        status.push(
            div()
                .text_color(theme.warning)
                .child(format!("Warnings: {}", counts.warnings.len()))
                .into_any_element(),
        );
    }
    if !status.is_empty() {
        bar = bar.right(h_flex().items_center().gap_3().children(status));
    }
    bar.into_any_element()
}

/// Format one row of the saved table — the header row or an entry row —
/// at the given column widths: the dialog's column alignment in text,
/// the Name column stretching left, the Size columns right-aligned, the
/// Modified columns left-aligned, and the `S` lane centered. The
/// `$`-suffixed specs capture the widths from this function's scope.
fn format_file_row<S: AsRef<str>>(
    cells: [S; 6],
    widths: [usize; 6],
) -> String {
    let [name_w, size_l_w, date_l_w, status_w, size_r_w, date_r_w] = widths;
    format!(
        "{:<name_w$} {:>size_l_w$} {:<date_l_w$} {:^status_w$} {:>size_r_w$} \
         {:<date_r_w$}",
        cells[0].as_ref(),
        cells[1].as_ref(),
        cells[2].as_ref(),
        cells[3].as_ref(),
        cells[4].as_ref(),
        cells[5].as_ref(),
    )
}

/// The saved report's text: the dialog's layout as a plain-text table.
///
/// Mirrors what the dialog shows — the two compared paths separated by
/// `⇄` above the entry table, the table's columns with the dialog's
/// alignment and sizing, and the summary counts below. The cell texts
/// are the dialog's own — the tree prefix included — and the column
/// widths follow the dialog's: the size and Modified lanes never fall
/// below their worst-case cell text, so every row lines up under the
/// header.
pub(crate) fn report_file_text(
    left: &str,
    right: &str,
    rows: &[ReportRow],
    counts: &ReportCounts,
) -> String {
    // The cell texts of every row in column order, formatted exactly
    // as the dialog's cells are.
    let cells: Vec<[String; 6]> = rows
        .iter()
        .map(|row| {
            let entry = &row.entry;
            [
                row.display_name(),
                size_label(entry.left.as_ref().map(|info| info.size)),
                entry
                    .left
                    .as_ref()
                    .map(|info| format_modified(&info.modified))
                    .unwrap_or_default(),
                color::status_glyph(entry, false).0.to_string(),
                size_label(entry.right.as_ref().map(|info| info.size)),
                entry
                    .right
                    .as_ref()
                    .map(|info| format_modified(&info.modified))
                    .unwrap_or_default(),
            ]
        })
        .collect();
    // The header labels, in column order.
    let headers = ["Name", "Size", "Modified", "S", "Size", "Modified"];
    // The widest actual cell text per column, in characters.
    let content: [usize; 6] = std::array::from_fn(|col| {
        cells
            .iter()
            .map(|cell| cell[col].chars().count())
            .max()
            .unwrap_or_default()
    });
    // Column widths in characters, mirroring the dialog's sizing: the
    // Size and Modified lanes never fall below the worst-case cell
    // text the formatters can produce — [`worst_case_widths`] counted
    // in characters — and grow with the widest actual cell so nothing
    // truncates. Both size columns share one width and both Modified
    // columns the other, so the lanes sit where the dialog puts them.
    let worst_size = folder_table::WORST_SIZES
        .iter()
        .map(|worst| worst.chars().count())
        .max()
        .unwrap_or_default();
    let worst_date = folder_table::WORST_DATE.chars().count();
    let size_w = content[1]
        .max(content[4])
        .max(worst_size)
        .max(headers[1].chars().count());
    let date_w = content[2]
        .max(content[5])
        .max(worst_date)
        .max(headers[2].chars().count());
    let widths = [
        content[0].max(headers[0].chars().count()),
        size_w,
        date_w,
        content[3].max(headers[3].chars().count()),
        size_w,
        date_w,
    ];

    let mut buf = String::new();
    // The path header bar above the table.
    writeln!(buf, "{left} ⇄ {right}").ok();
    writeln!(buf).ok();
    if cells.is_empty() {
        // The dialog's empty-table state.
        writeln!(buf, "No entries").ok();
        writeln!(buf, "The compared folders have nothing to report.").ok();
    } else {
        writeln!(buf, "{}", format_file_row(headers, widths)).ok();
        for cell in cells {
            writeln!(buf, "{}", format_file_row(cell, widths)).ok();
        }
    }
    writeln!(buf).ok();
    // The summary strip below the table.
    writeln!(
        buf,
        "Total {}  Same {}  Diff {}  Orphans {}",
        counts.total, counts.same, counts.different, counts.orphans,
    )
    .ok();
    if counts.errors > 0 {
        writeln!(buf, "Errors: {}", counts.errors).ok();
    }
    if !counts.warnings.is_empty() {
        writeln!(buf, "Warnings: {}", counts.warnings.len()).ok();
        for warning in &counts.warnings {
            writeln!(buf, "  {warning}").ok();
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cocomo_lib::{DirEntryStatus, EntryInfo, ScanWarning};

    use super::*;

    fn entry(
        name: &str,
        status: DirEntryStatus,
        sub_entries: Option<DirComparison>,
    ) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            status,
            left: Some(EntryInfo {
                name: name.to_string(),
                path: format!("/left/{name}"),
                size: 4,
                modified: "2026-01-01T00:00:00+00:00".to_string(),
                is_dir: sub_entries.is_some(),
                ..Default::default()
            }),
            right: None,
            center: None,
            sub_entries: sub_entries.map(Arc::new),
            name_conflict: false,
        }
    }

    fn comparison(entries: Vec<DirEntry>) -> DirComparison {
        DirComparison {
            entries,
            counts: Default::default(),
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn size_label_formats_sizes_and_marks_missing_sides() {
        assert_eq!(size_label(Some(0)), "0B");
        assert_eq!(size_label(Some(512)), "512B");
        assert_eq!(size_label(Some(1536)), "1.5K");
        assert_eq!(size_label(Some(1024 * 1024 * 3)), "3.0M");
        // The missing side reads as `-`, as in the text report.
        assert_eq!(size_label(None), "-");
    }

    #[test]
    fn report_rows_prefixes_the_tree_indicators() {
        // The fixture mirrors `cocomo-cli`'s tree rendering test:
        //     level 1a/
        //     ├─ level 2a
        //     ├─ level 2b
        //     │  └─ level 3a
        //     └─ level 2c
        //     level 1b
        let comparison = comparison(vec![
            entry(
                "level 1a",
                DirEntryStatus::Equal,
                Some(comparison(vec![
                    entry("level 2a", DirEntryStatus::Equal, None),
                    entry(
                        "level 2b",
                        DirEntryStatus::Equal,
                        Some(comparison(vec![entry(
                            "level 3a",
                            DirEntryStatus::Equal,
                            None,
                        )])),
                    ),
                    entry("level 2c", DirEntryStatus::Equal, None),
                ])),
            ),
            entry("level 1b", DirEntryStatus::Equal, None),
        ]);
        let rows = report_rows(&comparison);
        let prefixes: Vec<&str> =
            rows.iter().map(|row| row.tree_prefix.as_str()).collect();
        assert_eq!(
            prefixes,
            [
                "",
                "\u{251c}\u{2500} ",           // ├─
                "\u{251c}\u{2500} ",           // ├─
                "\u{2502}  \u{2514}\u{2500} ", // │  └─
                "\u{2514}\u{2500} ",           // └─
                "",
            ]
        );
        let names: Vec<&str> =
            rows.iter().map(|row| row.entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "level 1a", "level 2a", "level 2b", "level 3a", "level 2c",
                "level 1b",
            ]
        );
    }

    #[test]
    fn report_rows_skip_unlisted_statuses() {
        // A lone `Unresolvable` link falls outside the report's status
        // masks, exactly as the text report leaves it out.
        let comparison = comparison(vec![
            entry("same.txt", DirEntryStatus::Equal, None),
            entry("broken.link", DirEntryStatus::Unresolvable, None),
        ]);
        let rows = report_rows(&comparison);
        let names: Vec<&str> =
            rows.iter().map(|row| row.entry.name.as_str()).collect();
        assert_eq!(names, ["same.txt"]);
    }

    #[test]
    fn content_widths_fit_the_worst_case_cell_and_header() {
        let rem = px(16.);
        // A stand-in measure: 10 px per character, no font metrics.
        let (size_w, date_w, status_w) = worst_case_widths(rem, &mut |text| {
            px(text.chars().count() as f32 * 10.)
        });
        let pad = folder_table::cell_pad_x(rem);
        // The widest size text is 7 characters, the widest date text
        // 19, the status lane a single glyph; every header is narrower.
        assert_eq!(size_w, px(7. * 10. + pad.as_f32()));
        assert_eq!(date_w, px(19. * 10. + pad.as_f32()));
        assert_eq!(status_w, px(1. * 10. + pad.as_f32()));
    }

    #[test]
    fn desired_width_fits_the_widest_name_cell() {
        let rem = px(16.);
        // The widest cell text is the depth-1 entry with its `└─ `
        // prefix: 3 prefix characters plus 34 name characters, wider
        // than the Name column's minimum so the name drives the width.
        let rows = report_rows(&comparison(vec![entry(
            "dir",
            DirEntryStatus::Equal,
            Some(comparison(vec![entry(
                "a-name-wider-than-the-column-floor",
                DirEntryStatus::Equal,
                None,
            )])),
        )]));
        // A stand-in measure: 10 px per character, no font metrics.
        let width = desired_width(&rows, rem, &mut |text| {
            px(text.chars().count() as f32 * 10.)
        });
        let (size_w, date_w, status_w) = worst_case_widths(rem, &mut |text| {
            px(text.chars().count() as f32 * 10.)
        });
        let expected = size_w * 2.
            + date_w * 2.
            + status_w
            + px(37. * 10.)
            + folder_table::cell_pad_x(rem)
            + folder_table::LAST_EMPTY_COL
            + DIALOG_CHROME;
        assert_eq!(width, expected);
    }

    #[test]
    fn desired_width_honours_the_name_floor_for_short_lists() {
        let rem = px(16.);
        // An empty report has no name to fit; the dialog stays wide
        // enough for the Name column's minimum.
        let width = desired_width(&[], rem, &mut |text| {
            px(text.chars().count() as f32 * 10.)
        });
        let (size_w, date_w, status_w) = worst_case_widths(rem, &mut |text| {
            px(text.chars().count() as f32 * 10.)
        });
        let expected = size_w * 2.
            + date_w * 2.
            + status_w
            + rems(NAME_MIN_REMS).to_pixels(rem)
            + folder_table::LAST_EMPTY_COL
            + DIALOG_CHROME;
        assert_eq!(width, expected);
    }

    #[test]
    fn report_file_text_resembles_the_dialog_layout() {
        // A two-level tree — `docs` with one child — plus a lone entry.
        let comparison = comparison(vec![
            entry(
                "docs",
                DirEntryStatus::Equal,
                Some(comparison(vec![entry(
                    "readme.md",
                    DirEntryStatus::Equal,
                    None,
                )])),
            ),
            entry("old.txt", DirEntryStatus::Equal, None),
        ]);
        let rows = report_rows(&comparison);
        let counts = ReportCounts {
            total: 3,
            same: 3,
            different: 0,
            orphans: 0,
            errors: 0,
            warnings: Vec::new(),
        };
        let text =
            report_file_text("/left/root", "/right/root", &rows, &counts);
        let lines: Vec<&str> = text.lines().collect();
        // The path header bar, then the table.
        assert_eq!(lines[0], "/left/root ⇄ /right/root");
        assert_eq!(lines[1], "");
        // The widths the dialog's sizing earns: the tree-prefixed name
        // is 12 characters, the size and Modified lanes sit at their
        // worst-case widths (7 and 19 characters, shared by both
        // sides), the `S` lane a single glyph.
        let header = format!(
            "{:<12} {:>7} {:<19} {:^1} {:>7} {:<19}",
            "Name", "Size", "Modified", "S", "Size", "Modified",
        );
        assert_eq!(lines[2], header);
        // The rows carry the tree prefixes and the dialog's cell
        // texts; the missing right side reads `-` for its size and
        // stays blank for its date.
        let row = |name: &str| {
            format!(
                "{:<12} {:>7} {:<19} {:^1} {:>7} {:<19}",
                name, "4B", "2026-01-01 00:00:00", "=", "-", "",
            )
        };
        assert_eq!(lines[3], row("docs"));
        assert_eq!(lines[4], row("\u{2514}\u{2500} readme.md"));
        assert_eq!(lines[5], row("old.txt"));
        // The summary strip below the table.
        assert_eq!(lines[6], "");
        assert_eq!(lines[7], "Total 3  Same 3  Diff 0  Orphans 0");
        assert_eq!(lines.len(), 8);
    }

    #[test]
    fn report_file_text_reports_the_empty_state_and_errors() {
        let counts = ReportCounts {
            total: 0,
            same: 0,
            different: 0,
            orphans: 0,
            errors: 2,
            warnings: Vec::new(),
        };
        let text = report_file_text("/left", "/right", &[], &counts);
        assert_eq!(
            text,
            "/left ⇄ /right\n\nNo entries\nThe compared folders have nothing \
             to report.\n\nTotal 0  Same 0  Diff 0  Orphans 0\nErrors: 2\n"
        );
    }

    #[test]
    fn report_counts_and_text_list_warnings_alongside_errors() {
        let mut comparison = comparison(vec![]);
        let warning = ScanWarning {
            provider: "zip `a.zip`".to_string(),
            entry: "../evil\u{1b}[31m.txt".to_string(),
        };
        comparison.warnings.push(warning);
        let counts = ReportCounts::from_comparison(&comparison);
        assert_eq!(counts.errors, 0);
        assert_eq!(
            counts.warnings,
            vec![
                "provider `zip `a.zip`` skipped rejected entry \
                 `../evil\\e[31m.txt`"
                    .to_string()
            ]
        );
        let text = report_file_text("/left", "/right", &[], &counts);
        assert!(
            text.contains(
                "Warnings: 1\n  provider `zip `a.zip`` skipped rejected \
                 entry `../evil\\e[31m.txt`\n"
            ),
            "warnings missing from the report text:\n{text}"
        );
        assert!(!text.contains('\u{1b}'));
    }
}
