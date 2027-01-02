// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Report generation for directory comparisons.
//!
//! Serializes a [`DirComparison`] into various output formats (text, CSV,
//! JSON) based on [`ReportConfig`] filters.

use std::{borrow::Cow, collections::HashMap, fmt::Write, sync::Arc};

use crate::{
    compare::{DirComparison, DirEntry, DirEntryStatus},
    human::{format_size, sanitize_name},
};

/// Errors that can occur while generating a report.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    /// JSON serialization of the report payload failed.
    #[error("failed to serialize JSON report: {0}")]
    Json(#[from] serde_json::Error),
}

/// Result alias for report generation.
pub type ReportResult<T> = Result<T, ReportError>;

/// Supported report output formats.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReportFormat {
    /// Plain text table matching the TUI column layout.
    #[default]
    Text,
    /// Comma-separated values with a header row.
    Csv,
    /// JSON-serialized comparison result.
    Json,
}

impl std::fmt::Display for ReportFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReportFormat::Text => write!(f, "text"),
            ReportFormat::Csv => write!(f, "csv"),
            ReportFormat::Json => write!(f, "json"),
        }
    }
}

/// Configuration that controls which entries appear in the report.
#[derive(Clone, Debug, Default)]
pub struct ReportConfig {
    /// Include entries that are identical on both sides.
    pub include_same: bool,
    /// Include entries that differ between left and right.
    pub include_different: bool,
    /// Include orphan entries (left-only or right-only).
    pub include_orphans: bool,
    /// Recurse into subdirectory entries.
    pub include_subdirectories: bool,
    /// Include detailed file metadata (size, modified, hash).
    pub include_file_details: bool,
    /// Maximum depth of listed entries (1 = top level only).
    /// `None` lists the full tree.
    pub max_depth: Option<usize>,
}

impl ReportConfig {
    /// Create a config that includes all entries and details.
    pub fn all() -> Self {
        Self {
            include_same: true,
            include_different: true,
            include_orphans: true,
            include_subdirectories: true,
            include_file_details: true,
            max_depth: None,
        }
    }

    /// Create a config that shows only differences.
    pub fn differences_only() -> Self {
        Self {
            include_same: false,
            include_different: true,
            include_orphans: true,
            include_subdirectories: true,
            include_file_details: true,
            max_depth: None,
        }
    }
}

/// Check whether an entry should be included based on the config.
///
/// Inclusion is a mask intersection: the enabled config roles form a
/// mask, and an entry matches when its status bitmap carries a bit the
/// report wants to see. Aggregated directory bitmaps match through the
/// bits of their subtree.
fn entry_matches(entry: &DirEntry, config: &ReportConfig) -> bool {
    let mut mask = DirEntryStatus::empty();
    if config.include_same {
        mask |= DirEntryStatus::EQUAL;
    }
    if config.include_different {
        mask |= DirEntryStatus::DIFFERENT;
    }
    if config.include_orphans {
        mask |= DirEntryStatus::ORPHAN;
    }
    entry.status.intersects(mask)
}

/// Generate a human-readable report string from a comparison result.
///
/// The format and filtering are controlled by [`ReportFormat`] and
/// [`ReportConfig`].
///
/// # Errors
///
/// Returns [`ReportError::Json`] when the JSON format is requested and the
/// payload cannot be serialized.
pub fn generate_report(
    comparison: &DirComparison,
    format: ReportFormat,
    config: &ReportConfig,
) -> ReportResult<String> {
    // A depth limit restricts the listed entries; truncate a copy of the
    // comparison so that the summary counts match the truncated listing.
    let comparison = match config.max_depth {
        Some(max_depth) => {
            Cow::Owned(limit_comparison_depth(comparison, max_depth))
        }
        None => Cow::Borrowed(comparison),
    };
    match format {
        ReportFormat::Text => Ok(generate_text_report(&comparison, config)),
        ReportFormat::Csv => Ok(generate_csv_report(&comparison, config)),
        ReportFormat::Json => generate_json_report(&comparison, config),
    }
}

/// Return the flat list of entries that the text report would display.
///
/// Applies the same depth limiting and filtering as the serialized reports,
/// so GUI consumers can render the same entry set. Subtree data is stripped:
/// the result contains only the matched entries themselves.
pub fn report_entries(
    comparison: &DirComparison,
    config: &ReportConfig,
) -> Vec<DirEntry> {
    let comparison = match config.max_depth {
        Some(max_depth) => {
            Cow::Owned(limit_comparison_depth(comparison, max_depth))
        }
        None => Cow::Borrowed(comparison),
    };
    let mut matched: Vec<&DirEntry> = Vec::new();
    collect_matching_entries(&comparison.entries, config, &mut matched);
    matched
        .into_iter()
        .map(|entry| {
            let mut entry = entry.clone();
            entry.sub_entries = None;
            entry
        })
        .collect()
}

/// Return a copy of `comparison` with entries deeper than `max_depth` (1 =
/// top level only) removed and per-level counts recomputed accordingly.
fn limit_comparison_depth(
    comparison: &DirComparison,
    max_depth: usize,
) -> DirComparison {
    if max_depth == 0 {
        return DirComparison {
            entries: Vec::new(),
            counts: HashMap::new(),
            errors: comparison.errors.clone(),
            warnings: comparison.warnings.clone(),
        };
    }
    let entries: Vec<DirEntry> = comparison
        .entries
        .iter()
        .map(|entry| {
            let mut entry = entry.clone();
            if max_depth > 1 {
                if let Some(sub) = &entry.sub_entries {
                    entry.sub_entries = Some(Arc::new(
                        limit_comparison_depth(sub, max_depth - 1),
                    ));
                }
            } else {
                entry.sub_entries = None;
            }
            entry
        })
        .collect();
    let mut counts: HashMap<DirEntryStatus, usize> = HashMap::new();
    for entry in &entries {
        *counts.entry(entry.status).or_insert(0) += 1;
    }
    DirComparison {
        entries,
        counts,
        errors: comparison.errors.clone(),
        warnings: comparison.warnings.clone(),
    }
}

// ---------------------------------------------------------------------------
// Text report
// ---------------------------------------------------------------------------

fn generate_text_report(
    comparison: &DirComparison,
    config: &ReportConfig,
) -> String {
    let mut buf = String::new();

    // Collect flat entries.
    let mut entries: Vec<&DirEntry> = Vec::new();
    collect_matching_entries(&comparison.entries, config, &mut entries);

    if entries.is_empty() && !config.include_same {
        // No diffs found — still useful to report that.
        writeln!(buf, "No differences found.").ok();
        write_summary(&mut buf, comparison);
        return buf;
    }

    if entries.is_empty() {
        writeln!(buf, "Directories are identical.").ok();
        write_summary(&mut buf, comparison);
        return buf;
    }

    // Print header.
    if config.include_file_details {
        writeln!(
            buf,
            "{:<5} {:<40} {:>12} {:>12}",
            "Stat", "Name", "Left Size", "Right Size"
        )
        .ok();
        writeln!(
            buf,
            "{:<5} {:<40} {:>12} {:>12}",
            "----",
            "----------------------------------------",
            "------------",
            "------------"
        )
        .ok();
    } else {
        writeln!(buf, "{:<5} {:<40}", "Stat", "Name").ok();
        writeln!(
            buf,
            "{:<5} {:<40}",
            "----", "----------------------------------------"
        )
        .ok();
    }

    for entry in &entries {
        writeln_entry_text(&mut buf, entry, config);
    }

    write_summary(&mut buf, comparison);
    buf
}

fn writeln_entry_text(
    buf: &mut String,
    entry: &DirEntry,
    config: &ReportConfig,
) {
    let status_sym = entry.status.symbol().0;
    // Entry names from untrusted endpoints must not drive the terminal
    // (issue #151).
    let name = sanitize_name(&entry.name);

    if config.include_file_details {
        let left_size = entry
            .left
            .as_ref()
            .map(|l| format_size(l.size))
            .unwrap_or_else(|| "-".to_string());
        let right_size = entry
            .right
            .as_ref()
            .map(|r| format_size(r.size))
            .unwrap_or_else(|| "-".to_string());
        writeln!(
            buf,
            "{:<5} {:<40} {:>12} {:>12}",
            status_sym, name, left_size, right_size
        )
        .ok();
    } else {
        writeln!(buf, "{:<5} {:<40}", status_sym, name).ok();
    }
}

fn write_summary(buf: &mut String, comparison: &DirComparison) {
    writeln!(buf).ok();
    writeln!(
        buf,
        "Summary: {} total, {} same, {} different, {} orphans",
        comparison.total(),
        comparison.same_count(),
        comparison.different_count(),
        comparison.orphan_count(),
    )
    .ok();

    if !comparison.errors.is_empty() {
        writeln!(buf, "Errors: {}", comparison.errors.len()).ok();
    }

    if !comparison.warnings.is_empty() {
        writeln!(buf, "Warnings: {}", comparison.warnings.len()).ok();
        for warning in &comparison.warnings {
            writeln!(
                buf,
                "  provider `{}` skipped rejected entry `{}`",
                sanitize_name(&warning.provider),
                sanitize_name(&warning.entry)
            )
            .ok();
        }
    }
}

// ---------------------------------------------------------------------------
// CSV report
// ---------------------------------------------------------------------------

fn generate_csv_report(
    comparison: &DirComparison,
    config: &ReportConfig,
) -> String {
    let mut buf = String::new();

    let mut entries: Vec<&DirEntry> = Vec::new();
    collect_matching_entries(&comparison.entries, config, &mut entries);

    // Header row.
    if config.include_file_details {
        writeln!(
            buf,
            "status,name,is_dir,left_size,right_size,left_modified,\
             right_modified"
        )
        .ok();
    } else {
        writeln!(buf, "status,name,is_dir").ok();
    }

    for &entry in &entries {
        writeln_entry_csv(&mut buf, entry, config);
    }

    buf
}

fn writeln_entry_csv(
    buf: &mut String,
    entry: &DirEntry,
    config: &ReportConfig,
) {
    let is_dir = entry
        .left
        .as_ref()
        .map(|l| l.is_dir)
        .or_else(|| entry.right.as_ref().map(|r| r.is_dir))
        .unwrap_or(false);

    if config.include_file_details {
        let left_size = entry
            .left
            .as_ref()
            .map(|l| l.size.to_string())
            .unwrap_or_default();
        let right_size = entry
            .right
            .as_ref()
            .map(|r| r.size.to_string())
            .unwrap_or_default();
        let left_modified = entry
            .left
            .as_ref()
            .map(|l| l.modified.clone())
            .unwrap_or_default();
        let right_modified = entry
            .right
            .as_ref()
            .map(|r| r.modified.clone())
            .unwrap_or_default();

        writeln!(
            buf,
            "{},{},{},{},{},{},{}",
            entry.status,
            escape_csv_field(&entry.name),
            is_dir,
            left_size,
            right_size,
            escape_csv_field(&left_modified),
            escape_csv_field(&right_modified),
        )
        .ok();
    } else {
        writeln!(
            buf,
            "{},{},{}",
            entry.status,
            escape_csv_field(&entry.name),
            is_dir,
        )
        .ok();
    }
}

// ---------------------------------------------------------------------------
// JSON report
// ---------------------------------------------------------------------------

fn generate_json_report(
    comparison: &DirComparison,
    config: &ReportConfig,
) -> ReportResult<String> {
    let mut entries: Vec<&DirEntry> = Vec::new();
    collect_matching_entries(&comparison.entries, config, &mut entries);

    let json_entries: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| entry_to_json(entry, config.include_file_details))
        .collect();

    let json_warnings: Vec<serde_json::Value> = comparison
        .warnings
        .iter()
        .map(|warning| {
            serde_json::json!({
                "provider": warning.provider,
                "entry": warning.entry,
            })
        })
        .collect();

    let output = serde_json::json!({
        "summary": {
            "total": comparison.total(),
            "same": comparison.same_count(),
            "different": comparison.different_count(),
            "orphans": comparison.orphan_count(),
        },
        "entries": json_entries,
        "warnings": json_warnings,
    });

    serialize_json(&output)
}

/// Serialize `value` as pretty-printed JSON.
fn serialize_json<T: serde::Serialize>(value: &T) -> ReportResult<String> {
    serde_json::to_string_pretty(value).map_err(ReportError::Json)
}

/// Serialize one comparison entry to its JSON object form.
///
/// When `include_file_details` is set, the `left` and `right` side objects
/// (size, modification time, path and optional hash) are included. `is_dir`
/// is derived from either side and the common center, so an orphan
/// directory that only exists on one side is still reported as a directory.
pub fn entry_to_json(
    entry: &DirEntry,
    include_file_details: bool,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "status".into(),
        serde_json::Value::String(entry.status.to_string()),
    );
    obj.insert("name".into(), serde_json::json!(entry.name));
    obj.insert(
        "is_dir".into(),
        serde_json::json!(
            entry.left.as_ref().map(|l| l.is_dir).unwrap_or(false)
                || entry.right.as_ref().map(|r| r.is_dir).unwrap_or(false)
                || entry.center.as_ref().map(|c| c.is_dir).unwrap_or(false)
        ),
    );

    if include_file_details {
        if let Some(ref left) = entry.left {
            let mut lo = serde_json::Map::new();
            lo.insert("size".into(), serde_json::json!(left.size));
            lo.insert("modified".into(), serde_json::json!(left.modified));
            lo.insert("path".into(), serde_json::json!(left.path));
            if let Some(ref h) = left.hash {
                lo.insert("hash".into(), serde_json::json!(h));
            }
            obj.insert("left".into(), serde_json::Value::Object(lo));
        } else {
            obj.insert("left".into(), serde_json::Value::Null);
        }

        if let Some(ref right) = entry.right {
            let mut ro = serde_json::Map::new();
            ro.insert("size".into(), serde_json::json!(right.size));
            ro.insert("modified".into(), serde_json::json!(right.modified));
            ro.insert("path".into(), serde_json::json!(right.path));
            if let Some(ref h) = right.hash {
                ro.insert("hash".into(), serde_json::json!(h));
            }
            obj.insert("right".into(), serde_json::Value::Object(ro));
        } else {
            obj.insert("right".into(), serde_json::Value::Null);
        }
    }

    serde_json::Value::Object(obj)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Recursively collect entries that match the config into a flat list.
fn collect_matching_entries<'a>(
    entries: &'a [DirEntry],
    config: &ReportConfig,
    out: &mut Vec<&'a DirEntry>,
) {
    for entry in entries {
        if entry_matches(entry, config) {
            out.push(entry);
        }
        // Recurse into subdirectories if configured.
        if config.include_subdirectories
            && let Some(ref sub) = entry.sub_entries
        {
            collect_matching_entries(&sub.entries, config, out);
        }
    }
}

/// Escape a CSV field per RFC 4180 and neutralize spreadsheet formula
/// injection.
///
/// Entry names are untrusted data; a cell whose first character is a
/// formula marker (`=`, `+`, `-`, `@`) or whitespace (`tab`, CR) would be
/// evaluated by spreadsheet applications on import. The documented policy
/// is to prefix such cells with a single quote, which forces the cell to
/// plain text. The quote is added outside any RFC 4180 quoting so the raw
/// field content stays verbatim inside the quoted cell.
fn escape_csv_field(field: &str) -> String {
    let escaped = if field.contains(',')
        || field.contains('"')
        || field.contains('\n')
        || field.contains('\r')
    {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    };
    match field.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{escaped}"),
        _ => escaped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(
        name: &str,
        status: DirEntryStatus,
        left_size: u64,
        right_size: Option<u64>,
    ) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            status,
            left: Some(crate::compare::EntryInfo {
                name: name.to_string(),
                path: format!("/left/{}", name),
                size: left_size,
                modified: "2026-01-01T00:00:00Z".to_string(),
                is_dir: false,
                is_symlink: false,
                hash: None,
            }),
            right: right_size.map(|sz| crate::compare::EntryInfo {
                name: name.to_string(),
                path: format!("/right/{}", name),
                size: sz,
                modified: "2026-01-01T00:00:00Z".to_string(),
                is_dir: false,
                is_symlink: false,
                hash: None,
            }),
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    fn make_comparison(entries: Vec<DirEntry>) -> DirComparison {
        DirComparison {
            entries,
            counts: Default::default(),
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn config_all_includes_everything() {
        let config = ReportConfig::all();
        let comparison = make_comparison(vec![
            make_entry("a.txt", DirEntryStatus::Equal, 100, Some(100)),
            make_entry("b.txt", DirEntryStatus::LeftNewer, 100, Some(200)),
            make_entry("c.txt", DirEntryStatus::LeftOrphan, 50, None),
        ]);

        let report =
            generate_report(&comparison, ReportFormat::Csv, &config).unwrap();
        assert!(report.contains("a.txt"));
        assert!(report.contains("b.txt"));
        assert!(report.contains("c.txt"));
    }

    #[test]
    fn config_differences_only_excludes_same() {
        let config = ReportConfig::differences_only();
        let comparison = make_comparison(vec![
            make_entry("a.txt", DirEntryStatus::Equal, 100, Some(100)),
            make_entry("b.txt", DirEntryStatus::LeftNewer, 100, Some(200)),
            make_entry("c.txt", DirEntryStatus::RightOrphan, 0, Some(50)),
        ]);

        let report =
            generate_report(&comparison, ReportFormat::Csv, &config).unwrap();
        assert!(!report.contains("a.txt"));
        assert!(report.contains("b.txt"));
        assert!(report.contains("c.txt"));
    }

    /// A value whose serialization always fails, used to prove that
    /// serialization errors are propagated instead of swallowed.
    struct FailingSerialize;

    impl serde::Serialize for FailingSerialize {
        fn serialize<S: serde::Serializer>(
            &self,
            _serializer: S,
        ) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("intentional failure"))
        }
    }

    #[test]
    fn json_serialization_failure_is_propagated() {
        let err = serialize_json(&FailingSerialize).unwrap_err();
        assert!(matches!(err, ReportError::Json(_)));
    }

    #[test]
    fn json_report_returns_ok() {
        let comparison = make_comparison(vec![
            make_entry("a.txt", DirEntryStatus::Equal, 100, Some(100)),
            make_entry("b.txt", DirEntryStatus::LeftNewer, 100, Some(200)),
        ]);
        let config = ReportConfig::all();

        let report =
            generate_report(&comparison, ReportFormat::Json, &config).unwrap();
        assert!(report.contains("\"total\": 2"));
    }

    #[test]
    fn json_report_contains_summary() {
        let comparison = make_comparison(vec![
            make_entry("a.txt", DirEntryStatus::Equal, 100, Some(100)),
            make_entry("b.txt", DirEntryStatus::LeftNewer, 100, Some(200)),
        ]);
        let config = ReportConfig::all();

        let report =
            generate_report(&comparison, ReportFormat::Json, &config).unwrap();
        assert!(report.contains("\"total\": 2"));
        assert!(report.contains("\"same\": 0"));
        assert!(report.contains("\"warnings\": []"));
        // Note: DirComparison.counts is empty by default in this test,
        // so same_count/different_count use .counts which is empty.
        // The summary values come from DirComparison methods that read
        // .counts.
    }

    #[test]
    fn text_report_renders_a_sanitized_warnings_section() {
        let mut comparison = make_comparison(vec![]);
        comparison.warnings = vec![crate::ScanWarning {
            provider: "zip:/tmp/archive.zip".to_string(),
            entry: "../evil\n\u{1b}[31m.txt".to_string(),
        }];

        let report = generate_report(
            &comparison,
            ReportFormat::Text,
            &ReportConfig::all(),
        )
        .unwrap();
        assert!(report.contains("Warnings: 1"));
        assert!(report.contains(
            "provider `zip:/tmp/archive.zip` skipped rejected entry \
             `../evil\\n\\e[31m.txt`"
        ));
        assert!(!report.contains('\u{1b}'));

        let csv = generate_report(
            &comparison,
            ReportFormat::Csv,
            &ReportConfig::all(),
        )
        .unwrap();
        assert!(!csv.contains("Warnings"));
        assert!(!csv.contains("evil"));
    }

    #[test]
    fn json_report_contains_top_level_warnings_array() {
        let mut comparison = make_comparison(vec![]);
        comparison.warnings = vec![crate::ScanWarning {
            provider: "zip:/tmp/archive.zip".to_string(),
            entry: "../evil.txt".to_string(),
        }];

        let report = generate_report(
            &comparison,
            ReportFormat::Json,
            &ReportConfig::all(),
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(
            parsed["warnings"],
            serde_json::json!([{
                "provider": "zip:/tmp/archive.zip",
                "entry": "../evil.txt",
            }])
        );
    }

    #[test]
    fn csv_escapes_comma_in_name() {
        let mut entry = make_entry(
            "file,with,commas.txt",
            DirEntryStatus::LeftNewer,
            100,
            Some(200),
        );
        // Fix paths to match the actual name.
        entry.left.as_mut().unwrap().path =
            "/left/file,with,commas.txt".to_string();
        entry.right.as_mut().unwrap().path =
            "/right/file,with,commas.txt".to_string();

        let comparison = make_comparison(vec![entry]);
        let config = ReportConfig::all();

        let report =
            generate_report(&comparison, ReportFormat::Csv, &config).unwrap();
        assert!(report.contains("\"file,with,commas.txt\""));
    }

    #[test]
    fn csv_neutralizes_formula_leading_names() {
        // A name starting with a formula marker must not be evaluated by a
        // spreadsheet (issue #136); the cell is prefixed with a quote.
        let comparison = make_comparison(vec![make_entry(
            "=1+1",
            DirEntryStatus::Equal,
            1,
            Some(1),
        )]);
        let config = ReportConfig::all();

        let report =
            generate_report(&comparison, ReportFormat::Csv, &config).unwrap();
        assert!(report.contains("'=1+1"));

        for marker in ['+', '-', '@', '\t'] {
            assert_eq!(
                escape_csv_field(&format!("{marker}x")),
                format!("'{marker}x"),
                "marker {marker:?} not neutralized"
            );
        }
    }

    #[test]
    fn text_report_escapes_control_characters_in_names() {
        // A crafted name from an untrusted endpoint must not drive the
        // terminal through the text report (issue #151): ESC, CR, LF and C1
        // controls are rendered as visible escapes.
        let name = "\u{1b}[31mred\u{1b}[0m\r\n\u{9b}q";
        let comparison = make_comparison(vec![make_entry(
            name,
            DirEntryStatus::LeftOrphan,
            1,
            None,
        )]);
        let config = ReportConfig::all();

        let report =
            generate_report(&comparison, ReportFormat::Text, &config).unwrap();
        assert!(report.contains("\\e[31mred\\e[0m\\r\\n\\x9bq"));
        assert!(!report.contains('\u{1b}'));
        assert!(!report.contains('\r'));

        // Machine-readable output stays verbatim: CSV only quotes and
        // neutralizes, JSON is untouched.
        let csv =
            generate_report(&comparison, ReportFormat::Csv, &config).unwrap();
        assert!(csv.contains(name));
    }

    #[test]
    fn report_entries_applies_config_filtering() {
        let comparison = make_comparison(vec![
            make_entry("a.txt", DirEntryStatus::Equal, 100, Some(100)),
            make_entry("b.txt", DirEntryStatus::LeftNewer, 100, Some(200)),
            make_entry("c.txt", DirEntryStatus::RightOrphan, 0, Some(50)),
        ]);

        let entries = report_entries(&comparison, &ReportConfig::all());
        let names: Vec<&str> =
            entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "b.txt", "c.txt"]);

        let entries =
            report_entries(&comparison, &ReportConfig::differences_only());
        let names: Vec<&str> =
            entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["b.txt", "c.txt"]);
    }

    #[test]
    fn report_entries_strips_sub_entries_and_limits_depth() {
        let mut parent = make_entry("dir", DirEntryStatus::Equal, 0, Some(0));
        parent.sub_entries =
            Some(Arc::new(make_comparison(vec![make_entry(
                "inner.txt",
                DirEntryStatus::Equal,
                10,
                Some(10),
            )])));
        let comparison = make_comparison(vec![parent]);

        // With subdirectory recursion the inner entry is listed, but the
        // returned entries never carry subtree data.
        let entries = report_entries(&comparison, &ReportConfig::all());
        let names: Vec<&str> =
            entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["dir", "inner.txt"]);
        assert!(entries.iter().all(|e| e.sub_entries.is_none()));

        // A depth limit of 1 drops the subtree entirely.
        let config = ReportConfig {
            max_depth: Some(1),
            ..ReportConfig::all()
        };
        let entries = report_entries(&comparison, &config);
        let names: Vec<&str> =
            entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["dir"]);
    }

    #[test]
    fn report_entries_matches_text_report_entry_set() {
        let comparison = make_comparison(vec![
            make_entry("a.txt", DirEntryStatus::Equal, 100, Some(100)),
            make_entry("b.txt", DirEntryStatus::LeftNewer, 100, Some(200)),
            make_entry("c.txt", DirEntryStatus::RightOrphan, 0, Some(50)),
        ]);
        let config = ReportConfig::differences_only();

        let text =
            generate_report(&comparison, ReportFormat::Text, &config).unwrap();
        let entries = report_entries(&comparison, &config);
        assert!(!entries.is_empty());
        for entry in &entries {
            assert!(
                text.contains(&entry.name),
                "entry {} missing from text report",
                entry.name
            );
        }
        // Filtered-out entries must not appear in either output.
        assert!(!text.contains("a.txt"));
        assert!(!entries.iter().any(|e| e.name == "a.txt"));
    }

    #[test]
    fn json_report_entries_match_entry_to_json() {
        let mut both =
            make_entry("both.txt", DirEntryStatus::LeftNewer, 100, Some(200));
        both.left.as_mut().unwrap().hash = Some("left-hash".to_string());
        both.right.as_mut().unwrap().hash = Some("right-hash".to_string());
        let left_only =
            make_entry("left.txt", DirEntryStatus::LeftOrphan, 50, None);
        let right_dir = DirEntry {
            name: "dir".to_string(),
            status: DirEntryStatus::RightOrphan,
            left: None,
            right: Some(crate::compare::EntryInfo {
                name: "dir".to_string(),
                path: "/right/dir".to_string(),
                size: 0,
                modified: "2026-01-01T00:00:00Z".to_string(),
                is_dir: true,
                is_symlink: false,
                hash: None,
            }),
            center: None,
            sub_entries: None,
            name_conflict: false,
        };

        let comparison = make_comparison(vec![both, left_only, right_dir]);

        let report = generate_report(
            &comparison,
            ReportFormat::Json,
            &ReportConfig::all(),
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        let expected: Vec<serde_json::Value> = comparison
            .entries
            .iter()
            .map(|entry| entry_to_json(entry, true))
            .collect();
        assert_eq!(parsed["entries"], serde_json::Value::Array(expected));

        let no_details = ReportConfig {
            include_file_details: false,
            ..ReportConfig::all()
        };
        let report =
            generate_report(&comparison, ReportFormat::Json, &no_details)
                .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        for (i, entry) in comparison.entries.iter().enumerate() {
            assert_eq!(parsed["entries"][i], entry_to_json(entry, false));
            assert!(parsed["entries"][i].get("left").is_none());
            assert!(parsed["entries"][i].get("right").is_none());
        }

        // A right-only directory still serializes as a directory.
        assert_eq!(
            entry_to_json(&comparison.entries[2], true)["is_dir"],
            serde_json::json!(true)
        );
    }
}
