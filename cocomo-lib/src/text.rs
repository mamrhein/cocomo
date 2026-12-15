// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Line-based text comparison engine.
//!
//! Compares two text contents and produces a sequence of [`TextDifference`]
//! items that describe added, removed, and changed lines. Supports
//! syntax-aware comparison via [`Grammar`][crate::grammar::Grammar] and
//! configurable normalization through [`TextCompareSettings`].
//!
//! [`TextDiff::merged_rows`] additionally derives the aligned side-by-side
//! row model used by diff viewers: one [`MergedDiffRow`] per display row,
//! with a blank (`None`) cell wherever the other side carries the
//! difference.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fmt,
    hash::{Hash, Hasher},
    path::Path,
    time::{Duration, Instant},
};

use bytes::Bytes;
use similar::{Algorithm, DiffTag, capture_diff_slices_deadline};

use crate::{
    error::{FsError, FsOperation},
    fs::WritableFileSystem,
    grammar::{Grammar, Importance},
};

/// Granularity at which text comparison operates.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AlignmentMode {
    /// Compare at line granularity (default).
    #[default]
    Line,
    /// Compare at word granularity within lines.
    Word,
    /// Compare at character granularity.
    Character,
}

/// How whitespace differences should be handled during comparison.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WhitespaceMode {
    /// Treat all whitespace as significant.
    #[default]
    Sensitive,
    /// Trim leading and trailing whitespace before comparison.
    Trim,
    /// Ignore all whitespace differences.
    Insensitive,
}

/// Configuration for text comparison.
#[derive(Clone, Debug, Default)]
pub struct TextCompareSettings {
    /// Whether to perform a case-insensitive comparison.
    pub ignore_case: bool,
    /// How to handle whitespace differences.
    pub whitespace_mode: WhitespaceMode,
    /// Whether to skip blank lines during comparison.
    pub ignore_blank_lines: bool,
    /// Whether to skip comment lines. Requires a grammar to be set.
    pub ignore_comments: bool,
    /// Whether to treat numeric differences as equal. Compares numeric
    /// values within a tolerance when both sides contain a number.
    pub ignore_numeric_changes: bool,
    /// Regex patterns whose matches should be ignored during comparison.
    /// Each pattern is applied before comparing a line.
    pub ignore_regexes: Vec<regex::Regex>,
    /// Granularity of comparison.
    pub alignment_mode: AlignmentMode,
    /// Optional grammar for syntax-aware classification and normalization.
    pub grammar: Option<Grammar>,
}

impl TextCompareSettings {
    /// Create settings with all defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalize a line for comparison based on these settings.
    /// Returns the transformed text.
    pub(crate) fn normalize_line(&self, line: &str) -> String {
        let mut result = line.to_string();

        // Apply grammar normalization when available.
        if let Some(g) = &self.grammar {
            result = g.normalize_line(&result);
        }

        // Whitespace handling.
        match self.whitespace_mode {
            WhitespaceMode::Sensitive => {}
            WhitespaceMode::Trim => {
                result = result.trim().to_string();
            }
            WhitespaceMode::Insensitive => {
                result = result.split_whitespace().collect();
            }
        }

        // Case normalization.
        if self.ignore_case {
            result = result.to_lowercase();
        }

        // Apply ignore regexes.
        for re in &self.ignore_regexes {
            result = re.replace_all(&result, "").to_string();
        }

        result
    }

    /// Check whether a line should be skipped entirely (blank or comment).
    pub(crate) fn should_skip(&self, line: &str) -> bool {
        if self.ignore_blank_lines && line.trim().is_empty() {
            return true;
        }
        if self.ignore_comments
            && let Some(g) = &self.grammar
            && g.classify_line(line) == Importance::Comment
        {
            return true;
        }
        false
    }
}

/// Granularity at which to display differences within a changed line.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DiffGranularity {
    /// The entire line is different.
    #[default]
    Line,
    /// Specific words within the line differ.
    Word,
    /// Specific character ranges within the line differ.
    Character,
}

/// Information about a single line in a text file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LineInfo {
    /// 1-based line number in the original file.
    pub number: usize,
    /// Raw line content (without line ending).
    pub content: String,
    /// Tokenized segments produced by a grammar. Empty when no grammar is
    /// applied.
    pub tokens: Vec<Token>,
}

/// A classified segment of text within a [`LineInfo`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Token {
    /// The text content of this token.
    pub text: String,
    /// Importance level assigned by the grammar.
    pub importance: Importance,
    /// Byte offset within the line where this token starts.
    pub offset: usize,
}

impl LineInfo {
    /// Create a new `LineInfo` with no tokens.
    pub fn new(number: usize, content: String) -> Self {
        Self {
            number,
            content,
            tokens: Vec::new(),
        }
    }

    /// Tokenize this line using the given grammar.
    pub fn with_grammar(mut self, grammar: &Grammar) -> Self {
        let importance = grammar.classify_line(&self.content);
        self.tokens.push(Token {
            text: self.content.clone(),
            importance,
            offset: 0,
        });
        self
    }
}

/// A difference found between two texts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TextDifference {
    /// A single line exists in both texts but has different content.
    LineDifferent(LineInfo, LineInfo),
    /// Lines exist only in the right (new) text. The usize is the
    /// 1-based starting line number in the right text.
    LinesAdded(usize, Vec<LineInfo>),
    /// Lines exist only in the left (old) text. The usize is the
    /// 1-based starting line number in the left text.
    LinesRemoved(usize, Vec<LineInfo>),
    /// A block of lines was changed. Contains the starting line number in
    /// the left text, the removed lines, and the added lines.
    LinesChanged(usize, Vec<LineInfo>, Vec<LineInfo>),
    /// A blank line exists in both texts but was classified differently
    /// (e.g., different importance). Rare; kept for completeness.
    BlankLine,
}

impl fmt::Display for TextDifference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TextDifference::LineDifferent(left, right) => {
                write!(
                    f,
                    "line {}: {} -> {}",
                    left.number, left.content, right.content
                )
            }
            TextDifference::LinesAdded(start, lines) => {
                write!(f, "added {} lines starting at {}", lines.len(), start)
            }
            TextDifference::LinesRemoved(start, lines) => {
                write!(
                    f,
                    "removed {} lines starting at {}",
                    lines.len(),
                    start
                )
            }
            TextDifference::LinesChanged(start, removed, added) => {
                write!(
                    f,
                    "changed {} -> {} lines starting at {}",
                    removed.len(),
                    added.len(),
                    start
                )
            }
            TextDifference::BlankLine => {
                write!(f, "blank line difference")
            }
        }
    }
}

/// Alignment status of one row in a merged side-by-side view.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MergedRowStatus {
    /// Both sides show the same line.
    #[default]
    Same,
    /// Both sides show a line and both participate in the same
    /// difference.
    Changed,
    /// Only the right side carries the line.
    Inserted,
    /// Only the left side carries the line.
    Deleted,
}

impl MergedRowStatus {
    /// Whether the row participates in a difference.
    pub fn is_difference(self) -> bool {
        self != Self::Same
    }
}

/// One row of the aligned side-by-side view derived from a [`TextDiff`].
///
/// The cell of the side that lacks a line at this position is `None`; the
/// viewer renders it as a blank filler cell.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MergedDiffRow {
    /// Left (old) line, `None` for an inserted row.
    pub left: Option<LineInfo>,
    /// Right (new) line, `None` for a deleted row.
    pub right: Option<LineInfo>,
    /// Alignment status of the row.
    pub status: MergedRowStatus,
}

/// Result of a text comparison containing the sequence of differences.
#[derive(Clone, Debug, Default)]
pub struct TextDiff {
    /// All differences found between the two texts.
    pub differences: Vec<TextDifference>,
    /// Total number of lines in the left (old) text.
    pub left_line_count: usize,
    /// Total number of lines in the right (new) text.
    pub right_line_count: usize,
    /// Highest importance level among all differences.
    pub max_importance: Importance,
    /// Grammar-classified left lines that participated in the comparison,
    /// in file order, with their original 1-based line numbers. Skipped
    /// lines (blank or comment, per the settings) are absent.
    pub left_filtered: Vec<LineInfo>,
    /// Right counterpart of [`Self::left_filtered`].
    pub right_filtered: Vec<LineInfo>,
}

impl TextDiff {
    /// Return `true` when the texts are identical (no differences).
    pub fn is_empty(&self) -> bool {
        self.differences.is_empty()
    }

    /// Return the set of 1-based line numbers that participate in a
    /// difference, from either side.
    pub fn difference_line_numbers(&self) -> HashSet<usize> {
        let (mut numbers, right_numbers) =
            self.difference_line_numbers_by_side();
        numbers.extend(right_numbers);
        numbers
    }

    /// Return the 1-based line numbers that participate in a difference,
    /// split by side: the left (old) text's numbers first, the right (new)
    /// text's numbers second.
    ///
    /// Unlike [`Self::difference_line_numbers`], this keeps track of *which*
    /// text a differing line belongs to, which is what a side-by-side view
    /// needs to tell a left-only line from a right-only or changed one.
    pub fn difference_line_numbers_by_side(
        &self,
    ) -> (HashSet<usize>, HashSet<usize>) {
        let mut left_numbers = HashSet::new();
        let mut right_numbers = HashSet::new();
        for diff in &self.differences {
            match diff {
                TextDifference::LineDifferent(left, right) => {
                    left_numbers.insert(left.number);
                    right_numbers.insert(right.number);
                }
                TextDifference::LinesAdded(_, lines) => {
                    right_numbers.extend(lines.iter().map(|l| l.number));
                }
                TextDifference::LinesRemoved(_, lines) => {
                    left_numbers.extend(lines.iter().map(|l| l.number));
                }
                TextDifference::LinesChanged(_, removed, added) => {
                    left_numbers.extend(removed.iter().map(|l| l.number));
                    right_numbers.extend(added.iter().map(|l| l.number));
                }
                TextDifference::BlankLine => {}
            }
        }
        (left_numbers, right_numbers)
    }

    /// Return the aligned side-by-side rows for a viewer: one
    /// [`MergedDiffRow`] per display row, with blank (`None`) counterpart
    /// cells for inserted and deleted lines.
    ///
    /// The rows are derived from [`Self::differences`] and the comparison's
    /// line lists ([`Self::left_filtered`] / [`Self::right_filtered`], or
    /// just the line counts for a hand-built diff), so a viewer never has
    /// to re-derive the alignment itself.
    ///
    /// `LinesChanged` blocks pair their removed and added lines
    /// positionally; the remainder of the longer half is emitted as
    /// `Deleted`/`Inserted` filler rows. The rare
    /// [`TextDifference::BlankLine`] variant carries no line numbers and is
    /// skipped.
    pub fn merged_rows(&self) -> Vec<MergedDiffRow> {
        let mut rows = Vec::new();
        // Cursors are 0-based line numbers in the *raw* files; the filtered
        // indices advance only over lines that took part in the comparison.
        let (mut l, mut r) = (1usize, 1usize);
        let (mut li, mut ri) = (0usize, 0usize);
        for diff in &self.differences {
            match diff {
                TextDifference::LineDifferent(left, right) => {
                    Self::push_context(
                        &mut rows,
                        &mut l,
                        &mut r,
                        &mut li,
                        &mut ri,
                        left.number,
                        right.number,
                        &self.left_filtered,
                        &self.right_filtered,
                    );
                    rows.push(MergedDiffRow {
                        left: Some(left.clone()),
                        right: Some(right.clone()),
                        status: MergedRowStatus::Changed,
                    });
                    l += 1;
                    r += 1;
                    li += 1;
                    ri += 1;
                }
                TextDifference::LinesAdded(start, lines) => {
                    // The insertion anchors on the right side; its left
                    // position follows from the cursor offset.
                    let left_target =
                        Self::shift_anchor(*start, l as i64 - r as i64);
                    Self::push_context(
                        &mut rows,
                        &mut l,
                        &mut r,
                        &mut li,
                        &mut ri,
                        left_target,
                        *start,
                        &self.left_filtered,
                        &self.right_filtered,
                    );
                    for line in lines {
                        rows.push(MergedDiffRow {
                            left: None,
                            right: Some(line.clone()),
                            status: MergedRowStatus::Inserted,
                        });
                        r += 1;
                        ri += 1;
                    }
                }
                TextDifference::LinesRemoved(start, lines) => {
                    // The deletion anchors on the left side; its right
                    // position follows from the cursor offset.
                    let right_target =
                        Self::shift_anchor(*start, r as i64 - l as i64);
                    Self::push_context(
                        &mut rows,
                        &mut l,
                        &mut r,
                        &mut li,
                        &mut ri,
                        *start,
                        right_target,
                        &self.left_filtered,
                        &self.right_filtered,
                    );
                    for line in lines {
                        rows.push(MergedDiffRow {
                            left: Some(line.clone()),
                            right: None,
                            status: MergedRowStatus::Deleted,
                        });
                        l += 1;
                        li += 1;
                    }
                }
                TextDifference::LinesChanged(start, removed, added) => {
                    // The block anchors on the left side; the right context
                    // end follows from the cursor offset, keeping the right
                    // cursor's filtered partner aligned with the removed
                    // block's start.
                    let right_target =
                        Self::shift_anchor(*start, r as i64 - l as i64);
                    Self::push_context(
                        &mut rows,
                        &mut l,
                        &mut r,
                        &mut li,
                        &mut ri,
                        *start,
                        right_target,
                        &self.left_filtered,
                        &self.right_filtered,
                    );
                    let paired = removed.len().min(added.len());
                    for i in 0..paired {
                        rows.push(MergedDiffRow {
                            left: Some(removed[i].clone()),
                            right: Some(added[i].clone()),
                            status: MergedRowStatus::Changed,
                        });
                    }
                    for line in &removed[paired..] {
                        rows.push(MergedDiffRow {
                            left: Some(line.clone()),
                            right: None,
                            status: MergedRowStatus::Deleted,
                        });
                    }
                    for line in &added[paired..] {
                        rows.push(MergedDiffRow {
                            left: None,
                            right: Some(line.clone()),
                            status: MergedRowStatus::Inserted,
                        });
                    }
                    l += removed.len();
                    r += added.len();
                    li += removed.len();
                    ri += added.len();
                }
                // A blank-line classification difference carries no line
                // numbers to align on; ignore it.
                TextDifference::BlankLine => {}
            }
        }
        Self::push_context(
            &mut rows,
            &mut l,
            &mut r,
            &mut li,
            &mut ri,
            self.left_line_count + 1,
            self.right_line_count + 1,
            &self.left_filtered,
            &self.right_filtered,
        );
        rows
    }

    /// Translate a 1-based line anchor between the two files.
    ///
    /// Equal runs pair one-to-one, so a cluster's anchors on the two sides
    /// differ by exactly the cursor offset `r - l`; shifting an anchor known
    /// on one side by that offset keeps the context pairing aligned even
    /// after asymmetric clusters. The result clamps at zero, where the
    /// context loop treats the side as exhausted.
    fn shift_anchor(anchor: usize, offset: i64) -> usize {
        (anchor as i64 + offset).max(0) as usize
    }

    /// Emit aligned context rows until both raw line cursors reach their
    /// (exclusive) targets. Pairwise rows are `Same`; when one side still
    /// has lines before its target, the leftovers are emitted as
    /// `Deleted`/`Inserted` filler rows.
    ///
    /// A side's current line takes its content from the filtered list when
    /// it took part in the comparison there (advancing the filtered
    /// index), and is rebuilt as a plain unclassified line otherwise
    /// (settings-skipped lines are absent from the filtered lists).
    #[allow(clippy::too_many_arguments)]
    fn push_context(
        rows: &mut Vec<MergedDiffRow>,
        l: &mut usize,
        r: &mut usize,
        li: &mut usize,
        ri: &mut usize,
        left_target: usize,
        right_target: usize,
        left_filtered: &[LineInfo],
        right_filtered: &[LineInfo],
    ) {
        while *l < left_target || *r < right_target {
            let left = if *l < left_target {
                Some(take_filtered_line(left_filtered, li, *l))
            } else {
                None
            };
            let right = if *r < right_target {
                Some(take_filtered_line(right_filtered, ri, *r))
            } else {
                None
            };
            let status = match (&left, &right) {
                (Some(_), Some(_)) => MergedRowStatus::Same,
                (Some(_), None) => MergedRowStatus::Deleted,
                (None, Some(_)) => MergedRowStatus::Inserted,
                (None, None) => unreachable!("loop guard advances a side"),
            };
            rows.push(MergedDiffRow {
                left,
                right,
                status,
            });
            *l += usize::from(*l < left_target);
            *r += usize::from(*r < right_target);
        }
    }

    /// Return the first merged-row index (0-based, as produced by
    /// [`Self::merged_rows`]) of each contiguous difference group.
    ///
    /// These are the jump targets for next/previous-difference navigation:
    /// a merged row belongs to a difference when its status reports one,
    /// and adjacent such rows collapse into a single group.
    pub fn group_starts(&self) -> Vec<usize> {
        let mut groups: Vec<usize> = Vec::new();
        let mut prev_diff = false;
        for (i, row) in self.merged_rows().iter().enumerate() {
            let is_diff = row.status.is_difference();
            if is_diff && !prev_diff {
                groups.push(i);
            }
            prev_diff = is_diff;
        }
        groups
    }

    /// Return `(group, total)` for the merged row under the cursor: the
    /// 1-based index of the difference group the row falls in, and the
    /// total number of groups.
    ///
    /// Returns `(0, total)` when `row` precedes the first group and `(0, 0)`
    /// when there are no differences.
    pub fn position_of(&self, row: usize) -> (usize, usize) {
        let groups = self.group_starts();
        let total = groups.len();
        if total == 0 {
            return (0, 0);
        }
        // The cursor sits in the last group that starts at or before it.
        for (i, &start) in groups.iter().enumerate().rev() {
            if row >= start {
                return (i + 1, total);
            }
        }
        (0, total)
    }

    /// Iterate over differences, skipping those below the given importance
    /// threshold.
    pub fn filter_by_importance(
        &self,
        min: Importance,
    ) -> impl Iterator<Item = &TextDifference> {
        self.differences.iter().filter(move |diff| match diff {
            TextDifference::LineDifferent(left, right) => {
                left.tokens.iter().any(|t| t.importance >= min)
                    || right.tokens.iter().any(|t| t.importance >= min)
            }
            TextDifference::LinesAdded(_, lines)
            | TextDifference::LinesRemoved(_, lines) => lines
                .iter()
                .any(|l| l.tokens.iter().any(|t| t.importance >= min)),
            TextDifference::LinesChanged(_, removed, added) => {
                removed
                    .iter()
                    .any(|l| l.tokens.iter().any(|t| t.importance >= min))
                    || added
                        .iter()
                        .any(|l| l.tokens.iter().any(|t| t.importance >= min))
            }
            TextDifference::BlankLine => false,
        })
    }
}

/// Maximum time a single diff computation may take before the diff engine
/// falls back to a coarser but still valid approximation. This bounds the
/// worst case so that large files cannot freeze the GUI.
const DIFF_DEADLINE: Duration = Duration::from_millis(500);

/// Total line count (left plus right) above which the histogram algorithm
/// replaces patience: on very large inputs patience's per-anchor recursion
/// becomes the bottleneck, while histogram anchors on unique lines in a
/// single pass.
const LARGE_INPUT_LINES: usize = 10_000;

/// Choose the line diff algorithm for a pair of sequences of the given
/// total length. Shared by the text, merge, and patch engines so that all
/// three agree on where changes sit.
pub(crate) fn diff_algorithm(total_lines: usize) -> Algorithm {
    if total_lines > LARGE_INPUT_LINES {
        Algorithm::Histogram
    } else {
        Algorithm::Patience
    }
}

/// Compare two text contents and return a `TextDiff` describing all
/// differences.
///
/// The comparison uses the `similar` crate's line diff on normalized lines:
/// patience anchoring on lines unique to both sides keeps one-sided blocks
/// intact even amid repeated lines, and histogram takes over for very large
/// inputs. A deadline bounds the computation so large files cannot freeze
/// the caller; when it expires, the engine falls back to a coarser but
/// still valid diff. Lines are preprocessed according to `settings`
/// (whitespace trimming, case folding, comment skipping, etc.) before the
/// diff is computed.
pub fn compare_texts(
    left: &str,
    right: &str,
    settings: &TextCompareSettings,
) -> TextDiff {
    let left_lines: Vec<&str> = left.lines().collect();
    let right_lines: Vec<&str> = right.lines().collect();

    // Build filtered lists of (original_1_based_line_number, raw_line).
    let left_filtered: Vec<(usize, &str)> = left_lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !settings.should_skip(line))
        .map(|(i, line)| (i + 1, *line))
        .collect();

    let right_filtered: Vec<(usize, &str)> = right_lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !settings.should_skip(line))
        .map(|(i, line)| (i + 1, *line))
        .collect();

    // Pre-compute normalized forms for comparison. Use a wrapper type so
    // that the diff engine compares lines through `PartialEq` with custom
    // numeric logic.
    let ignore_numeric = settings.ignore_numeric_changes;
    let left_norm: Vec<NormLine> = left_filtered
        .iter()
        .map(|(_, line)| {
            NormLine(settings.normalize_line(line), ignore_numeric)
        })
        .collect();
    let right_norm: Vec<NormLine> = right_filtered
        .iter()
        .map(|(_, line)| {
            NormLine(settings.normalize_line(line), ignore_numeric)
        })
        .collect();

    // Compare with the similar crate's line diff. The deadline bounds the
    // computation; when it expires, similar falls back to a coarser but
    // still valid diff.
    let ops = capture_diff_slices_deadline(
        diff_algorithm(left_norm.len() + right_norm.len()),
        &left_norm[..],
        &right_norm[..],
        Some(Instant::now() + DIFF_DEADLINE),
    );

    // Use the settings grammar or fall back to plain text.
    let default_grammar = Grammar::plain_text();
    let grammar = settings.grammar.as_ref().unwrap_or(&default_grammar);

    // Walk the diff ops and build structured differences. Change clusters
    // are buffered until the next equal run, so a replacement surfaces as a
    // single LinesChanged.
    let mut differences = Vec::new();
    let mut max_importance = Importance::Ignored;

    let mut removed_buf: Vec<LineInfo> = Vec::new();
    let mut added_buf: Vec<LineInfo> = Vec::new();
    let mut left_start: Option<usize> = None;

    for op in &ops {
        if op.tag() == DiffTag::Equal {
            flush_changes(
                &mut differences,
                left_start.take(),
                std::mem::take(&mut removed_buf),
                std::mem::take(&mut added_buf),
            );
            continue;
        }
        // Delete and Replace carry removed lines; Insert and Replace carry
        // added lines.
        if matches!(op.tag(), DiffTag::Delete | DiffTag::Replace) {
            for index in op.old_range() {
                let (orig_num, raw) = left_filtered[index];
                let info = LineInfo::new(orig_num, raw.to_string())
                    .with_grammar(grammar);
                update_max_importance(&mut max_importance, &info);
                left_start.get_or_insert(orig_num);
                removed_buf.push(info);
            }
        }
        if matches!(op.tag(), DiffTag::Insert | DiffTag::Replace) {
            for index in op.new_range() {
                let (orig_num, raw) = right_filtered[index];
                let info = LineInfo::new(orig_num, raw.to_string())
                    .with_grammar(grammar);
                update_max_importance(&mut max_importance, &info);
                added_buf.push(info);
            }
        }
    }

    // Flush remaining changes at end of input.
    flush_changes(&mut differences, left_start, removed_buf, added_buf);

    // Tokenize the lines that survived filtering for the merged row model
    // (the difference blocks own the classification of the differing
    // lines).
    let left_filtered = left_filtered
        .iter()
        .map(|(num, raw)| {
            LineInfo::new(*num, (*raw).to_string()).with_grammar(grammar)
        })
        .collect();
    let right_filtered = right_filtered
        .iter()
        .map(|(num, raw)| {
            LineInfo::new(*num, (*raw).to_string()).with_grammar(grammar)
        })
        .collect();

    TextDiff {
        differences,
        left_line_count: left_lines.len(),
        right_line_count: right_lines.len(),
        max_importance,
        left_filtered,
        right_filtered,
    }
}

/// Take the filtered line at the current filtered index when it is the
/// cursor's raw line number, advancing the index; otherwise build a plain
/// unclassified line for a settings-skipped raw line.
fn take_filtered_line(
    filtered: &[LineInfo],
    idx: &mut usize,
    number: usize,
) -> LineInfo {
    if let Some(info) = filtered.get(*idx)
        && info.number == number
    {
        *idx += 1;
        return info.clone();
    }
    LineInfo::new(number, String::new())
}

/// Wrapper around a normalized line that implements `PartialEq` with optional
/// numeric comparison semantics.
struct NormLine(String, bool); // (normalized_text, ignore_numeric)

impl PartialEq for NormLine {
    fn eq(&self, other: &Self) -> bool {
        if self.1
            && let (Ok(x), Ok(y)) =
                (self.0.trim().parse::<f64>(), other.0.trim().parse::<f64>())
            && (x - y).abs() < 1e-9
        {
            return true;
        }
        self.0 == other.0
    }
}

impl Eq for NormLine {}

impl Hash for NormLine {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // The numeric-tolerance equality in `PartialEq` is not transitive,
        // so no hash function can be perfectly consistent with it. The
        // `similar` crate only uses hashes to bucket candidate matches and
        // documents that they never influence the diff result; matching
        // itself goes through `PartialEq`, so numerically equal but
        // textually different lines still compare equal.
        self.0.hash(state);
        self.1.hash(state);
    }
}

/// Update `max_importance` if any token in the line has higher importance.
fn update_max_importance(max: &mut Importance, line: &LineInfo) {
    for token in &line.tokens {
        if token.importance > *max {
            *max = token.importance;
        }
    }
}

// ---------------------------------------------------------------------------
// Flush accumulated removed/added lines into `TextDifference` variants.
// ---------------------------------------------------------------------------

fn flush_changes(
    differences: &mut Vec<TextDifference>,
    left_start: Option<usize>,
    removed: Vec<LineInfo>,
    added: Vec<LineInfo>,
) {
    // Lines only added in right.
    if removed.is_empty() && !added.is_empty() {
        let start = added.first().map(|l| l.number);
        if let Some(start) = start {
            differences.push(TextDifference::LinesAdded(start, added));
        }
        return;
    }
    // Lines only removed from left.
    if !removed.is_empty() && added.is_empty() {
        if let Some(s) = left_start {
            differences.push(TextDifference::LinesRemoved(s, removed));
        }
        return;
    }
    // Lines changed (both removed and added).
    if !removed.is_empty()
        && !added.is_empty()
        && let Some(s) = left_start
    {
        differences.push(TextDifference::LinesChanged(s, removed, added));
    }
}

// ---------------------------------------------------------------------------
// Convenience: compare two lines for equality under settings
// ---------------------------------------------------------------------------

/// Compare two individual lines for equality under the given settings.
/// Returns `true` when the lines are considered equal.
pub fn lines_equal(
    left: &str,
    right: &str,
    settings: &TextCompareSettings,
) -> bool {
    if settings.ignore_numeric_changes
        && let (Ok(l), Ok(r)) =
            (left.trim().parse::<f64>(), right.trim().parse::<f64>())
        && (l - r).abs() < 1e-9
    {
        return true;
    }
    settings.normalize_line(left) == settings.normalize_line(right)
}

// ---------------------------------------------------------------------------
// Content-level edits (issue #114)
// ---------------------------------------------------------------------------

/// The side of a text diff a content-level operation acts on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextSide {
    /// The left (old) file.
    Left,
    /// The right (new) file.
    #[default]
    Right,
}

impl TextSide {
    /// The other side of the comparison.
    pub fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    /// The side's display label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    /// The line `row` carries on this side, `None` when the row is blank
    /// here.
    pub fn line(self, row: &MergedDiffRow) -> Option<&LineInfo> {
        match self {
            Self::Left => row.left.as_ref(),
            Self::Right => row.right.as_ref(),
        }
    }
}

/// A content-level operation on the lines of a selected merged-row range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextOp {
    /// Copy the selected lines of the source side onto the other side.
    Copy,
    /// Copy the selected lines onto the other side *and* drop them from
    /// the source side.
    Move,
    /// Drop the selected lines from their side.
    Delete,
}

impl TextOp {
    /// The operation's display label (the imperative verb).
    pub fn label(self) -> &'static str {
        match self {
            Self::Copy => "Copy",
            Self::Move => "Move",
            Self::Delete => "Delete",
        }
    }
}

/// The full-content rewrite a content-level operation produces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextContentEdit {
    /// The operation that produced this edit.
    pub op: TextOp,
    /// The side whose selected lines the operation read.
    pub side: TextSide,
    /// Number of source lines the splice moved or dropped.
    pub line_count: usize,
    /// New content of the left file, `None` when the left stays as is.
    pub left: Option<String>,
    /// New content of the right file, `None` when the right stays as is.
    pub right: Option<String>,
}

impl TextContentEdit {
    /// One-line description of the edit for the confirmation dialog.
    pub fn summary(&self) -> String {
        let lines = if self.line_count == 1 {
            "1 line".to_string()
        } else {
            format!("{} lines", self.line_count)
        };
        match self.op {
            TextOp::Delete => {
                format!("Delete {lines} from the {} file.", self.side.label())
            }
            TextOp::Copy | TextOp::Move => format!(
                "{} {lines} {} \u{2192} {}.",
                self.op.label(),
                self.side.label(),
                self.side.other().label()
            ),
        }
    }
}

/// Apply content-level operation `op` to the inclusive merged-row range
/// `rows` (indices as produced by [`TextDiff::merged_rows`]) of the diff
/// between `left` and `right`.
///
/// The operation splices the selected lines of `side` into the other
/// side's content (Copy/Move) or drops them from their own side
/// (Delete): `Copy` rewrites the target side only, `Move` rewrites both
/// sides, and `Delete` rewrites the source side. Selected rows whose
/// source cell is blank contribute no lines; the target range a Copy/Move
/// replaces is the target-side lines the selection covers — a selection
/// that covers none is a pure insertion before the first target line
/// below it (or at the end of the file).
///
/// Returns `None` when the selection carries no source line or `rows`
/// does not address any merged row. Lines skipped by the compare
/// settings inside a covered raw range travel with the splice: the row
/// model addresses raw file regions, not the filtered comparison.
pub fn apply_text_op(
    left: &str,
    right: &str,
    merged: &[MergedDiffRow],
    rows: (usize, usize),
    side: TextSide,
    op: TextOp,
) -> Option<TextContentEdit> {
    if merged.is_empty() {
        return None;
    }
    let (row_from, row_to) = (rows.0, rows.1.min(merged.len() - 1));
    if row_from > row_to {
        return None;
    }
    // The raw line numbers the selection covers on each side; within a
    // contiguous row range each side's lines are contiguous.
    let mut src: Vec<&LineInfo> = Vec::new();
    let mut tgt: Vec<usize> = Vec::new();
    for row in &merged[row_from..=row_to] {
        if let Some(line) = side.line(row) {
            src.push(line);
        }
        if let Some(line) = side.other().line(row) {
            tgt.push(line.number);
        }
    }
    if src.is_empty() {
        return None;
    }
    let src_nums: Vec<usize> = src.iter().map(|line| line.number).collect();
    let src_contents: Vec<&str> =
        src.iter().map(|line| line.content.as_str()).collect();
    let target = side.other();
    let rewrite_target = |content: &str| -> String {
        match (tgt.first(), tgt.last()) {
            (Some(&from), Some(&to)) => {
                splice_lines(content, from, to, &src_contents)
            }
            _ => {
                // Pure insertion: before the first target line the rows
                // below the selection carry, or at the end of the file.
                let before = merged[row_to + 1..]
                    .iter()
                    .find_map(|row| target.line(row))
                    .map_or(usize::MAX, |line| line.number);
                splice_lines(
                    content,
                    before,
                    before.saturating_sub(1),
                    &src_contents,
                )
            }
        }
    };
    let (new_left, new_right) = match (op, side) {
        (TextOp::Delete, TextSide::Left) => {
            (Some(remove_lines(left, &src_nums)), None)
        }
        (TextOp::Delete, TextSide::Right) => {
            (None, Some(remove_lines(right, &src_nums)))
        }
        (TextOp::Copy, TextSide::Left) => (None, Some(rewrite_target(right))),
        (TextOp::Copy, TextSide::Right) => (Some(rewrite_target(left)), None),
        (TextOp::Move, TextSide::Left) => (
            Some(remove_lines(left, &src_nums)),
            Some(rewrite_target(right)),
        ),
        (TextOp::Move, TextSide::Right) => (
            Some(rewrite_target(left)),
            Some(remove_lines(right, &src_nums)),
        ),
    };
    Some(TextContentEdit {
        op,
        side,
        line_count: src_nums.len(),
        left: new_left,
        right: new_right,
    })
}

/// Write the full `content` to `path` through `fs`'s write path, creating
/// the file on demand: a missing file (an orphan side of a comparison)
/// is created in its parent directory before the write.
pub async fn write_content<N>(
    fs: &N,
    path: &Path,
    content: &str,
) -> Result<(), FsError>
where
    N: WritableFileSystem<Nid = u64> + ?Sized,
{
    let id = match fs.resolve_path(path).await {
        Ok(id) => crate::FileId::new(*id.get()),
        Err(FsError::NotFound { .. }) => {
            let name =
                path.file_name().ok_or_else(|| FsError::InvalidArgument {
                    operation: FsOperation::CreateFile,
                    path: path.to_path_buf(),
                    message: "path has no file name".into(),
                })?;
            let parent =
                path.parent().ok_or_else(|| FsError::InvalidArgument {
                    operation: FsOperation::CreateFile,
                    path: path.to_path_buf(),
                    message: "path has no parent directory".into(),
                })?;
            let parent_id = fs.resolve_path(parent).await?;
            fs.create_file(
                crate::DirId::new(*parent_id.get()),
                OsStr::new(name),
            )
            .await?
        }
        Err(e) => return Err(e),
    };
    fs.write_node(id, Bytes::from(content.to_string())).await
}

/// The raw lines of `content` (without terminators) plus a flag telling
/// whether the file ends with a newline.
fn raw_lines(content: &str) -> (Vec<&str>, bool) {
    if content.is_empty() {
        return (Vec::new(), false);
    }
    let trailing = content.ends_with('\n');
    let body = if trailing {
        &content[..content.len() - 1]
    } else {
        content
    };
    (body.split('\n').collect(), trailing)
}

/// Re-join raw lines, restoring the trailing newline of the file they
/// came from.
fn join_lines(lines: &[String], trailing: bool) -> String {
    let mut out = lines.join("\n");
    if trailing && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Splice `inserted` (raw line contents without terminators) into
/// `content`, replacing the 1-based inclusive raw line range
/// `from..=to`. An empty range (`to < from`) inserts before line `from`;
/// a `from` past the last line appends at the end of the file. The
/// file's trailing-newline state is preserved.
fn splice_lines(
    content: &str,
    from: usize,
    to: usize,
    inserted: &[&str],
) -> String {
    let (lines, trailing) = raw_lines(content);
    let start = from.saturating_sub(1).min(lines.len());
    let end = if to < from {
        start
    } else {
        to.min(lines.len())
    };
    let mut out: Vec<String> =
        Vec::with_capacity(lines.len() + inserted.len());
    out.extend(lines[..start].iter().map(|line| line.to_string()));
    out.extend(inserted.iter().map(|line| line.to_string()));
    out.extend(lines[end..].iter().map(|line| line.to_string()));
    join_lines(&out, trailing)
}

/// Drop the 1-based raw lines listed in `numbers` (ascending, as taken
/// from the merged rows) from `content`.
fn remove_lines(content: &str, numbers: &[usize]) -> String {
    let (lines, trailing) = raw_lines(content);
    let kept: Vec<String> = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| numbers.binary_search(&(index + 1)).is_err())
        .map(|(_, line)| line.to_string())
        .collect();
    join_lines(&kept, trailing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_settings() -> TextCompareSettings {
        TextCompareSettings::new()
    }

    #[test]
    fn identical_texts_produce_no_diff() {
        let text = "hello\nworld\n";
        let diff = compare_texts(text, text, &default_settings());
        assert!(diff.is_empty());
        assert_eq!(diff.left_line_count, 2);
        assert_eq!(diff.right_line_count, 2);
    }

    #[test]
    fn detects_added_line() {
        let left = "alpha\nbeta\n";
        let right = "alpha\nbeta\ngamma\n";
        let diff = compare_texts(left, right, &default_settings());
        assert!(!diff.is_empty());
        assert_eq!(diff.differences.len(), 1);
    }

    #[test]
    fn detects_removed_line() {
        let left = "alpha\nbeta\ngamma\n";
        let right = "alpha\nbeta\n";
        let diff = compare_texts(left, right, &default_settings());
        assert!(!diff.is_empty());
    }

    #[test]
    fn detects_changed_line() {
        let left = "hello\nworld\n";
        let right = "hello\neveryone\n";
        let diff = compare_texts(left, right, &default_settings());
        assert!(!diff.is_empty());
    }

    #[test]
    fn ignore_case() {
        let mut settings = default_settings();
        settings.ignore_case = true;
        let diff = compare_texts("Hello\n", "hello\n", &settings);
        assert!(diff.is_empty());
    }

    #[test]
    fn ignore_whitespace_trim() {
        let mut settings = default_settings();
        settings.whitespace_mode = WhitespaceMode::Trim;
        let diff = compare_texts("  hello  \n", "hello\n", &settings);
        assert!(diff.is_empty());
    }

    #[test]
    fn ignore_blank_lines() {
        let mut settings = default_settings();
        settings.ignore_blank_lines = true;
        let left = "alpha\n\nbeta\n";
        let right = "alpha\nbeta\n";
        let diff = compare_texts(left, right, &settings);
        assert!(diff.is_empty());
    }

    #[test]
    fn ignore_comments_with_grammar() {
        let mut settings = default_settings();
        settings.ignore_comments = true;
        settings.grammar = Some(Grammar::rust());
        let left = "// old comment\nfn main() {}\n";
        let right = "// new comment\nfn main() {}\n";
        let diff = compare_texts(left, right, &settings);
        assert!(diff.is_empty());
    }

    #[test]
    fn ignore_numeric_changes() {
        let mut settings = default_settings();
        settings.ignore_numeric_changes = true;
        let diff = compare_texts("42\n", "42.0\n", &settings);
        assert!(diff.is_empty());
    }

    #[test]
    fn lines_equal_basic() {
        assert!(lines_equal("hello", "hello", &default_settings()));
        assert!(!lines_equal("hello", "world", &default_settings()));
    }

    #[test]
    fn line_info_with_grammar() {
        let grammar = Grammar::rust();
        let line =
            LineInfo::new(1, "// comment".into()).with_grammar(&grammar);
        assert_eq!(line.tokens.len(), 1);
        assert_eq!(line.tokens[0].importance, Importance::Comment);
    }

    #[test]
    fn text_diff_display() {
        let left = LineInfo::new(1, "old".into());
        let right = LineInfo::new(1, "new".into());
        let diff = TextDifference::LineDifferent(left, right);
        let display = format!("{}", diff);
        assert!(display.contains("old"));
        assert!(display.contains("new"));
    }

    #[test]
    fn max_importance_tracked() {
        let mut settings = default_settings();
        settings.grammar = Some(Grammar::rust());
        let diff = compare_texts(
            "// comment\nfn main() {}\n",
            "// comment\nfn foo() {}\n",
            &settings,
        );
        assert!(!diff.is_empty());
        assert_eq!(diff.max_importance, Importance::Code);
    }

    #[test]
    fn filter_by_importance() {
        let mut settings = default_settings();
        settings.grammar = Some(Grammar::rust());
        let diff = compare_texts("fn main() {}\n", "fn foo() {}\n", &settings);
        // Code-level differences should pass.
        let code_diffs: Vec<_> =
            diff.filter_by_importance(Importance::Code).collect();
        assert!(!code_diffs.is_empty());
    }

    #[test]
    fn empty_text_comparison() {
        let diff = compare_texts("", "", &default_settings());
        assert!(diff.is_empty());
    }

    #[test]
    fn single_line_texts() {
        let diff = compare_texts("a", "b", &default_settings());
        assert!(!diff.is_empty());
    }

    /// A diff with line 3 differing, lines 4 and 5 added on the right, and
    /// line 7 (left) / line 9 (right) differing.
    fn navigation_diff() -> TextDiff {
        let left = "l1\nl2\nA\nl4\nl5\nl6\nB\nl8\nl9\nl10\n";
        let right = "l1\nl2\nB\nX\nY\nl4\nl5\nl6\nA\nl8\nl9\nl10\n";
        compare_texts(left, right, &default_settings())
    }

    #[test]
    fn difference_line_numbers_collects_both_sides() {
        let numbers = navigation_diff().difference_line_numbers();
        for n in [3, 4, 5, 7] {
            assert!(numbers.contains(&n), "missing line {n}");
        }
        assert!(!numbers.contains(&1));
        assert!(!numbers.contains(&10));
    }

    #[test]
    fn difference_line_numbers_by_side_splits_sides() {
        let (left, right) =
            navigation_diff().difference_line_numbers_by_side();
        // Line 3 differs on both sides (left 3 ↔ right 8), lines 4 and 5
        // were added on the right only, line 7 (left) pairs with line 9
        // (right).
        assert_eq!(left, HashSet::from([3, 7]));
        assert_eq!(right, HashSet::from([3, 4, 5, 9]));
    }

    #[test]
    fn group_starts_merges_contiguous_rows() {
        // Merged rows 2, 3, 4 (0-based) form one group, row 8 another.
        assert_eq!(navigation_diff().group_starts(), vec![2, 8]);
    }

    #[test]
    fn group_starts_is_empty_without_differences() {
        assert!(TextDiff::default().group_starts().is_empty());
    }

    #[test]
    fn position_of_reports_one_based_group() {
        let diff = navigation_diff();
        // Before the first group.
        assert_eq!(diff.position_of(0), (0, 2));
        assert_eq!(diff.position_of(3), (1, 2));
        assert_eq!(diff.position_of(11), (2, 2));
    }

    #[test]
    fn position_of_without_differences_is_zero() {
        assert_eq!(TextDiff::default().position_of(0), (0, 0));
    }

    #[test]
    fn merged_rows_pad_insertions_with_blank_left_cells() {
        let diff =
            compare_texts("a\nb\n", "a\nx\ny\nb\n", &default_settings());
        let rows = diff.merged_rows();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].status, MergedRowStatus::Same);
        assert_eq!(rows[1].status, MergedRowStatus::Inserted);
        assert_eq!(rows[1].left, None);
        assert_eq!(
            rows[1]
                .right
                .as_ref()
                .map(|l| (l.number, l.content.as_str())),
            Some((2, "x"))
        );
        assert_eq!(rows[2].status, MergedRowStatus::Inserted);
        // The trailing context line stays paired after the block; the
        // right line number reflects the shift caused by the insertion.
        assert_eq!(rows[3].status, MergedRowStatus::Same);
        assert_eq!(rows[3].left.as_ref().map(|l| l.number), Some(2));
        assert_eq!(rows[3].right.as_ref().map(|l| l.number), Some(4));
        assert_eq!(
            rows[3].right.as_ref().map(|l| l.content.as_str()),
            Some("b")
        );
    }

    #[test]
    fn merged_rows_pad_deletions_with_blank_right_cells() {
        let diff = compare_texts("a\nx\nb\n", "a\nb\n", &default_settings());
        let rows = diff.merged_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].status, MergedRowStatus::Deleted);
        assert_eq!(rows[1].right, None);
        assert_eq!(
            rows[1]
                .left
                .as_ref()
                .map(|l| (l.number, l.content.as_str())),
            Some((2, "x"))
        );
        assert_eq!(rows[2].status, MergedRowStatus::Same);
    }

    #[test]
    fn merged_rows_pair_changed_blocks_and_pad_the_remainder() {
        // One left line is replaced by two right lines.
        let diff = compare_texts("a\nb\n", "a\nx\ny\n", &default_settings());
        let rows = diff.merged_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].status, MergedRowStatus::Same);
        // The exact hunk shape depends on the LCS; what must hold is one
        // Changed row followed by one Inserted filler row.
        let statuses: Vec<MergedRowStatus> =
            rows.iter().map(|row| row.status).collect();
        assert!(
            statuses.contains(&MergedRowStatus::Changed)
                && statuses.contains(&MergedRowStatus::Inserted),
            "unexpected statuses: {statuses:?}"
        );
        let changed = rows
            .iter()
            .find(|row| row.status == MergedRowStatus::Changed)
            .unwrap();
        assert!(changed.left.is_some() && changed.right.is_some());
    }

    #[test]
    fn merged_rows_pair_skipped_context_lines() {
        // With blank lines ignored, the blank context row must still be
        // paired on both sides in the merged view.
        let mut settings = default_settings();
        settings.ignore_blank_lines = true;
        let diff = compare_texts("a\n\nb\n", "a\n\nB\n", &settings);
        assert!(!diff.is_empty());
        let rows = diff.merged_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].status, MergedRowStatus::Same);
        assert_eq!(rows[1].left.as_ref().map(|l| l.number), Some(2));
        assert_eq!(rows[1].right.as_ref().map(|l| l.number), Some(2));
        assert_eq!(rows[2].status, MergedRowStatus::Changed);
    }

    #[test]
    fn merged_rows_of_handbuilt_diff_fall_back_to_empty_context() {
        // A hand-built diff carries no filtered line lists; context rows
        // still align by line number, with empty placeholder content.
        let diff = TextDiff {
            differences: vec![TextDifference::LinesAdded(
                2,
                vec![LineInfo::new(2, "x".into())],
            )],
            left_line_count: 2,
            right_line_count: 3,
            ..Default::default()
        };
        let rows = diff.merged_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].status, MergedRowStatus::Same);
        assert_eq!(rows[0].left.as_ref().map(|l| l.number), Some(1));
        assert_eq!(rows[1].status, MergedRowStatus::Inserted);
        assert_eq!(rows[2].status, MergedRowStatus::Same);
        assert_eq!(rows[2].left.as_ref().map(|l| l.number), Some(2));
        assert_eq!(rows[2].right.as_ref().map(|l| l.number), Some(3));
    }

    #[test]
    fn orphan_block_near_duplicate_lines_is_not_fragmented() {
        // The repeated "beta" lines act as duplicate anchors that admit
        // several equally good alignments. The old engine anchored on the
        // wrong duplicate: it split the one-sided "beta", "beta" block into
        // fragments and paired its tail with unrelated right-side content,
        // surfacing as a bogus LinesChanged. The block must stay one clean
        // cluster on each side at the correct line numbers.
        let left = "alpha\nbeta\nbeta\n";
        let right = "beta\nalpha\nalpha\n";
        let diff = compare_texts(left, right, &default_settings());

        assert!(
            !diff.differences.iter().any(|d| matches!(
                d,
                TextDifference::LinesChanged(..)
                    | TextDifference::LineDifferent(..)
            )),
            "expected clean added/removed clusters only, got {:#?}",
            diff.differences
        );

        fn texts(lines: &[LineInfo]) -> Vec<&str> {
            lines.iter().map(|l| l.content.as_str()).collect()
        }
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for difference in &diff.differences {
            match difference {
                TextDifference::LinesAdded(start, lines) => {
                    added.push((*start, texts(lines)));
                }
                TextDifference::LinesRemoved(start, lines) => {
                    removed.push((*start, texts(lines)));
                }
                _ => {}
            }
        }
        // The right-side insertion is one LinesAdded at right line 1, and
        // the left-side block is one LinesRemoved at left lines 2-3.
        assert_eq!(added, [(1, vec!["beta", "alpha"])]);
        assert_eq!(removed, [(2, vec!["beta", "beta"])]);
    }

    #[test]
    fn merged_rows_do_not_repeat_lines_after_asymmetric_blocks() {
        // A replacement that grows the right side, followed by a one-sided
        // insertion, leaves the two side cursors offset. The merged view
        // must translate the insertion's anchor to the left side instead of
        // assuming both sides are in sync, or later lines get emitted twice
        // (and earlier ones can vanish from the view).
        let left = "alpha\nbeta\ngamma\ndelta\n";
        let right = "one\ntwo\nthree\nbeta\nINSERTED\ngamma\ndelta2\n";
        let diff = compare_texts(left, right, &default_settings());
        let rows = diff.merged_rows();

        let left_numbers: Vec<usize> = rows
            .iter()
            .filter_map(|row| row.left.as_ref().map(|l| l.number))
            .collect();
        let right_numbers: Vec<usize> = rows
            .iter()
            .filter_map(|row| row.right.as_ref().map(|r| r.number))
            .collect();
        // Every line of both files appears exactly once, in order.
        assert_eq!(left_numbers, vec![1, 2, 3, 4]);
        assert_eq!(right_numbers, vec![1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn large_input_insertion_stays_single_cluster() {
        // Inputs above LARGE_INPUT_LINES take the histogram branch; a
        // unique block inserted into a large file must still surface as one
        // LinesAdded at the correct position, and the computation must stay
        // within the deadline.
        let mut left_lines: Vec<String> = Vec::new();
        let mut right_lines: Vec<String> = Vec::new();
        for i in 1..=6_000 {
            if i == 3_001 {
                right_lines.push("UNIQUE_A".into());
                right_lines.push("UNIQUE_B".into());
                right_lines.push("UNIQUE_C".into());
            }
            left_lines.push(format!("line {i}"));
            right_lines.push(format!("line {i}"));
        }
        let left = left_lines.join("\n");
        let right = right_lines.join("\n");
        let diff = compare_texts(&left, &right, &default_settings());
        assert_eq!(diff.differences.len(), 1);
        match &diff.differences[0] {
            TextDifference::LinesAdded(start, lines) => {
                assert_eq!(*start, 3_001);
                let contents: Vec<&str> =
                    lines.iter().map(|l| l.content.as_str()).collect();
                assert_eq!(contents, ["UNIQUE_A", "UNIQUE_B", "UNIQUE_C"]);
            }
            other => panic!("unexpected difference: {other:?}"),
        }
    }

    // -- content-level edits (issue #114) ---------------------------------

    fn merged(left: &str, right: &str) -> Vec<MergedDiffRow> {
        compare_texts(left, right, &default_settings()).merged_rows()
    }

    #[test]
    fn copy_replaces_covered_target_lines() {
        let left = "alpha\nbeta\n";
        let right = "alpha\ngamma\n";
        let rows = merged(left, right);
        // Row 1 carries `beta` on the left and `gamma` on the right.
        let edit = apply_text_op(
            left,
            right,
            &rows,
            (1, 1),
            TextSide::Right,
            TextOp::Copy,
        )
        .expect("edit");
        assert_eq!(edit.line_count, 1);
        assert_eq!(edit.left.as_deref(), Some("alpha\ngamma\n"));
        assert_eq!(edit.right, None);
    }

    #[test]
    fn copy_inserts_when_target_side_is_blank() {
        let left = "alpha\nbeta\n";
        let right = "alpha\ngamma\nbeta\n";
        let rows = merged(left, right);
        // The row carrying `gamma` is blank on the left: the copy is a
        // pure insertion before the next left line.
        let row = rows
            .iter()
            .position(|row| {
                row.right.as_ref().is_some_and(|l| l.content == "gamma")
            })
            .expect("gamma row");
        let edit = apply_text_op(
            left,
            right,
            &rows,
            (row, row),
            TextSide::Right,
            TextOp::Copy,
        )
        .expect("edit");
        assert_eq!(edit.left.as_deref(), Some("alpha\ngamma\nbeta\n"));
        assert_eq!(edit.right, None);
    }

    #[test]
    fn copy_appends_at_end_of_file() {
        let left = "a\nb\n";
        let right = "a\n";
        let rows = merged(left, right);
        // The row carrying `b` is blank on the right and no row below it
        // carries a right line: the copy appends at the end.
        let row = rows
            .iter()
            .position(|row| {
                row.left.as_ref().is_some_and(|l| l.content == "b")
            })
            .expect("b row");
        let edit = apply_text_op(
            left,
            right,
            &rows,
            (row, row),
            TextSide::Left,
            TextOp::Copy,
        )
        .expect("edit");
        assert_eq!(edit.right.as_deref(), Some("a\nb\n"));
    }

    #[test]
    fn move_rewrites_both_sides() {
        let left = "alpha\nbeta\n";
        let right = "alpha\n";
        let rows = merged(left, right);
        let edit = apply_text_op(
            left,
            right,
            &rows,
            (1, 1),
            TextSide::Left,
            TextOp::Move,
        )
        .expect("edit");
        assert_eq!(edit.left.as_deref(), Some("alpha\n"));
        assert_eq!(edit.right.as_deref(), Some("alpha\nbeta\n"));
    }

    #[test]
    fn delete_drops_source_lines() {
        let left = "alpha\nbeta\ngamma\n";
        let right = "alpha\nbeta\ngamma\n";
        let rows = merged(left, right);
        let edit = apply_text_op(
            left,
            right,
            &rows,
            (0, 1),
            TextSide::Right,
            TextOp::Delete,
        )
        .expect("edit");
        assert_eq!(edit.line_count, 2);
        assert_eq!(edit.left, None);
        assert_eq!(edit.right.as_deref(), Some("gamma\n"));
    }

    #[test]
    fn edits_preserve_missing_trailing_newline() {
        let left = "alpha\nbeta";
        let right = "alpha\ngamma";
        let rows = merged(left, right);
        let edit = apply_text_op(
            left,
            right,
            &rows,
            (1, 1),
            TextSide::Right,
            TextOp::Copy,
        )
        .expect("edit");
        assert_eq!(edit.left.as_deref(), Some("alpha\ngamma"));
    }

    #[test]
    fn copy_multi_row_selection() {
        let left = "a\nb\nc\nd\n";
        let right = "a\nX\nd\n";
        let rows = merged(left, right);
        // Select the two rows carrying `b` and `c` on the left and copy
        // them onto the row carrying `X` on the right.
        let from = rows
            .iter()
            .position(|row| {
                row.left.as_ref().is_some_and(|l| l.content == "b")
            })
            .expect("b row");
        let to = rows
            .iter()
            .position(|row| {
                row.left.as_ref().is_some_and(|l| l.content == "c")
            })
            .expect("c row");
        let edit = apply_text_op(
            left,
            right,
            &rows,
            (from, to),
            TextSide::Left,
            TextOp::Copy,
        )
        .expect("edit");
        assert_eq!(edit.line_count, 2);
        assert_eq!(edit.right.as_deref(), Some("a\nb\nc\nd\n"));
    }

    #[test]
    fn apply_text_op_rejects_degenerate_selections() {
        let left = "alpha\n";
        let right = "beta\n";
        let rows = merged(left, right);
        // A selection entirely past the row model.
        assert!(
            apply_text_op(
                left,
                right,
                &rows,
                (9, 10),
                TextSide::Right,
                TextOp::Copy
            )
            .is_none()
        );
        // A selection whose source side is blank carries no lines.
        assert!(
            apply_text_op(
                "alpha\n",
                "alpha\nbeta\n",
                &merged("alpha\n", "alpha\nbeta\n"),
                (1, 1),
                TextSide::Left,
                TextOp::Delete,
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn write_content_overwrites_existing_file() {
        use crate::{fs::NodeFileSystem, mockfs::MockFs};
        let fs = MockFs::new("mock").with_file("/root/a.txt", "old");
        write_content(&fs, Path::new("/root/a.txt"), "new\n")
            .await
            .expect("write");
        let id = fs.resolve_path(Path::new("/root/a.txt")).await.unwrap();
        let bytes = fs
            .read_node(crate::FileId::new(*id.get()), None)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), b"new\n");
    }

    #[tokio::test]
    async fn write_content_creates_missing_file() {
        use crate::{fs::NodeFileSystem, mockfs::MockFs};
        let fs = MockFs::new("mock").with_dir("/root");
        write_content(&fs, Path::new("/root/new.txt"), "created\n")
            .await
            .expect("write");
        let id = fs.resolve_path(Path::new("/root/new.txt")).await.unwrap();
        let bytes = fs
            .read_node(crate::FileId::new(*id.get()), None)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), b"created\n");
    }

    #[tokio::test]
    async fn write_content_propagates_fs_errors() {
        use crate::{
            error::{FsError, FsOperation},
            mockfs::MockFs,
        };
        let fs = MockFs::new("mock")
            .with_file("/root/ro.txt", "old")
            .with_error(
                "/root/ro.txt",
                FsError::PermissionDenied {
                    operation: FsOperation::Write,
                    path: "/root/ro.txt".into(),
                    message: String::new(),
                },
            );
        let err = write_content(&fs, Path::new("/root/ro.txt"), "new")
            .await
            .expect_err("error");
        assert!(matches!(err, FsError::PermissionDenied { .. }));
    }
}
