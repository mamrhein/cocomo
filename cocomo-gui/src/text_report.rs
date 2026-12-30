// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Snapshot model for the text compare report.
//!
//! [`TextReport`] captures everything the report dialog and the saved
//! report file need from a [`crate::text_diff::TextDiffSession`] without
//! borrowing the session: both compared file bars, the summary metrics,
//! the difference sections, and the status line data.
//!
//! [`report_file_text`] renders the snapshot as plain text with the same
//! structure the dialog presents: per-side file bars, summary metrics,
//! the sections list, and a status summary.

use std::fmt::Write as _;

use gpui::{
    AnyElement, App, Context, Div, ElementId, IntoElement, Pixels,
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
    folder_table,
    text_diff::{InfoStats, SectionKind},
};

/// Column keys, matched in [`TextReportTableDelegate::render_td`].
const COL_NUMBER: &str = "number";
const COL_KIND: &str = "kind";
const COL_LEFT: &str = "left";
const COL_RIGHT: &str = "right";

/// The report dialog's horizontal chrome the table width math must
/// clear: the dialog surface's 16 px body padding on each side plus
/// its 1 px border, matching the folder report.
const DIALOG_CHROME: Pixels = px(34.);

/// Minimum column widths in rems, so a short report still lays out
/// readable columns.
const NUMBER_MIN_REMS: f32 = 2.5;
const KIND_MIN_REMS: f32 = 9.;
const RANGE_MIN_REMS: f32 = 5.;

/// Per-side file-bar data of a text report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextReportSide {
    /// Display path of the compared file.
    pub(crate) path: String,
    /// File-bar metadata line (modified · size · line endings).
    pub(crate) meta_label: String,
}

impl TextReportSide {
    /// Build a side from its display path and metadata line.
    pub(crate) fn new(path: String, meta_label: String) -> Self {
        Self { path, meta_label }
    }
}

/// Inclusive line range of a section on one side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LineRange {
    /// First line number of the section on this side, if any.
    pub(crate) start: Option<usize>,
    /// Last line number of the section on this side, if any.
    pub(crate) end: Option<usize>,
}

impl LineRange {
    /// Build a range from its endpoints.
    pub(crate) fn new(start: Option<usize>, end: Option<usize>) -> Self {
        Self { start, end }
    }

    /// Format the range as `start-end`, using `—` for missing endpoints.
    pub(crate) fn label(&self) -> String {
        let endpoint = |n: Option<usize>| {
            n.map(|n| n.to_string()).unwrap_or_else(|| "—".into())
        };
        format!("{}-{}", endpoint(self.start), endpoint(self.end))
    }
}

/// One difference section of a text report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextReportSection {
    /// One-based section number.
    pub(crate) number: usize,
    /// Aggregated kind of the section's rows.
    pub(crate) kind: SectionKind,
    /// Whether every row of the section is minor.
    pub(crate) minor: bool,
    /// Line range covered on the left side.
    pub(crate) left: LineRange,
    /// Line range covered on the right side.
    pub(crate) right: LineRange,
}

impl TextReportSection {
    /// Display label of the section kind.
    pub(crate) fn kind_label(&self) -> &'static str {
        kind_label(self.kind)
    }
}

/// Owned snapshot of a text compare session's report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextReport {
    /// Left compared file bar.
    pub(crate) left: TextReportSide,
    /// Right compared file bar.
    pub(crate) right: TextReportSide,
    /// Summary metrics of the comparison.
    pub(crate) stats: InfoStats,
    /// Load-duration label, if a load completed.
    pub(crate) load_label: Option<String>,
    /// Alignment label `left:right` of the selected row.
    pub(crate) alignment_label: String,
    /// Difference sections in document order.
    pub(crate) sections: Vec<TextReportSection>,
}

impl TextReport {
    /// Status summary combining section and change counts with the load
    /// label, mirroring the view's status bar.
    pub(crate) fn status_summary(&self) -> String {
        let mut parts = vec![
            format!("Sections: {}", self.stats.sections),
            format!("Changes: {}", self.stats.changes),
        ];
        if let Some(label) = &self.load_label {
            parts.push(label.clone());
        }
        parts.join(" · ")
    }
}

/// Format a section kind label for the saved file.
fn kind_label(kind: SectionKind) -> &'static str {
    match kind {
        SectionKind::Insert => "Insert",
        SectionKind::Delete => "Delete",
        SectionKind::Change => "Change",
    }
}

/// Render the report snapshot as plain text, mimicking the dialog layout.
pub(crate) fn report_file_text(report: &TextReport) -> String {
    let mut out = String::new();
    out.push_str("Text compare report\n");
    out.push_str("===================\n\n");
    out.push_str(&format!("Left:  {}\n", report.left.path));
    out.push_str(&format!("Right: {}\n\n", report.right.path));
    out.push_str("File bars:\n");
    out.push_str(&format!("  Left   {}\n", report.left.path));
    out.push_str(&format!("         {}\n", report.left.meta_label));
    out.push_str(&format!("  Right  {}\n", report.right.path));
    out.push_str(&format!("         {}\n\n", report.right.meta_label));
    out.push_str(&format!("Left lines:  {}\n", report.stats.left_lines));
    out.push_str(&format!("Right lines: {}\n", report.stats.right_lines));
    out.push_str(&format!("Difference sections: {}\n", report.stats.sections));
    out.push_str(&format!("Inserted lines: {}\n", report.stats.insertions));
    out.push_str(&format!("Deleted lines: {}\n", report.stats.deletions));
    out.push_str(&format!("Changed lines: {}\n", report.stats.changes));
    out.push_str(&format!("Alignment: {}\n", report.alignment_label));
    if report.sections.is_empty() {
        out.push_str("\nNo difference sections.\n");
    } else {
        out.push_str("\nSections:\n");
        for section in &report.sections {
            out.push_str(&format!(
                "  #{} {:<6}{} left {} right {}\n",
                section.number,
                section.kind_label(),
                if section.minor { " (minor)" } else { "" },
                section.left.label(),
                section.right.label(),
            ));
        }
    }
    let _ = writeln!(out, "\n{}", report.status_summary());
    out
}

/// The kind cell text, marking sections whose rows are all minor.
fn kind_cell_text(section: &TextReportSection) -> String {
    if section.minor {
        format!("{} (minor)", section.kind_label())
    } else {
        section.kind_label().to_string()
    }
}

/// The widths of the report table's four columns: number, kind, and
/// both line ranges. Every column fits the wider of its header and its
/// content, floored at a per-column minimum in rems and padded with
/// the table's cell padding.
fn column_widths(
    sections: &[TextReportSection],
    rem: Pixels,
    measure: &mut dyn FnMut(&str) -> Pixels,
) -> [Pixels; 4] {
    let number = sections
        .iter()
        .map(|s| measure(&s.number.to_string()))
        .max()
        .unwrap_or_default()
        .max(measure("#"))
        .max(rems(NUMBER_MIN_REMS).to_pixels(rem));
    let kind = sections
        .iter()
        .map(|s| measure(&kind_cell_text(s)))
        .max()
        .unwrap_or_default()
        .max(measure("Kind"))
        .max(rems(KIND_MIN_REMS).to_pixels(rem));
    let left = sections
        .iter()
        .map(|s| measure(&s.left.label()))
        .max()
        .unwrap_or_default()
        .max(measure("Left"))
        .max(rems(RANGE_MIN_REMS).to_pixels(rem));
    let right = sections
        .iter()
        .map(|s| measure(&s.right.label()))
        .max()
        .unwrap_or_default()
        .max(measure("Right"))
        .max(rems(RANGE_MIN_REMS).to_pixels(rem));
    let pad = folder_table::cell_pad_x(rem);
    [number + pad, kind + pad, left + pad, right + pad]
}

/// The report dialog's width that shows every column in full: the four
/// column widths, the trailing filler, and the dialog's chrome.
pub(crate) fn desired_width(
    sections: &[TextReportSection],
    rem: Pixels,
    measure: &mut dyn FnMut(&str) -> Pixels,
) -> Pixels {
    let [number, kind, left, right] = column_widths(sections, rem, measure);
    number + kind + left + right + folder_table::LAST_EMPTY_COL + DIALOG_CHROME
}

/// The report dialog's file-bar header: both compared files side by
/// side with the view's per-pane path and metadata lines, separated by
/// a divider.
pub(crate) fn render_file_bar_header(
    left: &TextReportSide,
    right: &TextReportSide,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .items_center()
        .flex_shrink_0()
        .bg(theme.muted)
        .border_b_1()
        .border_color(theme.border)
        .child(file_bar_half(left, "report-path-left", cx))
        .child(
            div()
                .flex_shrink_0()
                .w(px(1.))
                .h(rems(2.5))
                .bg(theme.border),
        )
        .child(file_bar_half(right, "report-path-right", cx))
        .into_any_element()
}

/// One side of the report header: the truncated path with the full
/// path as a tooltip above the file's metadata line.
fn file_bar_half(side: &TextReportSide, id: &'static str, cx: &App) -> Div {
    let theme = cx.theme();
    let tooltip_path = side.path.clone();
    let path = side.path.clone();
    let label = side.meta_label.clone();
    v_flex()
        .flex_1()
        .min_w_0()
        .px_2()
        .py_1()
        .gap_0p5()
        .child(
            div()
                .id(ElementId::Name(id.into()))
                .truncate()
                .tooltip(move |window, cx| {
                    Tooltip::new(tooltip_path.clone()).build(window, cx)
                })
                .child(path.clone().test_text(path))
                // Observed so UI tests can assert both file-bar halves
                // reached the screen; a no-op outside test builds.
                .test_support(),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label.clone().test_text(label)),
        )
}

/// The summary metrics above the sections table, laid out in three
/// two-cell rows.
pub(crate) fn render_summary_grid(
    report: &TextReport,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let stats = &report.stats;
    let rows: [(&str, usize, &str, usize); 3] = [
        (
            "Left lines",
            stats.left_lines,
            "Right lines",
            stats.right_lines,
        ),
        ("Sections", stats.sections, "Changes", stats.changes),
        ("Insertions", stats.insertions, "Deletions", stats.deletions),
    ];
    v_flex()
        .flex_shrink_0()
        .px_3()
        .py_2()
        .gap_1()
        .border_b_1()
        .border_color(theme.border)
        .children(rows.into_iter().map(|(l_label, l_val, r_label, r_val)| {
            h_flex()
                .items_center()
                .gap_6()
                .child(summary_metric(
                    l_label,
                    l_val,
                    theme.muted_foreground,
                    theme.foreground,
                ))
                .child(summary_metric(
                    r_label,
                    r_val,
                    theme.muted_foreground,
                    theme.foreground,
                ))
        }))
        .into_any_element()
}

/// One summary metric cell: a muted label followed by its value.
fn summary_metric(
    label: &str,
    value: usize,
    label_color: gpui::Hsla,
    value_color: gpui::Hsla,
) -> AnyElement {
    let label_text = label.to_string();
    let value_text = value.to_string();
    h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap_1()
        .child(
            div()
                .text_color(label_color)
                .child(label_text.clone().test_text(label_text)),
        )
        .child(
            div()
                .text_color(value_color)
                .child(value_text.clone().test_text(value_text)),
        )
        .into_any_element()
}

/// The status strip below the sections table, mirroring the view's
/// bottom status bar: section and change counts on the left, the load
/// label (or `Ready`) on the right.
pub(crate) fn render_status_strip(
    report: &TextReport,
    cx: &App,
) -> AnyElement {
    fn count(label: &str, value: usize, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let label_text = label.to_string();
        let value_text = value.to_string();
        h_flex()
            .items_center()
            .gap_1()
            .child(div().child(label_text.clone().test_text(label_text)))
            .child(
                div()
                    .text_color(theme.foreground)
                    .child(value_text.clone().test_text(value_text)),
            )
            .into_any_element()
    }
    let right = report
        .load_label
        .clone()
        .unwrap_or_else(|| "Ready".to_string());
    let mut bar = StatusBar::new().left(
        h_flex()
            .items_center()
            .gap_3()
            .child(count("Sections", report.stats.sections, cx))
            .child(count("Changes", report.stats.changes, cx)),
    );
    bar = bar.right(div().child(right.clone().test_text(right)));
    bar.into_any_element()
}

/// Read-only [`TableDelegate`] over the report's difference sections.
///
/// The columns read left-to-right as `#`, `Kind`, `Left`, and `Right`,
/// with the section number right-aligned and the other cells
/// left-aligned like their headers. All four columns are content-sized
/// and fixed, so they stay put across reports; the trailing filler
/// absorbs any remaining width.
pub(crate) struct TextReportTableDelegate {
    sections: Vec<TextReportSection>,
    columns: Vec<Column>,
    /// Measured column widths and the rem basis they were measured at;
    /// `None` until the first measurement, a changed rem (a zoom)
    /// re-measures.
    content_widths: Option<([Pixels; 4], Pixels)>,
}

impl TextReportTableDelegate {
    /// Create a delegate over `sections` with placeholder column widths
    /// sized from `rem` until the first measurement.
    pub(crate) fn new(sections: Vec<TextReportSection>, rem: Pixels) -> Self {
        let rem_px = |r: f32| rems(r).to_pixels(rem);
        let column = |key: &str, name: &str, width: f32| {
            Column::new(key, name.to_string())
                .width(rem_px(width))
                .resizable(false)
                .movable(false)
        };
        let mut delegate = Self {
            sections,
            columns: vec![
                column(COL_NUMBER, "#", NUMBER_MIN_REMS).text_right(),
                column(COL_KIND, "Kind", KIND_MIN_REMS),
                column(COL_LEFT, "Left", RANGE_MIN_REMS),
                column(COL_RIGHT, "Right", RANGE_MIN_REMS),
            ],
            content_widths: None,
        };
        delegate.apply_column_paddings(rem);
        delegate
    }

    /// Size every column for the dialog's first frame before the table
    /// is first rendered, measuring with the cell text metrics so the
    /// first frame already shows the final layout. The measurement
    /// cache stays empty; the first prepaint re-measures with the
    /// rendered metrics and corrects any difference.
    pub(crate) fn prime_for_dialog(
        &mut self,
        window: &Window,
        mono: &SharedString,
    ) {
        let rem = window.rem_size();
        let widths = column_widths(&self.sections, rem, &mut |text| {
            folder_table::measure_cell_text(text, window, rem, mono)
        });
        self.apply_column_paddings(rem);
        self.apply_content_widths(widths);
    }

    /// Re-measure the content-fitted columns from the rendered table
    /// text. Runs from the prepaint hook and only re-measures when the
    /// rem basis changes, returning whether any column width moved.
    pub(crate) fn ensure_content_widths(&mut self, window: &Window) -> bool {
        let rem = window.rem_size();
        if self
            .content_widths
            .is_some_and(|(_, measured_rem)| measured_rem == rem)
        {
            return false;
        }
        let widths = column_widths(&self.sections, rem, &mut |text| {
            folder_table::measure_text(text, window)
        });
        self.apply_column_paddings(rem);
        let changed = self.apply_content_widths(widths);
        self.content_widths = Some((widths, rem));
        changed
    }

    /// Give every column the rem-derived cell padding so the library
    /// applies scaled padding to rendered cells, matching the folder
    /// report's cell metrics.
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

    /// Apply the measured widths to the four columns, returning
    /// whether any width actually changed.
    fn apply_content_widths(&mut self, widths: [Pixels; 4]) -> bool {
        let mut changed = false;
        for (key, width) in [
            (COL_NUMBER, widths[0]),
            (COL_KIND, widths[1]),
            (COL_LEFT, widths[2]),
            (COL_RIGHT, widths[3]),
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

impl TableDelegate for TextReportTableDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.sections.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns[col_ix].clone()
    }

    fn render_last_empty_col(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        // Trailing filler: lets the row background reach the table's
        // edge when the content-sized columns leave slack.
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
        let id = self
            .sections
            .get(row_ix)
            .map(|s| format!("text-report-row-{}", s.number))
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
        let Some(section) = self.sections.get(row_ix).copied() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        match self.columns[col_ix].key.as_ref() {
            COL_NUMBER => {
                let label = section.number.to_string();
                h_flex()
                    .size_full()
                    .items_center()
                    .justify_end()
                    .child(label.clone().test_text(label))
                    .into_any_element()
            }
            COL_KIND => {
                let label = kind_cell_text(&section);
                let color = if section.minor {
                    theme.warning
                } else {
                    theme.foreground
                };
                h_flex()
                    .size_full()
                    .items_center()
                    .justify_start()
                    .text_color(color)
                    .child(label.clone().test_text(label))
                    .into_any_element()
            }
            COL_LEFT | COL_RIGHT => {
                let label = if self.columns[col_ix].key.as_ref() == COL_RIGHT {
                    section.right.label()
                } else {
                    section.left.label()
                };
                h_flex()
                    .size_full()
                    .items_center()
                    .justify_start()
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
        let section = self.sections.get(row_ix)?;
        match self.columns[col_ix].key.as_ref() {
            COL_NUMBER => Some(section.number.to_string().into()),
            COL_KIND => Some(kind_cell_text(section).into()),
            COL_LEFT => Some(section.left.label().into()),
            COL_RIGHT => Some(section.right.label().into()),
            _ => None,
        }
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let title = "No difference sections".to_string();
        let hint =
            "The compared files have no differences to report.".to_string();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_1()
            .text_color(cx.theme().muted_foreground)
            .child(div().child(title.clone().test_text(title)))
            .child(div().text_xs().child(hint.clone().test_text(hint)))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn populated_report() -> TextReport {
        TextReport {
            left: TextReportSide::new(
                "/left/a.txt".into(),
                "2026-01-01 10:00 · 12B · Unix".into(),
            ),
            right: TextReportSide::new(
                "/right/a.txt".into(),
                "2026-01-02 11:30 · 24B · PC".into(),
            ),
            stats: InfoStats {
                left_lines: 4,
                right_lines: 5,
                sections: 2,
                insertions: 1,
                deletions: 0,
                changes: 2,
            },
            load_label: Some("Loaded in 3 ms".into()),
            alignment_label: "2:2".into(),
            sections: vec![
                TextReportSection {
                    number: 1,
                    kind: SectionKind::Change,
                    minor: false,
                    left: LineRange::new(Some(2), Some(3)),
                    right: LineRange::new(Some(2), Some(3)),
                },
                TextReportSection {
                    number: 2,
                    kind: SectionKind::Insert,
                    minor: true,
                    left: LineRange::new(None, None),
                    right: LineRange::new(Some(5), Some(5)),
                },
            ],
        }
    }

    #[test]
    fn line_range_label_formats_endpoints_and_missing_values() {
        assert_eq!(LineRange::new(Some(2), Some(3)).label(), "2-3");
        assert_eq!(LineRange::new(Some(4), Some(4)).label(), "4-4");
        assert_eq!(LineRange::new(None, None).label(), "—-—");
        assert_eq!(LineRange::new(Some(1), None).label(), "1-—");
    }

    #[test]
    fn report_file_text_renders_the_structured_layout() {
        let report = populated_report();
        let text = report_file_text(&report);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Text compare report");
        assert_eq!(lines[1], "===================");
        assert_eq!(lines[3], "Left:  /left/a.txt");
        assert_eq!(lines[4], "Right: /right/a.txt");
        assert!(text.contains("  Left   /left/a.txt"));
        assert!(text.contains("2026-01-01 10:00 · 12B · Unix"));
        assert!(text.contains("  Right  /right/a.txt"));
        assert!(text.contains("2026-01-02 11:30 · 24B · PC"));
        assert!(text.contains("Left lines:  4"));
        assert!(text.contains("Right lines: 5"));
        assert!(text.contains("Difference sections: 2"));
        assert!(text.contains("Inserted lines: 1"));
        assert!(text.contains("Deleted lines: 0"));
        assert!(text.contains("Changed lines: 2"));
        assert!(text.contains("Alignment: 2:2"));
        assert!(text.contains("  #1 Change left 2-3 right 2-3"));
        assert!(text.contains("  #2 Insert (minor) left —-— right 5-5"));
        assert!(text.contains("Sections: 2 · Changes: 2 · Loaded in 3 ms"));
    }

    #[test]
    fn report_file_text_renders_the_empty_state() {
        let report = TextReport {
            left: TextReportSide::new("/left".into(), "— · — · Unix".into()),
            right: TextReportSide::new("/right".into(), "— · — · Unix".into()),
            stats: InfoStats {
                left_lines: 0,
                right_lines: 0,
                sections: 0,
                insertions: 0,
                deletions: 0,
                changes: 0,
            },
            load_label: None,
            alignment_label: "—:—".into(),
            sections: Vec::new(),
        };
        let text = report_file_text(&report);
        assert!(text.contains("No difference sections."));
        assert!(!text.contains("Sections:\n"));
        assert!(text.contains("Sections: 0 · Changes: 0\n"));
        assert!(text.contains("Alignment: —:—"));
    }

    #[test]
    fn minor_section_is_marked_in_the_file_text() {
        let mut report = populated_report();
        report.sections.truncate(1);
        report.sections[0].minor = true;
        let text = report_file_text(&report);
        assert!(text.contains("  #1 Change (minor) left 2-3 right 2-3"));
    }
}
