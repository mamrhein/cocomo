// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Unified diff generation and patch application.
//!
//! This module provides two core capabilities:
//!
//! - **Generation**: [`generate_unified_diff`] converts two text contents into
//!   a standard unified diff (`---`/`+++`/`@@`) suitable for piping to `patch`
//!   or `git apply`.
//!
//! - **Application**: [`apply_patch`] parses a unified diff and applies it to
//!   a target file, returning a [`PatchResult`] that indicates whether all
//!   hunks landed cleanly, some required fuzz, or some failed entirely.

use std::{
    collections::HashSet,
    fmt,
    path::{Path, PathBuf},
};

use fs_err::tokio as tokio_fs;
use similar::{DiffOp, DiffTag, capture_diff_slices};
use thiserror::Error;

use crate::{
    atomic::{self, FilePermissions},
    text::{TextCompareSettings, compare_texts, diff_algorithm},
};

// ---------------------------------------------------------------------------
// Patch errors
// ---------------------------------------------------------------------------

/// Errors that can occur during patch parsing or application.
#[derive(Debug, Error)]
pub enum PatchError {
    /// The unified diff header is missing or malformed.
    #[error("malformed diff header: {0}")]
    MalformedHeader(String),

    /// A hunk header (`@@ ... @@`) is missing or malformed.
    #[error("malformed hunk header at line {0}: {1}")]
    MalformedHunkHeader(usize, String),

    /// A hunk references lines outside the target file range.
    #[error("hunk {0} out of bounds: target file has {1} lines")]
    HunkOutOfBounds(usize, usize),

    /// A hunk's context lines do not match the target file content.
    #[error("hunk {0} failed at line {1}: context mismatch")]
    HunkMismatch(usize, usize),

    /// The target file could not be read or written.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The patch text is empty or contains no hunks.
    #[error("empty patch: no hunks found")]
    EmptyPatch,
}

// ---------------------------------------------------------------------------
// Patch result
// ---------------------------------------------------------------------------

/// Outcome of applying a patch to a file.
#[derive(Debug)]
pub enum PatchResult {
    /// All hunks applied successfully without any issues.
    Applied,

    /// Some hunks failed to apply. The Vec contains (hunk_index, reason)
    /// pairs for each failed hunk.
    HunkFailed(Vec<(usize, String)>),

    /// All hunks applied but some required position fuzzing. The Vec
    /// contains the 0-based indices of hunks that were fuzzed.
    FuzzApplied(Vec<usize>),
}

impl fmt::Display for PatchResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatchResult::Applied => write!(f, "patch applied cleanly"),
            PatchResult::HunkFailed(failures) => {
                write!(f, "{} hunk(s) failed", failures.len())?;
                for (idx, reason) in failures {
                    write!(f, "\n  hunk {idx}: {reason}")?;
                }
                Ok(())
            }
            PatchResult::FuzzApplied(indices) => {
                write!(
                    f,
                    "patch applied with fuzz on {} hunk(s)",
                    indices.len()
                )?;
                for idx in indices {
                    write!(f, " {idx}")?;
                }
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Internal: parsed hunk representation
// ---------------------------------------------------------------------------

/// A single hunk from a unified diff, ready for application.
#[derive(Debug)]
pub(crate) struct PatchHunk {
    /// 1-based starting line in the old file.
    pub(crate) old_start: usize,
    /// Number of lines this hunk covers in the old file.
    pub(crate) old_lines: usize,
    /// 1-based starting line in the new file (parsed but not used for
    /// application).
    #[allow(dead_code)]
    pub(crate) new_start: usize,
    /// Number of lines this hunk covers in the new file.
    #[allow(dead_code)]
    pub(crate) new_lines: usize,
    /// Operations to apply: keep context, remove, or add lines.
    pub(crate) lines: Vec<HunkLine>,
    /// Set when a `\ No newline at end of file` marker followed the hunk's
    /// last new-side line, so the patched file must not end in a newline.
    pub(crate) new_no_newline: bool,
}

/// A single line within a hunk.
#[derive(Debug)]
pub(crate) enum HunkLine {
    /// A context line (unchanged). Content must match.
    Context(String),
    /// A line to remove from the target.
    Remove,
    /// A line to add to the target.
    Add(String),
}

// ---------------------------------------------------------------------------
// Unified diff generation
// ---------------------------------------------------------------------------

/// Number of context lines to include around changes.
const CONTEXT_LINES: usize = 3;

/// Generate a unified diff string from two text contents.
///
/// Produces standard unified diff output with:
/// - File header lines (`--- left`, `+++ right`)
/// - Hunk headers (`@@ -old_start,old_count +new_start,new_count @@`)
/// - Context lines around changes
/// - A `\ No newline at end of file` marker for a file with no final newline
///
/// Lines that are identical are included as context around changes.
/// When changes are adjacent (within 2×context lines), hunks are merged.
///
/// # Arguments
///
/// - `left_path`: Display path for the "old" file (used in `---` header).
/// - `right_path`: Display path for the "new" file (used in `+++` header).
/// - `left`: Original text content.
/// - `right`: Modified text content.
///
/// # Returns
///
/// Returns an empty string if the texts are identical.
pub fn generate_unified_diff(
    left_path: &str,
    right_path: &str,
    left: &str,
    right: &str,
) -> String {
    generate_unified_diff_with_settings(
        left_path,
        right_path,
        left,
        right,
        &TextCompareSettings::new(),
    )
}

/// Generate a unified diff with custom comparison settings.
///
/// When settings like `ignore_case` make the texts equal, an empty string
/// is returned. A change range that the settings consider equal is dropped,
/// so the hunks match what [`compare_texts`] reports; the body still shows
/// the raw lines, so the output reflects the actual characters.
pub fn generate_unified_diff_with_settings(
    left_path: &str,
    right_path: &str,
    left: &str,
    right: &str,
    settings: &TextCompareSettings,
) -> String {
    // Fast path: identical texts produce no diff.
    if left == right {
        return String::new();
    }

    // Use the library's text comparison to determine if there are
    // semantic differences. If settings suppress all differences,
    // return empty.
    let diff = compare_texts(left, right, settings);
    if diff.is_empty() {
        return String::new();
    }

    let left_lines: Vec<&str> = left.lines().collect();
    let right_lines: Vec<&str> = right.lines().collect();

    // A file that does not end in a newline must be marked as such in every
    // hunk that carries its last line, or a patch tool would append one.
    let left_no_newline = !left.is_empty() && !left.ends_with('\n');
    let right_no_newline = !right.is_empty() && !right.ends_with('\n');

    // Collect changed ranges by walking similar's ops on the raw lines.
    let ops = capture_diff_slices(
        diff_algorithm(left_lines.len() + right_lines.len()),
        &left_lines,
        &right_lines,
    );
    let ranges = filter_ranges_by_settings(
        &collect_change_ranges(&ops),
        &diff.difference_line_numbers_by_side(),
    );

    if ranges.is_empty() {
        return String::new();
    }

    // Merge adjacent ranges and expand with context.
    let merged =
        merge_and_expand_ranges(&ranges, left_lines.len(), right_lines.len());

    let mut output = String::new();
    output.push_str("--- ");
    output.push_str(left_path);
    output.push('\n');
    output.push_str("+++ ");
    output.push_str(right_path);
    output.push('\n');

    // Emit hunks.
    for (l_start, l_end, r_start, r_end) in &merged {
        let l_count = l_end - l_start;
        let r_count = r_end - r_start;

        // Write hunk header using 1-based line numbers.
        output.push_str("@@ -");
        output.push_str(&format!("{}", l_start + 1));
        if l_count != 1 {
            output.push(',');
            output.push_str(&format!("{}", l_count));
        }
        output.push_str(" +");
        output.push_str(&format!("{}", r_start + 1));
        if r_count != 1 {
            output.push(',');
            output.push_str(&format!("{}", r_count));
        }
        output.push_str(" @@\n");

        // Walk the diff ops to emit the hunk body.
        emit_hunk_body(
            &mut output,
            &ops,
            &left_lines,
            &right_lines,
            (*l_start, *l_end, *r_start, *r_end),
            left_no_newline,
            right_no_newline,
        );
    }

    output
}

/// Drop raw-line change ranges that the comparison settings consider equal.
///
/// The hunks come from the raw lines so their bodies show the actual
/// characters, but which lines count as changed is decided by the settings:
/// a line that only differs in case is not a change under `ignore_case`, and
/// must not appear in the diff even though `text compare` does not report it.
/// A range survives when it contains a differing line on either side; pure
/// insertions and deletions are matched on their non-empty side only.
fn filter_ranges_by_settings(
    ranges: &[(usize, usize, usize, usize)],
    changed: &(HashSet<usize>, HashSet<usize>),
) -> Vec<(usize, usize, usize, usize)> {
    let (left_numbers, right_numbers) = changed;
    ranges
        .iter()
        .filter(|(l_start, l_end, r_start, r_end)| {
            let left_changed =
                (*l_start..*l_end).any(|i| left_numbers.contains(&(i + 1)));
            let right_changed =
                (*r_start..*r_end).any(|i| right_numbers.contains(&(i + 1)));
            left_changed || right_changed
        })
        .copied()
        .collect()
}

/// Walk similar's diff ops and collect ranges of changed lines.
///
/// Returns `(left_start_0, left_end_0, right_start_0, right_end_0)`
/// tuples for each contiguous block of changes. Ranges are exclusive
/// on the upper bound.
fn collect_change_ranges(ops: &[DiffOp]) -> Vec<(usize, usize, usize, usize)> {
    let mut ranges = Vec::new();
    for op in ops {
        match op.tag() {
            DiffTag::Equal => {}
            DiffTag::Delete => {
                // A deletion anchors at an empty right range.
                let r = op.new_range().start;
                ranges.push((op.old_range().start, op.old_range().end, r, r));
            }
            DiffTag::Insert => {
                // An insertion anchors at an empty left range.
                let l = op.old_range().start;
                ranges.push((l, l, op.new_range().start, op.new_range().end));
            }
            DiffTag::Replace => ranges.push((
                op.old_range().start,
                op.old_range().end,
                op.new_range().start,
                op.new_range().end,
            )),
        }
    }
    ranges
}

/// Merge adjacent change ranges and expand with context lines.
///
/// Two ranges are merged when the gap between them is less than
/// 2×[`CONTEXT_LINES`], so that their context windows overlap. The
/// expansion is clamped to the file lengths so that hunk counts never
/// exceed the available lines.
fn merge_and_expand_ranges(
    ranges: &[(usize, usize, usize, usize)],
    left_len: usize,
    right_len: usize,
) -> Vec<(usize, usize, usize, usize)> {
    if ranges.is_empty() {
        return Vec::new();
    }

    // Expand each range with context.
    let expanded: Vec<(usize, usize, usize, usize)> = ranges
        .iter()
        .map(|(ls, le, rs, re)| {
            (
                ls.saturating_sub(CONTEXT_LINES),
                (le + CONTEXT_LINES).min(left_len),
                rs.saturating_sub(CONTEXT_LINES),
                (re + CONTEXT_LINES).min(right_len),
            )
        })
        .collect();

    // Merge overlapping/adjacent expanded ranges.
    let mut merged = vec![expanded[0]];
    for &next in &expanded[1..] {
        let last = merged.last_mut().unwrap();
        if next.0 <= last.1 && next.2 <= last.3 {
            last.1 = last.1.max(next.1);
            last.3 = last.3.max(next.3);
        } else {
            merged.push(next);
        }
    }

    merged
}

/// Emit the body of a unified diff hunk by re-walking similar's diff ops
/// and only outputting lines that fall within the merged range.
///
/// `left_no_newline` and `right_no_newline` tell whether the respective
/// file lacks a final newline; if so, the marker `\ No newline at end of
/// file` follows that file's last line, as `diff` and `git` write it.
fn emit_hunk_body(
    output: &mut String,
    ops: &[DiffOp],
    left_lines: &[&str],
    right_lines: &[&str],
    range: (usize, usize, usize, usize),
    left_no_newline: bool,
    right_no_newline: bool,
) {
    let (l_start, l_end, r_start, r_end) = range;
    let mut lp = 0usize;
    let mut rp = 0usize;

    // The marker applies to the line just emitted, so it is written inline
    // rather than at the end of the hunk.
    let push_line = |output: &mut String,
                     prefix: char,
                     line: &str,
                     ends_left: bool,
                     ends_right: bool| {
        output.push(prefix);
        output.push_str(line);
        output.push('\n');
        if (ends_left && left_no_newline) || (ends_right && right_no_newline) {
            output.push_str("\\ No newline at end of file\n");
        }
    };

    for op in ops {
        match op.tag() {
            DiffTag::Equal => {
                for _ in op.old_range() {
                    if lp >= l_start
                        && lp < l_end
                        && rp >= r_start
                        && rp < r_end
                    {
                        push_line(
                            output,
                            ' ',
                            left_lines[lp],
                            lp + 1 == left_lines.len(),
                            rp + 1 == right_lines.len(),
                        );
                    }
                    lp += 1;
                    rp += 1;
                }
            }
            DiffTag::Delete => {
                for _ in op.old_range() {
                    if lp >= l_start && lp < l_end {
                        push_line(
                            output,
                            '-',
                            left_lines[lp],
                            lp + 1 == left_lines.len(),
                            false,
                        );
                    }
                    lp += 1;
                }
            }
            DiffTag::Insert => {
                for _ in op.new_range() {
                    if rp >= r_start && rp < r_end {
                        push_line(
                            output,
                            '+',
                            right_lines[rp],
                            false,
                            rp + 1 == right_lines.len(),
                        );
                    }
                    rp += 1;
                }
            }
            DiffTag::Replace => {
                for _ in op.old_range() {
                    if lp >= l_start && lp < l_end {
                        push_line(
                            output,
                            '-',
                            left_lines[lp],
                            lp + 1 == left_lines.len(),
                            false,
                        );
                    }
                    lp += 1;
                }
                for _ in op.new_range() {
                    if rp >= r_start && rp < r_end {
                        push_line(
                            output,
                            '+',
                            right_lines[rp],
                            false,
                            rp + 1 == right_lines.len(),
                        );
                    }
                    rp += 1;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Patch parsing
// ---------------------------------------------------------------------------

/// Parse a unified diff string into a list of hunks.
pub(crate) fn parse_patch(
    patch_text: &str,
) -> Result<Vec<PatchHunk>, PatchError> {
    let lines: Vec<&str> = patch_text.lines().collect();
    let mut hunks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];

        // Skip file header and metadata lines.
        if line.starts_with("---")
            || line.starts_with("+++")
            || line.starts_with("index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
            || line.starts_with("new file mode ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("similarity index ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ")
            || line.starts_with("copy from ")
            || line.starts_with("copy to ")
            || line.starts_with("diff --git")
        {
            i += 1;
            continue;
        }

        if line.starts_with("@@") {
            let mut hunk = parse_hunk_header(line, i + 1)?;
            i += 1;

            let mut hunk_lines = Vec::new();
            let mut old_count = hunk.old_lines;
            let mut new_count = hunk.new_lines;
            // The no-newline marker refers to the line above it, so the
            // parser remembers whether that was a new-side line.
            let mut last_side_new = false;

            while i < lines.len()
                && !lines[i].starts_with("@@")
                && !lines[i].starts_with("--- ")
                && !lines[i].starts_with("diff --git")
                && (old_count > 0 || new_count > 0)
            {
                let cur_line = lines[i];
                if let Some(rest) = cur_line.strip_prefix(' ') {
                    hunk_lines.push(HunkLine::Context(rest.to_string()));
                    old_count = old_count.saturating_sub(1);
                    new_count = new_count.saturating_sub(1);
                    last_side_new = true;
                } else if cur_line.starts_with('-') {
                    hunk_lines.push(HunkLine::Remove);
                    old_count = old_count.saturating_sub(1);
                    last_side_new = false;
                } else if let Some(rest) = cur_line.strip_prefix('+') {
                    hunk_lines.push(HunkLine::Add(rest.to_string()));
                    new_count = new_count.saturating_sub(1);
                    last_side_new = true;
                } else if cur_line == "\\ No newline at end of file" {
                    // Marker; keep track but don't add as content line.
                    if last_side_new {
                        hunk.new_no_newline = true;
                    }
                } else {
                    // Fallback: treat as context line for robustness.
                    hunk_lines.push(HunkLine::Context(cur_line.to_string()));
                    old_count = old_count.saturating_sub(1);
                    new_count = new_count.saturating_sub(1);
                    last_side_new = true;
                }
                i += 1;
            }

            // The marker trails the line it describes, so it can sit past
            // the point where the hunk's line counts are exhausted; the
            // loop above stops there.
            if last_side_new
                && lines.get(i) == Some(&"\\ No newline at end of file")
            {
                hunk.new_no_newline = true;
                i += 1;
            }

            hunk.lines = hunk_lines;
            hunks.push(hunk);
        } else {
            i += 1;
        }
    }

    if hunks.is_empty() {
        return Err(PatchError::EmptyPatch);
    }

    Ok(hunks)
}

/// Parse a single `@@` hunk header line.
fn parse_hunk_header(
    line: &str,
    line_num: usize,
) -> Result<PatchHunk, PatchError> {
    let line = line.trim();
    if !line.starts_with("@@") || !line.ends_with("@@") {
        return Err(PatchError::MalformedHunkHeader(
            line_num,
            line.to_string(),
        ));
    }

    let inner = &line[2..line.len() - 2].trim();
    let parts: Vec<&str> = inner.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(PatchError::MalformedHunkHeader(
            line_num,
            line.to_string(),
        ));
    }

    let (old_start, old_lines) = parse_hunk_range(parts[0], line_num, "old")?;
    let (new_start, new_lines) = parse_hunk_range(parts[1], line_num, "new")?;

    Ok(PatchHunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        lines: Vec::new(),
        new_no_newline: false,
    })
}

/// Parse a range specifier like `-123,456` into (start, count).
fn parse_hunk_range(
    spec: &str,
    line_num: usize,
    label: &str,
) -> Result<(usize, usize), PatchError> {
    if !spec.starts_with('-') && !spec.starts_with('+') {
        return Err(PatchError::MalformedHunkHeader(
            line_num,
            format!("{spec} (invalid {label} range)"),
        ));
    }

    let nums = &spec[1..];
    let parts: Vec<&str> = nums.split(',').collect();

    match parts.as_slice() {
        [start_str] => {
            let start: usize = start_str.parse().map_err(|_| {
                PatchError::MalformedHunkHeader(
                    line_num,
                    format!("{spec} (invalid start)"),
                )
            })?;
            Ok((start, 1))
        }
        [start_str, count_str] => {
            let start: usize = start_str.parse().map_err(|_| {
                PatchError::MalformedHunkHeader(
                    line_num,
                    format!("{spec} (invalid start)"),
                )
            })?;
            let count: usize = count_str.parse().map_err(|_| {
                PatchError::MalformedHunkHeader(
                    line_num,
                    format!("{spec} (invalid count)"),
                )
            })?;
            Ok((start, count))
        }
        _ => Err(PatchError::MalformedHunkHeader(
            line_num,
            format!("{spec} (malformed range)"),
        )),
    }
}

// ---------------------------------------------------------------------------
// Patch application
// ---------------------------------------------------------------------------

/// Apply a unified diff patch to a file on disk.
///
/// Reads the target file, parses the patch, and applies all hunks.
/// Supports a fuzz factor of 2 for context line mismatches.
///
/// # Arguments
///
/// - `target_path`: Path to the file to patch.
/// - `patch_text`: The unified diff text to apply.
///
/// # Returns
///
/// - `PatchResult::Applied` if all hunks applied cleanly.
/// - `PatchResult::FuzzApplied` if some hunks required position fuzzing.
/// - `PatchResult::HunkFailed` if one or more hunks failed to apply.
pub async fn apply_patch(
    target_path: &Path,
    patch_text: &str,
) -> Result<PatchResult, PatchError> {
    let content =
        tokio_fs::read_to_string(target_path).await.map_err(|e| {
            PatchError::Io {
                path: target_path.to_path_buf(),
                source: e,
            }
        })?;

    let hunks = parse_patch(patch_text)?;

    let mut result_lines: Vec<String> =
        content.lines().map(String::from).collect();

    let mut failed = Vec::new();
    let mut fuzzed = Vec::new();

    // Track cumulative offset so later hunks apply at adjusted positions.
    let mut offset: isize = 0;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let actual_start = (hunk.old_start as isize - 1 + offset) as usize;

        match apply_hunk(&mut result_lines, hunk, actual_start, hunk_idx) {
            Ok((lines_delta, fuzz_used)) => {
                offset += lines_delta;
                if fuzz_used {
                    fuzzed.push(hunk_idx);
                }
            }
            Err(reason) => {
                failed.push((hunk_idx, reason));
            }
        }
    }

    if !failed.is_empty() {
        return Ok(PatchResult::HunkFailed(failed));
    }

    // Rebuild the file content.
    let mut output = String::new();
    for (idx, line) in result_lines.iter().enumerate() {
        if idx > 0 {
            output.push('\n');
        }
        output.push_str(line);
    }

    // Preserve trailing newline if the original had one, unless the patch
    // says with its marker that the result must not end in a newline.
    let target_lacks_newline = hunks.iter().any(|h| h.new_no_newline);
    if content.ends_with('\n')
        && !output.ends_with('\n')
        && !target_lacks_newline
    {
        output.push('\n');
    }

    // Through a temp file and a rename, so a failed or interrupted write
    // leaves the previous content intact instead of a half-patched file.
    atomic::write_atomic_async(
        target_path,
        output.into_bytes(),
        FilePermissions::Preserve,
    )
    .await
    .map_err(|e| PatchError::Io {
        path: target_path.to_path_buf(),
        source: e,
    })?;

    if !fuzzed.is_empty() {
        Ok(PatchResult::FuzzApplied(fuzzed))
    } else {
        Ok(PatchResult::Applied)
    }
}

/// Apply a single hunk to the target lines.
///
/// Returns the net change in line count and whether fuzz was used.
fn apply_hunk(
    target: &mut Vec<String>,
    hunk: &PatchHunk,
    start: usize,
    hunk_idx: usize,
) -> Result<(isize, bool), String> {
    let max_fuzz = 2;

    // Try exact match first, then fuzz positions: +1, -1, +2, -2.
    let fuzz_steps: Vec<isize> = [0, 1, -1, 2, -2].to_vec();
    let mut used_fuzz = false;
    let mut chosen_pos = start;

    for fuzz in &fuzz_steps {
        let adjusted = if *fuzz >= 0 {
            start + (*fuzz as usize)
        } else {
            start.saturating_sub((-fuzz) as usize)
        };

        if match_hunk(target, hunk, adjusted) {
            chosen_pos = adjusted;
            if *fuzz != 0 {
                used_fuzz = true;
            }
            break;
        }

        if *fuzz == max_fuzz {
            return Err(format!(
                "hunk {hunk_idx} failed at line {}: context mismatch",
                chosen_pos + 1
            ));
        }
    }

    // Build the new lines for this hunk.
    let mut new_lines = Vec::new();
    for line in &hunk.lines {
        match line {
            HunkLine::Context(content) | HunkLine::Add(content) => {
                new_lines.push(content.clone());
            }
            HunkLine::Remove => {
                // Skip removed lines.
            }
        }
    }

    let old_count = hunk.old_lines;
    let new_count = new_lines.len();

    // Replace the old range.
    let end = (chosen_pos + old_count).min(target.len());
    target.splice(chosen_pos..end, new_lines);

    let delta = (new_count as isize) - (old_count as isize);
    Ok((delta, used_fuzz))
}

/// Check if a hunk matches the target file at the given position.
fn match_hunk(target: &[String], hunk: &PatchHunk, start: usize) -> bool {
    if start > target.len() {
        return false;
    }

    let mut target_pos = start;

    for line in &hunk.lines {
        match line {
            HunkLine::Context(content) => {
                if target_pos >= target.len() {
                    return false;
                }
                if target[target_pos] != *content {
                    return false;
                }
                target_pos += 1;
            }
            HunkLine::Remove => {
                // Consumes a position in the old file but nothing
                // needs to match (the content is about to be removed).
                target_pos += 1;
            }
            HunkLine::Add(_) => {
                // Does not consume an old file position.
            }
        }
    }

    true
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, fs};

    use super::*;
    use crate::text::TextCompareSettings;

    // -- Generation tests --

    #[test]
    fn identical_texts_produce_empty_diff() {
        let text = "hello\nworld\n";
        let diff = generate_unified_diff("a.txt", "b.txt", text, text);
        assert!(diff.is_empty());
    }

    #[test]
    fn single_line_change_produces_diff() {
        let left = "hello\nworld\nfoo";
        let right = "hello\nWORLD\nfoo";
        let diff = generate_unified_diff("left.txt", "right.txt", left, right);
        assert!(!diff.is_empty(), "expected non-empty diff");
        assert!(diff.contains("--- left.txt"));
        assert!(diff.contains("+++ right.txt"));
        assert!(diff.contains("@@"));
        assert!(diff.contains("-world"));
        assert!(diff.contains("+WORLD"));
    }

    #[test]
    fn added_line_in_diff() {
        let left = "a\nb\nc";
        let right = "a\nb\nX\nc";
        let diff = generate_unified_diff("left.txt", "right.txt", left, right);
        assert!(!diff.is_empty(), "expected non-empty diff");
        assert!(diff.contains("+X"));
    }

    #[test]
    fn removed_line_in_diff() {
        let left = "a\nX\nb\nc";
        let right = "a\nb\nc";
        let diff = generate_unified_diff("left.txt", "right.txt", left, right);
        assert!(!diff.is_empty(), "expected non-empty diff");
        assert!(diff.contains("-X"));
    }

    #[test]
    fn empty_left_text() {
        let right = "hello\nworld";
        let diff = generate_unified_diff("left.txt", "right.txt", "", right);
        assert!(!diff.is_empty(), "expected non-empty diff for additions");
    }

    #[test]
    fn empty_right_text() {
        let left = "hello\nworld";
        let diff = generate_unified_diff("left.txt", "right.txt", left, "");
        assert!(!diff.is_empty(), "expected non-empty diff for removals");
    }

    #[test]
    fn diff_header_contains_paths() {
        let diff =
            generate_unified_diff("left.txt", "right.txt", "a\nb", "a\nc");
        assert!(diff.contains("--- left.txt"));
        assert!(diff.contains("+++ right.txt"));
    }

    #[test]
    fn diff_with_ignore_case_produces_empty() {
        let left = "Hello\nWorld";
        let right = "HELLO\nWORLD";

        let settings = TextCompareSettings {
            ignore_case: true,
            ..TextCompareSettings::new()
        };
        let diff = generate_unified_diff_with_settings(
            "left.txt",
            "right.txt",
            left,
            right,
            &settings,
        );
        // With ignore_case, texts are considered equal.
        assert!(diff.is_empty());
    }

    #[test]
    fn large_file_with_single_change() {
        // Build files with 100 lines where only line 50 differs.
        let mut left_lines = Vec::new();
        let mut right_lines = Vec::new();
        for i in 1..=100 {
            if i == 50 {
                left_lines.push(format!("ORIGINAL {}", i));
                right_lines.push(format!("MODIFIED {}", i));
            } else {
                left_lines.push(format!("line {}", i));
                right_lines.push(format!("line {}", i));
            }
        }
        let left = left_lines.join("\n");
        let right = right_lines.join("\n");
        let diff =
            generate_unified_diff("left.txt", "right.txt", &left, &right);
        assert!(!diff.is_empty());
        assert!(diff.contains("-ORIGINAL 50"));
        assert!(diff.contains("+MODIFIED 50"));
    }

    #[test]
    fn missing_trailing_newline_emits_no_newline_marker() {
        // Both files end without a newline, so the emitted hunks must carry
        // the `\ No newline at end of file` marker; otherwise a patch tool
        // would add a newline to the result and `patch` would reject the
        // hunk as not matching the target.
        let left = "one\ntwo\nthree";
        let right = "one\ntwo\nfour";
        let diff = generate_unified_diff("left.txt", "right.txt", left, right);
        assert!(
            diff.contains("\\ No newline at end of file"),
            "expected a no-newline marker, got:\n{diff}"
        );
    }

    #[test]
    fn ignore_case_suppresses_case_only_hunks() {
        // Line 3 differs only in case, line 7 differs substantively. With
        // `ignore_case` the diff must read like `text compare` does and
        // carry only the second hunk, while still emitting raw lines.
        let left = "one\ntwo\nTHREE\nfour\nfive\nsix\nOLD\n";
        let right = "one\ntwo\nthree\nfour\nfive\nsix\nNEW\n";
        let settings = TextCompareSettings {
            ignore_case: true,
            ..TextCompareSettings::new()
        };
        let diff = generate_unified_diff_with_settings(
            "left.txt",
            "right.txt",
            left,
            right,
            &settings,
        );
        assert!(diff.contains("-OLD"), "expected the real change:\n{diff}");
        assert!(diff.contains("+NEW"));
        assert!(
            !diff.contains("THREE") && !diff.contains("three"),
            "a case-only line must not show up as a change:\n{diff}"
        );
    }

    #[tokio::test]
    async fn generated_diff_round_trips_through_apply_patch() {
        // The generated diff must be applicable by the patch engine, which
        // is what `patch` and `git apply` do with the CLI's output.
        let left = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
        let right = "one\ntwo\nthree\nfour\n5\nsix\nseven\neight";
        let diff = generate_unified_diff("left.txt", "right.txt", left, right);
        assert!(!diff.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("left.txt");
        fs_err::write(&path, left).unwrap();

        let result = apply_patch(&path, &diff).await;
        assert!(matches!(result, Ok(PatchResult::Applied)), "{result:?}");
        assert_eq!(fs_err::read_to_string(&path).unwrap(), right);
    }

    // -- Parsing tests --

    #[test]
    fn parse_simple_patch() {
        let patch = "\
--- a/file.txt
+++ b/file.txt
@@ -1,5 +1,5 @@
 line 1
-line 2
+line 2 modified
 line 3
 line 4
 line 5";

        let hunks = parse_patch(patch).unwrap();
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[0].old_lines, 5);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].new_lines, 5);
    }

    #[test]
    fn parse_patch_with_additions() {
        let patch = "\
--- a/file.txt
+++ b/file.txt
@@ -1,3 +1,4 @@
 a
+b
 c
 d";

        let hunks = parse_patch(patch).unwrap();
        assert_eq!(hunks.len(), 1);
    }

    #[test]
    fn parse_patch_with_removals() {
        let patch = "\
--- a/file.txt
+++ b/file.txt
@@ -1,4 +1,3 @@
 a
-b
 c
 d";

        let hunks = parse_patch(patch).unwrap();
        assert_eq!(hunks.len(), 1);
    }

    #[test]
    fn parse_empty_patch_returns_error() {
        let err = parse_patch("just some text\nno hunks here").unwrap_err();
        assert!(matches!(err, PatchError::EmptyPatch));
    }

    #[test]
    fn parse_malformed_hunk_header() {
        let err = parse_patch("@@ bad header").unwrap_err();
        assert!(matches!(err, PatchError::MalformedHunkHeader(_, _)));
    }

    #[test]
    fn parse_multiple_hunks() {
        let patch = "\
--- a/file.txt
+++ b/file.txt
@@ -1,3 +1,3 @@
 a
-b
+B
 c
@@ -10,3 +10,3 @@
 x
-y
+Y
 z";

        let hunks = parse_patch(patch).unwrap();
        assert_eq!(hunks.len(), 2);
    }

    #[test]
    fn parse_patch_with_git_header() {
        let patch = "\
diff --git a/file.txt b/file.txt
index abc1234..def5678 100644
--- a/file.txt
+++ b/file.txt
@@ -1,3 +1,3 @@
 a
-b
+B
 c";

        let hunks = parse_patch(patch).unwrap();
        assert_eq!(hunks.len(), 1);
    }

    // -- Hunk range parsing --

    #[test]
    fn parse_range_with_count() {
        let (start, count) = parse_hunk_range("-123,456", 1, "old").unwrap();
        assert_eq!(start, 123);
        assert_eq!(count, 456);
    }

    #[test]
    fn parse_range_without_count() {
        let (start, count) = parse_hunk_range("+42", 1, "new").unwrap();
        assert_eq!(start, 42);
        assert_eq!(count, 1);
    }

    #[test]
    fn parse_range_zero_count() {
        let (start, count) = parse_hunk_range("-0,0", 1, "old").unwrap();
        assert_eq!(start, 0);
        assert_eq!(count, 0);
    }

    #[test]
    fn parse_range_invalid_start() {
        let err = parse_hunk_range("-abc", 1, "old").unwrap_err();
        assert!(matches!(err, PatchError::MalformedHunkHeader(_, _)));
    }

    // -- Hunk matching --

    #[test]
    fn hunk_matches_exact() {
        let target = vec![
            "line 1".to_string(),
            "line 2".to_string(),
            "line 3".to_string(),
        ];
        let hunk = PatchHunk {
            old_start: 1,
            old_lines: 3,
            new_start: 1,
            new_lines: 3,
            lines: vec![
                HunkLine::Context("line 1".to_string()),
                HunkLine::Remove,
                HunkLine::Add("line 2 modified".to_string()),
                HunkLine::Context("line 3".to_string()),
            ],
            new_no_newline: false,
        };
        assert!(match_hunk(&target, &hunk, 0));
    }

    #[test]
    fn hunk_mismatches_context() {
        let target = vec![
            "line 1".to_string(),
            "WRONG".to_string(),
            "line 3".to_string(),
        ];
        let hunk = PatchHunk {
            old_start: 1,
            old_lines: 3,
            new_start: 1,
            new_lines: 3,
            lines: vec![
                HunkLine::Context("line 1".to_string()),
                HunkLine::Context("line 2".to_string()),
                HunkLine::Context("line 3".to_string()),
            ],
            new_no_newline: false,
        };
        assert!(!match_hunk(&target, &hunk, 0));
    }

    #[test]
    fn hunk_out_of_bounds() {
        let target = vec!["line 1".to_string()];
        let hunk = PatchHunk {
            old_start: 1,
            old_lines: 1,
            new_start: 1,
            new_lines: 1,
            lines: vec![HunkLine::Context("line 1".to_string())],
            new_no_newline: false,
        };
        assert!(!match_hunk(&target, &hunk, 10));
    }

    // -- Display tests --

    #[test]
    fn patch_result_display_applied() {
        let result = PatchResult::Applied;
        assert_eq!(format!("{result}"), "patch applied cleanly");
    }

    #[test]
    fn patch_result_display_hunk_failed() {
        let result =
            PatchResult::HunkFailed(vec![(0, "context mismatch".to_string())]);
        let display = format!("{result}");
        assert!(display.contains("1 hunk(s) failed"));
        assert!(display.contains("context mismatch"));
    }

    #[test]
    fn patch_result_display_fuzz_applied() {
        let result = PatchResult::FuzzApplied(vec![0, 2]);
        let display = format!("{result}");
        assert!(display.contains("fuzz"));
    }

    // -- Change range collection --

    fn change_ranges(
        left: &[&str],
        right: &[&str],
    ) -> Vec<(usize, usize, usize, usize)> {
        let ops = similar::capture_diff_slices(
            crate::text::diff_algorithm(left.len() + right.len()),
            left,
            right,
        );
        collect_change_ranges(&ops)
    }

    #[test]
    fn collect_ranges_identical() {
        let left = vec!["a", "b", "c"];
        assert!(change_ranges(&left, &left).is_empty());
    }

    #[test]
    fn collect_ranges_single_change() {
        let left = vec!["a", "b", "c"];
        let right = vec!["a", "X", "c"];
        assert_eq!(change_ranges(&left, &right), [(1, 2, 1, 2)]);
    }

    #[test]
    fn collect_ranges_addition() {
        let left = vec!["a", "c"];
        let right = vec!["a", "b", "c"];
        assert_eq!(change_ranges(&left, &right), [(1, 1, 1, 2)]);
    }

    #[test]
    fn collect_ranges_removal() {
        let left = vec!["a", "b", "c"];
        let right = vec!["a", "c"];
        assert_eq!(change_ranges(&left, &right), [(1, 2, 1, 1)]);
    }

    #[test]
    fn collect_ranges_multiple_blocks() {
        let left = vec!["a", "b", "c", "d", "e"];
        let right = vec!["a", "X", "c", "Y", "e"];
        let ranges = change_ranges(&left, &right);
        // Two separate change blocks (b->X and d->Y).
        assert_eq!(ranges.len(), 2);
    }

    #[test]
    fn orphan_block_near_duplicates_forms_one_truthful_hunk() {
        // The repeated "b" lines act as duplicate anchors that admit several
        // equally good alignments. The old engine fragmented the one-sided
        // block and emitted hunk counts that exceed the file length (six
        // lines from three-line files). The block must appear as one
        // contiguous run of removals, and the hunk counts must match the
        // files.
        let left = "a\nb\nb";
        let right = "b\na\na";
        let diff = generate_unified_diff("left.txt", "right.txt", left, right);

        let hunks = parse_patch(&diff).expect("generated diff must parse");
        assert_eq!(hunks.len(), 1);
        // Both files have three lines and the single hunk covers them all.
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[0].old_lines, 3);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].new_lines, 3);

        // The one-sided block stays contiguous instead of being split.
        assert!(
            diff.contains("-b\n-b"),
            "orphan block must stay contiguous: {diff}"
        );
    }

    // -- Atomic write tests --

    /// A patch that replaces the single line of the target file.
    fn replace_line_patch(old: &str, new: &str) -> String {
        format!("--- a/f.txt\n+++ b/f.txt\n@@ -1,1 +1,1 @@\n-{old}\n+{new}\n")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_patch_replaces_read_only_target() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        fs_err::write(&path, "old\n").unwrap();
        // A direct write to the target would fail with `EACCES`; writing to
        // a temp file and renaming replaces the file regardless.
        fs_err::set_permissions(&path, fs::Permissions::from_mode(0o444))
            .unwrap();

        let result =
            apply_patch(&path, &replace_line_patch("old", "new")).await;

        assert!(matches!(result, Ok(PatchResult::Applied)), "{result:?}");
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "new\n");
        // The replacement keeps the mode the target had.
        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_patch_preserves_existing_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        fs_err::write(&path, "old\n").unwrap();
        fs_err::set_permissions(&path, fs::Permissions::from_mode(0o640))
            .unwrap();

        apply_patch(&path, &replace_line_patch("old", "new"))
            .await
            .unwrap();

        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_patch_failure_leaves_target_intact() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        fs_err::write(&path, "old\n").unwrap();
        fs_err::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .unwrap();
        // No temp file can be created in a directory that cannot be written
        // to, so the write fails before the target is touched.
        fs_err::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))
            .unwrap();

        let result =
            apply_patch(&path, &replace_line_patch("old", "new")).await;

        // Restore the mode so `tempdir` can clean the directory up.
        fs_err::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .unwrap();

        assert!(matches!(result, Err(PatchError::Io { .. })), "{result:?}");
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "old\n");
        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let leftovers: Vec<_> = fs_err::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != OsStr::new("f.txt"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }
}
