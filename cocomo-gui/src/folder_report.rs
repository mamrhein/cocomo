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
//! The dialog mirrors the folder compare view's layout: a path header
//! bar with the two compared roots, the striped entry table, and a
//! summary status strip. [`ReportTableDelegate`] is a plain view over
//! the flat entry list [`cocomo_lib::report::report_entries`] produces —
//! the dialog shows a snapshot of one comparison, so there is no state
//! to observe, no selection, and no sorting.

use cocomo_lib::{ColorOverrides, DirComparison, DirEntry};
use gpui::{
    AnyElement, App, Context, Div, ElementId, FontWeight, IntoElement, Pixels,
    SharedString, Stateful, StatefulInteractiveElement as _,
    TestSupportExt as _, Window,
    base::TestTextExt as _,
    component::{
        ActiveTheme, Theme, h_flex,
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
    ui::status_count,
};

/// Column keys, matched in [`ReportTableDelegate::render_td`].
const COL_STATUS: &str = "status";
const COL_NAME: &str = "name";
const COL_SIZE_L: &str = "size_l";
const COL_SIZE_R: &str = "size_r";

/// Index of the stretchable Name column.
const NAME_IX: usize = 1;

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
        }
    }
}

/// Read-only [`TableDelegate`] over a fixed list of report entries.
///
/// The columns read left-to-right as `Status`, `Name`, `Left Size`,
/// `Right Size`, mirroring the text report's columns. The status glyph
/// carries the comparison's verdict in its semantic color; the size
/// columns are measured to their worst-case cell content and the Name
/// column stretches over the remaining width, following
/// [`crate::folder_table::FolderTableDelegate`]'s sizing pattern.
pub(crate) struct ReportTableDelegate {
    entries: Vec<DirEntry>,
    columns: Vec<Column>,
    /// The session's color overrides merged over the global ones at
    /// construction, so the dialog paints with the colors the session
    /// was configured with.
    overrides: ColorOverrides,
    /// Measured width of the two size columns and the rem basis it was
    /// measured at, sized from the worst-case cell content so the
    /// columns never move as data changes. `None` until the first
    /// prepaint measures it; a changed rem basis (a zoom) re-measures.
    content_widths: Option<(Pixels, Pixels)>,
}

impl ReportTableDelegate {
    /// Create a delegate over `entries`, painting with `overrides`.
    ///
    /// `rem` is the window's rem size at construction; the cell paddings
    /// derive from it so they track zoom.
    pub(crate) fn new(
        entries: Vec<DirEntry>,
        overrides: ColorOverrides,
        rem: Pixels,
    ) -> Self {
        let base_rem = rem;
        let rem = |r: f32| rems(r).to_pixels(rem);
        // Placeholder widths for the content-sized columns; the real
        // values are measured from the worst-case cell content on the
        // first prepaint. The Name column carries no maximum: it takes
        // whatever width the viewport leaves.
        let mut delegate = Self {
            entries,
            columns: vec![
                Column::new(COL_STATUS, "Status")
                    .width(rem(4.))
                    .text_center()
                    .resizable(false)
                    .movable(false),
                Column::new(COL_NAME, "Name")
                    .width(rem(16.))
                    .min_width(rem(8.))
                    .resizable(false)
                    .movable(false),
                Column::new(COL_SIZE_L, "Left Size")
                    .width(rem(6.))
                    .text_right()
                    .resizable(false)
                    .movable(false),
                Column::new(COL_SIZE_R, "Right Size")
                    .width(rem(6.))
                    .text_right()
                    .resizable(false)
                    .movable(false),
            ],
            overrides,
            content_widths: None,
        };
        delegate.apply_column_paddings(base_rem);
        delegate
    }

    /// Size the size columns to the worst-case cell text, headers
    /// included, and keep every column's rendered cell padding in sync
    /// with the rem basis.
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
            .is_some_and(|(_, measured_rem)| measured_rem == rem)
        {
            return false;
        }
        let size_w = self.worst_case_widths(rem, &mut |text| {
            folder_table::measure_text(text, window)
        });
        self.apply_column_paddings(rem);
        let changed = self.apply_content_widths(size_w);
        self.content_widths = Some((size_w, rem));
        changed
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

    /// The column width that fits the widest size text the formatter
    /// can produce plus the wider header, measured with `measure`
    /// (text metrics, so tests can substitute a stand-in for the
    /// window's text system).
    fn worst_case_widths(
        &self,
        rem: Pixels,
        measure: &mut dyn FnMut(&str) -> Pixels,
    ) -> Pixels {
        // The report table is not sortable, so the headers carry no
        // sort arrow; the header label alone must fit.
        folder_table::WORST_SIZES
            .iter()
            .map(|worst| measure(worst))
            .max()
            .unwrap_or_default()
            .max(measure("Left Size"))
            .max(measure("Right Size"))
            + folder_table::cell_pad_x(rem)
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

    /// Apply the measured size width to both size columns. Returns
    /// whether any width actually changed.
    fn apply_content_widths(&mut self, size_w: Pixels) -> bool {
        let mut changed = false;
        for key in [COL_SIZE_L, COL_SIZE_R] {
            let col = self
                .columns
                .iter_mut()
                .find(|col| col.key == key)
                .expect("column defined in `new`");
            if col.width != size_w {
                col.width = size_w;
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
        self.entries.len()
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
            .entries
            .get(row_ix)
            .map(|entry| {
                entry
                    .left
                    .as_ref()
                    .map(|info| info.path.clone())
                    .or_else(|| {
                        entry.right.as_ref().map(|info| info.path.clone())
                    })
                    .unwrap_or_else(|| entry.name.clone())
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
        let Some(entry) = self.entries.get(row_ix) else {
            return div().into_any_element();
        };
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
            // The compare view centers the entry name in a
            // content-sized truncate box. The line box can outgrow the
            // row's fixed content height, so a `size_full` truncate box
            // would clip the glyphs; centering a content-sized box keeps
            // the text inside the row for any font metrics.
            COL_NAME => {
                h_flex()
                    .size_full()
                    .items_center()
                    .child(div().flex_1().min_w_0().truncate().child(
                        entry.name.clone().test_text(entry.name.clone()),
                    ))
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
            _ => div().into_any_element(),
        }
    }

    fn cell_label(
        &self,
        row_ix: usize,
        col_ix: usize,
        _: &App,
    ) -> Option<SharedString> {
        let entry = self.entries.get(row_ix)?;
        match self.columns[col_ix].key.as_ref() {
            COL_STATUS => Some(color::status_glyph(entry, false).0.into()),
            COL_NAME => Some(entry.name.as_str().into()),
            COL_SIZE_L => Some(
                size_label(entry.left.as_ref().map(|info| info.size)).into(),
            ),
            COL_SIZE_R => Some(
                size_label(entry.right.as_ref().map(|info| info.size)).into(),
            ),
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

/// The path header bar above the report table: the left compared path
/// on the leading half, the right path on the trailing half, mirroring
/// the folder view's base-dir bar. Each half truncates its path and
/// carries the full path as a tooltip.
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
        .child(path_half("Left", left, "report-path-left", theme))
        .child(path_half("Right", right, "report-path-right", theme))
        .into_any_element()
}

/// One side of the path header: a muted side label plus the truncated
/// path with the full path as a tooltip.
fn path_half(
    label: &'static str,
    path: &str,
    id: &'static str,
    theme: &Theme,
) -> Div {
    let tooltip_path = path.to_string();
    h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.muted_foreground)
                .child(label),
        )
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
    if counts.errors > 0 {
        bar = bar.right(
            div()
                .text_color(theme.danger)
                .child(format!("Errors: {}", counts.errors)),
        );
    }
    bar.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_label_formats_sizes_and_marks_missing_sides() {
        assert_eq!(size_label(Some(0)), "0B");
        assert_eq!(size_label(Some(512)), "512B");
        assert_eq!(size_label(Some(1536)), "1.5K");
        assert_eq!(size_label(Some(1024 * 1024 * 3)), "3.0M");
        // The missing side reads as `-`, as in the text report.
        assert_eq!(size_label(None), "-");
    }
}
