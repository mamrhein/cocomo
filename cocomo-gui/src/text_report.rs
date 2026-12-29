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

use crate::text_diff::{InfoStats, SectionKind};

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
    out.push_str(&format!(
        "Difference sections: {}\n",
        report.stats.sections
    ));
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
        assert_eq!(
            LineRange::new(Some(2), Some(3)).label(),
            "2-3"
        );
        assert_eq!(LineRange::new(Some(4), Some(4)).label(), "4-4");
        assert_eq!(LineRange::new(None, None).label(), "—-—");
        assert_eq!(
            LineRange::new(Some(1), None).label(),
            "1-—"
        );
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
        assert!(text.contains(
            "Sections: 2 · Changes: 2 · Loaded in 3 ms"
        ));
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
