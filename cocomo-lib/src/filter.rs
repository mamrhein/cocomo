// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Filtering system for directory comparison results.
//!
//! Provides name-based filters (include/exclude patterns), display filters
//! for controlling what statuses are visible, and content-based filters.

use std::ops::Range;

use chrono::{DateTime, Utc};
use globset::{self, Glob, GlobSet, GlobSetBuilder};
use regex::Regex;

use crate::compare::{DirEntry, DirEntryStatus};

/// Maximum allowed length for a name-matching pattern string.
const MAX_NAME_PATTERN_LEN: usize = 1024;

/// Maximum allowed length for a content-matching regex pattern string.
const MAX_CONTENT_PATTERN_LEN: usize = 4096;

/// A pattern used for name-based filtering.
#[derive(Clone, Debug)]
pub enum Pattern {
    /// Glob pattern (e.g., `*.txt`, `**/src/**`).
    Glob(String),
    /// Full regular expression.
    Regex(String),
    /// Exact name match.
    Name(String),
}

impl Pattern {
    /// Get the display string for this pattern.
    pub fn display(&self) -> &str {
        match self {
            Pattern::Glob(s) => s,
            Pattern::Regex(s) => s,
            Pattern::Name(s) => s,
        }
    }
}

/// Whether a name filter includes or excludes matching entries.
#[derive(Clone, Debug)]
pub enum NameFilter {
    /// Show only entries matching the pattern.
    Include(Pattern),
    /// Hide entries matching the pattern.
    Exclude(Pattern),
}

/// Type-based file filter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FileTypeFilter {
    /// Show everything.
    #[default]
    All,
    /// Files only.
    Files,
    /// Directories only.
    Dirs,
    /// Symbolic links only.
    Symlinks,
}

/// Additional filter criteria beyond name matching.
#[derive(Clone, Debug, Default)]
pub struct OtherFilters {
    /// Filter by file size range (bytes).
    pub size_range: Option<Range<u64>>,
    /// Filter by modification date range.
    pub date_range: Option<Range<DateTime<Utc>>>,
    /// Filter by file type.
    pub file_type: FileTypeFilter,
    /// Show only entries with these statuses.
    pub status: Vec<DirEntryStatus>,
    /// Content-based regex filter (matches file content).
    pub regular_expression: Option<String>,
    /// Ignore hidden files (names starting with `.`).
    pub ignore_hidden: bool,
    /// Ignore system files.
    pub ignore_system: bool,
}

impl OtherFilters {
    /// Returns `true` when at least one criterion is set, i.e. the filter
    /// would exclude some entry.
    pub fn has_criteria(&self) -> bool {
        self.size_range.is_some()
            || self.date_range.is_some()
            || self.file_type != FileTypeFilter::All
            || !self.status.is_empty()
            || self.regular_expression.is_some()
            || self.ignore_hidden
            || self.ignore_system
    }
}

/// Display filters that toggle visibility without affecting comparison
/// results.
#[derive(Clone, Debug)]
pub struct DisplayFilters {
    /// The set of status bits to show. An entry is visible when its
    /// status bitmap intersects this mask.
    pub show_statuses: DirEntryStatus,
    /// Show hidden (dot-prefixed) entries.
    pub show_hidden: bool,
    /// Show ignored lines in text diff (suppress content filters).
    pub suppress_content_filters: bool,
}

/// Show everything: every status bit and hidden entries.
impl Default for DisplayFilters {
    fn default() -> Self {
        Self {
            show_statuses: DirEntryStatus::all(),
            show_hidden: true,
            suppress_content_filters: false,
        }
    }
}

impl DisplayFilters {
    /// Create default display filters that show all items.
    pub fn all() -> Self {
        Self::default()
    }

    /// Create display filters that hide identical entries.
    pub fn differences_only() -> Self {
        Self {
            show_statuses: DirEntryStatus::all() ^ DirEntryStatus::EQUAL,
            show_hidden: true,
            suppress_content_filters: false,
        }
    }

    /// Return `true` if an entry with the given status should be visible.
    ///
    /// The show mask denotes the set of statuses to show; an entry is
    /// excluded when it carries no status bit the filter wants to see.
    /// For directory entries this acts on the aggregated bitmap, so a dir
    /// survives a "show different only" filter exactly when its subtree
    /// contains differences.
    pub fn should_show(&self, status: &DirEntryStatus) -> bool {
        !status.intersection(self.show_statuses).is_empty()
    }
}

/// Return `true` if `name` is a known operating-system metadata entry.
///
/// This is the normative rule behind [`OtherFilters::ignore_system`]:
/// the exact names `.DS_Store`, `Thumbs.db`, `desktop.ini`, `.Trashes`,
/// and `.Spotlight-V100`, plus the `._*` AppleDouble resource-fork
/// prefix. Matching is exact (case-sensitive), so regular names that
/// merely look similar survive the filter.
pub fn is_system_name(name: &str) -> bool {
    matches!(
        name,
        ".DS_Store"
            | "Thumbs.db"
            | "desktop.ini"
            | ".Trashes"
            | ".Spotlight-V100"
    ) || name.starts_with("._")
}

/// Compiled filter state that can be efficiently applied to entries.
#[derive(Clone, Debug)]
pub struct FilterSet {
    /// Compiled include glob set. `None` means no include filter.
    include_set: Option<GlobSet>,
    /// Compiled exclude glob set. `None` means no exclude filter.
    exclude_set: Option<GlobSet>,
    /// Compiled include regex patterns.
    include_regexes: Vec<Regex>,
    /// Compiled exclude regex patterns.
    exclude_regexes: Vec<Regex>,
    /// Whether an include filter was requested (even if all patterns
    /// failed to compile).
    has_include: bool,
    /// Whether an exclude filter was requested (even if all patterns
    /// failed to compile).
    has_exclude: bool,
    /// Compiled content regex.
    content_regex: Option<Regex>,
    /// Other filters.
    other: OtherFilters,
    /// Display filters.
    display: DisplayFilters,
    /// Errors encountered during pattern compilation. Non-empty when at
    /// least one pattern could not be compiled; callers should inspect
    /// this to detect misconfigurations.
    compilation_errors: Vec<String>,
}

impl FilterSet {
    /// Create a new filter set from the given filter definitions.
    ///
    /// Patterns that fail to compile are recorded in the
    /// [`compilation_errors`](Self::compilation_errors) field rather than
    /// aborting the entire filter set, so that valid patterns still take
    /// effect.
    pub fn new(
        name_filters: &[NameFilter],
        other: OtherFilters,
        display: DisplayFilters,
    ) -> Self {
        let mut include_builder = GlobSetBuilder::new();
        let mut exclude_builder = GlobSetBuilder::new();
        let mut include_regexes = Vec::new();
        let mut exclude_regexes = Vec::new();
        let mut has_include = false;
        let mut has_exclude = false;
        let mut compilation_errors = Vec::new();

        for filter in name_filters {
            match filter {
                NameFilter::Include(pattern) => {
                    has_include = true;
                    Self::add_pattern(
                        pattern,
                        &mut include_builder,
                        &mut include_regexes,
                        &mut compilation_errors,
                    );
                }
                NameFilter::Exclude(pattern) => {
                    has_exclude = true;
                    Self::add_pattern(
                        pattern,
                        &mut exclude_builder,
                        &mut exclude_regexes,
                        &mut compilation_errors,
                    );
                }
            }
        }

        let include_set = if has_include {
            Some(include_builder.build().unwrap_or_default())
        } else {
            None
        };

        let exclude_set = if has_exclude {
            Some(exclude_builder.build().unwrap_or_default())
        } else {
            None
        };

        let content_regex = match other.regular_expression.as_ref() {
            Some(r) => {
                // Reject overly long patterns to prevent compilation DoS.
                if r.len() > MAX_CONTENT_PATTERN_LEN {
                    compilation_errors.push(format!(
                        "content regex too long ({} chars, max {})",
                        r.len(),
                        MAX_CONTENT_PATTERN_LEN
                    ));
                    None
                } else {
                    match Regex::new(r) {
                        Ok(re) => Some(re),
                        Err(e) => {
                            compilation_errors.push(format!(
                                "invalid content regex {:?}: {e}",
                                r
                            ));
                            None
                        }
                    }
                }
            }
            None => None,
        };

        Self {
            include_set,
            exclude_set,
            include_regexes,
            exclude_regexes,
            has_include,
            has_exclude,
            content_regex,
            other,
            display,
            compilation_errors,
        }
    }

    /// Try to compile a pattern into either a glob or a regex.
    ///
    /// `Pattern::Regex` is compiled as an actual [`Regex`] rather than being
    /// mangled into a glob. `Pattern::Glob` and `Pattern::Name` are compiled
    /// as globs. Compilation failures are recorded in `errors`.
    fn add_pattern(
        pattern: &Pattern,
        glob_builder: &mut GlobSetBuilder,
        regexes: &mut Vec<Regex>,
        errors: &mut Vec<String>,
    ) {
        match pattern {
            Pattern::Glob(g) => {
                // Reject overly long patterns to prevent compilation DoS.
                if g.len() > MAX_NAME_PATTERN_LEN {
                    errors.push(format!(
                        "glob pattern too long ({} chars, max {}): {:?}",
                        g.len(),
                        MAX_NAME_PATTERN_LEN,
                        &g[..g.len().min(80)]
                    ));
                    return;
                }
                if let Err(e) = Glob::new(g) {
                    errors.push(format!("invalid glob pattern {:?}: {e}", g));
                } else {
                    glob_builder.add(Glob::new(g).unwrap());
                }
            }
            Pattern::Regex(r) => {
                // Reject overly long patterns to prevent compilation DoS.
                if r.len() > MAX_NAME_PATTERN_LEN {
                    errors.push(format!(
                        "regex pattern too long ({} chars, max {}): {:?}",
                        r.len(),
                        MAX_NAME_PATTERN_LEN,
                        &r[..r.len().min(80)]
                    ));
                    return;
                }
                // Compile the regex directly; do not convert to a glob
                // because that would change the matching semantics.
                match Regex::new(r) {
                    Ok(re) => regexes.push(re),
                    Err(e) => {
                        errors.push(format!(
                            "invalid regex pattern {:?}: {e}",
                            r
                        ));
                    }
                }
            }
            Pattern::Name(n) => {
                // Reject overly long patterns to prevent compilation DoS.
                if n.len() > MAX_NAME_PATTERN_LEN {
                    errors.push(format!(
                        "name pattern too long ({} chars, max {}): {:?}",
                        n.len(),
                        MAX_NAME_PATTERN_LEN,
                        &n[..n.len().min(80)]
                    ));
                    return;
                }
                // Escape glob metacharacters so the pattern matches the
                // name literally instead of interpreting `*?[ ]{ }`.
                let escaped = globset::escape(n);
                match Glob::new(&escaped) {
                    Ok(g) => {
                        glob_builder.add(g);
                    }
                    Err(e) => {
                        errors.push(format!(
                            "invalid name pattern {:?}: {e}",
                            n
                        ));
                    }
                }
            }
        }
    }

    /// Return `true` if the entry passes all non-content filters.
    ///
    /// This checks display filters, name filters, and other metadata
    /// filters. Content-based filtering requires file I/O and is
    /// handled separately via [`Self::passes_content`].
    pub fn passes(&self, name: &str, status: &DirEntryStatus) -> bool {
        // Display filter check.
        if !self.display.should_show(status) {
            return false;
        }

        // Hidden file check.
        if self.other.ignore_hidden && name.starts_with('.') {
            return false;
        }

        // Include filter: entry must match at least one include glob
        // or include regex when an include filter is active.
        if self.has_include {
            let glob_match =
                matches!(&self.include_set, Some(s) if s.is_match(name));
            let regex_match =
                self.include_regexes.iter().any(|r| r.is_match(name));
            if !(glob_match || regex_match) {
                return false;
            }
        }

        // Exclude filter: entry must not match any exclude glob
        // or exclude regex when an exclude filter is active.
        if self.has_exclude {
            let glob_match =
                matches!(&self.exclude_set, Some(s) if s.is_match(name));
            let regex_match =
                self.exclude_regexes.iter().any(|r| r.is_match(name));
            if glob_match || regex_match {
                return false;
            }
        }

        true
    }

    /// Return `true` if a comparison entry passes the name, display,
    /// and metadata filters.
    ///
    /// Extends [`passes`](Self::passes) (name rules, hidden names, and
    /// the display status mask) with the display filters' hidden-entry
    /// toggle and the metadata criteria of [`OtherFilters`]:
    /// `ignore_system`, `size_range`, `date_range`, and `file_type`.
    /// Size and modification date prefer the left side and fall back to
    /// the right, mirroring the frontends' column-sort fallback; an
    /// entry absent on both sides has no size or date to test and fails
    /// a size or date filter. Content filtering stays separate via
    /// [`passes_content`](Self::passes_content) because it needs file
    /// I/O.
    pub fn passes_entry(&self, entry: &DirEntry) -> bool {
        if !self.passes(&entry.name, &entry.status) {
            return false;
        }
        if !self.display.show_hidden && entry.name.starts_with('.') {
            return false;
        }
        if self.other.ignore_system && is_system_name(&entry.name) {
            return false;
        }
        let side = entry.left.as_ref().or(entry.right.as_ref());
        if let Some(range) = &self.other.size_range {
            match side {
                Some(info) if range.contains(&info.size) => {}
                _ => return false,
            }
        }
        if let Some(range) = &self.other.date_range {
            // `EntryInfo::modified` is an RFC 3339 string; an entry
            // without a parsable timestamp cannot satisfy the filter.
            let modified = side
                .and_then(|info| {
                    DateTime::parse_from_rfc3339(&info.modified).ok()
                })
                .map(|ts| ts.with_timezone(&Utc));
            match modified {
                Some(ts) if range.contains(&ts) => {}
                _ => return false,
            }
        }
        if self.other.file_type != FileTypeFilter::All {
            // The type comes from any existing side; an entry absent on
            // both sides cannot satisfy a narrowing type filter.
            let matches =
                side.is_some_and(|info| match self.other.file_type {
                    FileTypeFilter::Files => !info.is_dir && !info.is_symlink,
                    FileTypeFilter::Dirs => info.is_dir,
                    FileTypeFilter::Symlinks => info.is_symlink,
                    FileTypeFilter::All => true,
                });
            if !matches {
                return false;
            }
        }
        true
    }

    /// Return `true` if a content regex filter is configured.
    ///
    /// Callers that apply the criteria in two steps — cheap entry checks
    /// via [`passes_entry`](Self::passes_entry) and the content check
    /// only after reading the file — use this to tell whether the
    /// content rule is part of the filter at all.
    pub fn has_content_filter(&self) -> bool {
        self.content_regex.is_some()
    }

    /// Return `true` if the given file content passes the content
    /// regex filter.
    ///
    /// Returns `true` by default when no content regex is configured.
    pub fn passes_content(&self, content: &str) -> bool {
        if let Some(ref re) = self.content_regex {
            re.is_match(content)
        } else {
            true
        }
    }

    /// Return the display filters.
    pub fn display(&self) -> &DisplayFilters {
        &self.display
    }

    /// Return the other filters.
    pub fn other(&self) -> &OtherFilters {
        &self.other
    }

    /// Return errors that occurred during pattern compilation.
    ///
    /// Non-empty when at least one pattern could not be compiled.
    /// Callers should surface these to users so that misconfigured
    /// filters are detected rather than silently ignored.
    pub fn compilation_errors(&self) -> &[String] {
        &self.compilation_errors
    }
}

/// Convenience: build a filter set with default display filters.
pub fn build_filter(
    name_filters: &[NameFilter],
    other: OtherFilters,
) -> FilterSet {
    FilterSet::new(name_filters, other, DisplayFilters::all())
}

/// Compile a quick pattern and filter rules into a name-only
/// [`FilterSet`].
///
/// Convenience for [`compile_filters`] with default other filters:
/// status and hidden-entry visibility stay with the caller's own display
/// filters.
pub fn compile_name_filters(
    pattern: &str,
    rules: &[String],
) -> Option<FilterSet> {
    compile_filters(pattern, rules, OtherFilters::default())
}

/// Compile a quick pattern and filter rules into a [`FilterSet`]
/// combined with the typed `other` criteria.
///
/// The quick pattern is a whitespace-separated list of tokens; each rule
/// entry carries exactly one token. The token grammar is:
///
/// - `re:<regex>` — full regular expression ([`Pattern::Regex`]),
/// - `name:<exact>` — exact name ([`Pattern::Name`]),
/// - any other token — case-sensitive glob ([`Pattern::Glob`]).
///
/// A token prefixed with `!` excludes matching names instead of
/// including them; the prefix is stripped first, so the grammar applies
/// to the remainder (`!re:foo` excludes via regex). Include tokens are
/// ORed, exclude tokens subtract from them. Tokens that carry no
/// pattern (`!`, `re:`, `name:`, empty rules) are skipped, and `None` is
/// returned when neither the pattern nor the rules carry a usable token
/// and `other` carries no criterion. The compiled set keeps all-display
/// filters: the status and hidden-entry toggles stay with the caller's
/// own display filters, applied before [`FilterSet::passes_entry`] like
/// everywhere else.
pub fn compile_filters(
    pattern: &str,
    rules: &[String],
    other: OtherFilters,
) -> Option<FilterSet> {
    let name_filters = parse_name_tokens(pattern, rules);
    if name_filters.is_empty() && !other.has_criteria() {
        return None;
    }
    Some(FilterSet::new(&name_filters, other, DisplayFilters::all()))
}

/// Split a quick pattern and filter rules into name filters according to
/// the token grammar of [`compile_filters`]. Patterns are kept raw;
/// compilation errors only surface when the [`FilterSet`] is built.
fn parse_name_tokens(pattern: &str, rules: &[String]) -> Vec<NameFilter> {
    let mut name_filters = Vec::new();
    let tokens = pattern
        .split_whitespace()
        .chain(rules.iter().map(String::as_str));
    for token in tokens {
        let (exclude, rest) = match token.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, token),
        };
        let pattern = match rest.strip_prefix("re:") {
            Some(expr) if !expr.is_empty() => {
                Some(Pattern::Regex(expr.to_string()))
            }
            Some(_) => None,
            None => match rest.strip_prefix("name:") {
                Some(name) if !name.is_empty() => {
                    Some(Pattern::Name(name.to_string()))
                }
                Some(_) => None,
                None if rest.is_empty() => None,
                None => Some(Pattern::Glob(rest.to_string())),
            },
        };
        match pattern {
            Some(pattern) if exclude => {
                name_filters.push(NameFilter::Exclude(pattern));
            }
            Some(pattern) => {
                name_filters.push(NameFilter::Include(pattern));
            }
            None => {}
        }
    }
    name_filters
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::EntryInfo;

    #[test]
    fn display_filters_show_all() {
        let df = DisplayFilters::all();
        assert!(df.show_hidden);
        assert!(df.should_show(&DirEntryStatus::Same));
        assert!(df.should_show(&DirEntryStatus::Equal));
        assert!(df.should_show(&DirEntryStatus::LeftNewer));
        assert!(df.should_show(&DirEntryStatus::RightNewer));
        assert!(df.should_show(&DirEntryStatus::LeftOrphan));
        assert!(df.should_show(&DirEntryStatus::RightOrphan));
        assert!(df.should_show(&DirEntryStatus::DIFFERENT));
        // An aggregated dir bitmap is visible through any of its bits.
        assert!(df.should_show(
            &(DirEntryStatus::Equal | DirEntryStatus::LeftNewer)
        ));
    }

    #[test]
    fn display_filters_differences_only() {
        let df = DisplayFilters::differences_only();
        assert!(df.show_hidden);
        assert!(!df.should_show(&DirEntryStatus::Same));
        assert!(!df.should_show(&DirEntryStatus::Equal));
        assert!(df.should_show(&DirEntryStatus::LeftNewer));
        assert!(df.should_show(&DirEntryStatus::RightNewer));
        assert!(df.should_show(&DirEntryStatus::DIFFERENT));
        assert!(df.should_show(&DirEntryStatus::LeftOrphan));
        assert!(df.should_show(&DirEntryStatus::RightOrphan));
        // A dir aggregating `Equal` plus a difference bit survives the
        // filter because its bitmap intersects the show mask.
        assert!(df.should_show(
            &(DirEntryStatus::Equal | DirEntryStatus::LeftNewer)
        ));
        assert!(!df.should_show(&DirEntryStatus::EQUAL));
    }

    #[test]
    fn name_filter_include() {
        let filters = vec![NameFilter::Include(Pattern::Glob("*.rs".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes("main.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("main.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn name_filter_exclude() {
        let filters = vec![NameFilter::Exclude(Pattern::Glob("*.log".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes("main.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("debug.log", &DirEntryStatus::Same));
    }

    #[test]
    fn ignore_hidden_files() {
        let other = OtherFilters {
            ignore_hidden: true,
            ..Default::default()
        };
        let fs = FilterSet::new(&[], other, DisplayFilters::all());

        assert!(fs.passes("visible.txt", &DirEntryStatus::Same));
        assert!(!fs.passes(".hidden", &DirEntryStatus::Same));
        assert!(!fs.passes(".gitignore", &DirEntryStatus::Same));
    }

    #[test]
    fn exact_name_filter() {
        let filters =
            vec![NameFilter::Include(Pattern::Name("Cargo.toml".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes("Cargo.toml", &DirEntryStatus::Same));
        assert!(!fs.passes("Cargo.lock", &DirEntryStatus::Same));
    }

    #[test]
    fn display_filter_hides_same() {
        let display = DisplayFilters::differences_only();
        let fs = FilterSet::new(&[], OtherFilters::default(), display);

        assert!(!fs.passes("same.txt", &DirEntryStatus::Equal));
        assert!(fs.passes("diff.txt", &DirEntryStatus::LeftNewer));
    }

    #[test]
    fn content_regex_filter() {
        let other = OtherFilters {
            regular_expression: Some("TODO".into()),
            ..Default::default()
        };
        let fs = FilterSet::new(&[], other, DisplayFilters::all());

        assert!(fs.passes_content("fix this TODO item"));
        assert!(!fs.passes_content("this is fine"));
    }

    #[test]
    fn content_regex_none_passes_all() {
        let fs = FilterSet::new(
            &[],
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes_content("anything goes"));
    }

    #[test]
    fn regex_include_filter() {
        let filters =
            vec![NameFilter::Include(Pattern::Regex(r"^.*\.rs$".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes("main.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("main.txt", &DirEntryStatus::Same));
        assert!(fs.compilation_errors().is_empty());
    }

    #[test]
    fn regex_exclude_filter() {
        let filters =
            vec![NameFilter::Exclude(Pattern::Regex(r"^\..*".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes("visible.txt", &DirEntryStatus::Same));
        assert!(!fs.passes(".hidden", &DirEntryStatus::Same));
        assert!(fs.compilation_errors().is_empty());
    }

    #[test]
    fn mixed_glob_and_regex_filters() {
        let filters = vec![
            NameFilter::Include(Pattern::Glob("*.rs".into())),
            NameFilter::Include(Pattern::Regex(r"^config\..*$".into())),
        ];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes("main.rs", &DirEntryStatus::Same));
        assert!(fs.passes("config.yaml", &DirEntryStatus::Same));
        assert!(!fs.passes("data.csv", &DirEntryStatus::Same));
        assert!(fs.compilation_errors().is_empty());
    }

    #[test]
    fn invalid_regex_records_error() {
        let filters =
            vec![NameFilter::Include(Pattern::Regex(r"[invalid".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.compilation_errors()[0].contains("[invalid"));
        // With no valid patterns, all entries fail the include filter.
        assert!(!fs.passes("anything.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn invalid_glob_records_error() {
        let filters =
            vec![NameFilter::Include(Pattern::Glob(r"[[[bad".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.compilation_errors()[0].contains("[[[bad"));
    }

    #[test]
    fn valid_pattern_survives_invalid_glob() {
        // A valid regex should work even when a glob fails to compile.
        let filters = vec![
            NameFilter::Include(Pattern::Glob(r"[[[bad".into())),
            NameFilter::Include(Pattern::Regex(r"^ok\.txt$".into())),
        ];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.passes("ok.txt", &DirEntryStatus::Same));
        assert!(!fs.passes("bad.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn invalid_content_regex_records_error() {
        let other = OtherFilters {
            regular_expression: Some(r"[broken".into()),
            ..Default::default()
        };
        let fs = FilterSet::new(&[], other, DisplayFilters::all());

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.compilation_errors()[0].contains("content regex"));
        // With no valid content regex, all content passes.
        assert!(fs.passes_content("anything"));
    }

    #[test]
    fn glob_pattern_too_long_records_error() {
        let long_glob = "a".repeat(MAX_NAME_PATTERN_LEN + 1);
        let filters =
            vec![NameFilter::Include(Pattern::Glob(long_glob.clone()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.compilation_errors()[0].contains("glob pattern too long"));
        assert!(
            fs.compilation_errors()[0]
                .contains(&MAX_NAME_PATTERN_LEN.to_string())
        );
        // With no valid include patterns, nothing passes.
        assert!(!fs.passes("anything.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn regex_pattern_too_long_records_error() {
        let long_regex = "a".repeat(MAX_NAME_PATTERN_LEN + 1);
        let filters =
            vec![NameFilter::Include(Pattern::Regex(long_regex.clone()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.compilation_errors()[0].contains("regex pattern too long"));
        // With no valid include patterns, nothing passes.
        assert!(!fs.passes("anything.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn name_pattern_too_long_records_error() {
        let long_name = "a".repeat(MAX_NAME_PATTERN_LEN + 1);
        let filters =
            vec![NameFilter::Include(Pattern::Name(long_name.clone()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.compilation_errors()[0].contains("name pattern too long"));
        // With no valid include patterns, nothing passes.
        assert!(!fs.passes("anything.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn content_regex_too_long_records_error() {
        let long_regex = "a".repeat(MAX_CONTENT_PATTERN_LEN + 1);
        let other = OtherFilters {
            regular_expression: Some(long_regex),
            ..Default::default()
        };
        let fs = FilterSet::new(&[], other, DisplayFilters::all());

        assert_eq!(fs.compilation_errors().len(), 1);
        assert!(fs.compilation_errors()[0].contains("content regex too long"));
        // With no valid content regex, all content passes.
        assert!(fs.passes_content("anything"));
    }

    fn info(
        size: u64,
        modified: &str,
        is_dir: bool,
        is_symlink: bool,
    ) -> EntryInfo {
        EntryInfo {
            name: String::new(),
            path: String::new(),
            size,
            modified: modified.to_string(),
            is_dir,
            is_symlink,
            hash: None,
        }
    }

    fn entry(
        name: &str,
        left: Option<EntryInfo>,
        right: Option<EntryInfo>,
    ) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            status: DirEntryStatus::Same,
            left,
            right,
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    fn filter_set(other: OtherFilters) -> FilterSet {
        FilterSet::new(&[], other, DisplayFilters::all())
    }

    #[test]
    fn exact_name_escapes_glob_metacharacters() {
        let filters = vec![NameFilter::Include(Pattern::Name("a*b".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );

        assert!(fs.passes("a*b", &DirEntryStatus::Same));
        assert!(!fs.passes("axb", &DirEntryStatus::Same));
        assert!(!fs.passes("ab", &DirEntryStatus::Same));

        // Brackets and braces stay literal too.
        let filters =
            vec![NameFilter::Include(Pattern::Name("file[1].txt".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::all(),
        );
        assert!(fs.passes("file[1].txt", &DirEntryStatus::Same));
        assert!(!fs.passes("file1.txt", &DirEntryStatus::Same));
        assert!(fs.compilation_errors().is_empty());
    }

    #[test]
    fn is_system_name_recognizes_os_metadata() {
        assert!(is_system_name(".DS_Store"));
        assert!(is_system_name("Thumbs.db"));
        assert!(is_system_name("desktop.ini"));
        assert!(is_system_name(".Trashes"));
        assert!(is_system_name(".Spotlight-V100"));
        // AppleDouble resource forks carry the `._` prefix.
        assert!(is_system_name("._report.pdf"));
        assert!(is_system_name("._x"));
        // Look-alikes survive the filter.
        assert!(!is_system_name("DS_Store"));
        assert!(!is_system_name("thumbs.db"));
        assert!(!is_system_name("Desktop.ini"));
        assert!(!is_system_name("_x"));
        assert!(!is_system_name(".dotfile"));
    }

    #[test]
    fn passes_entry_applies_name_and_display_rules() {
        let filters = vec![NameFilter::Include(Pattern::Glob("*.rs".into()))];
        let fs = FilterSet::new(
            &filters,
            OtherFilters::default(),
            DisplayFilters::differences_only(),
        );

        let mut kept = entry("main.rs", None, None);
        kept.status = DirEntryStatus::LeftOrphan;
        assert!(fs.passes_entry(&kept));
        let mut rejected_name = entry("main.txt", None, None);
        rejected_name.status = DirEntryStatus::LeftOrphan;
        assert!(!fs.passes_entry(&rejected_name));
        // Equal entries fall to the display status mask.
        let mut equal = entry("same.rs", None, None);
        equal.status = DirEntryStatus::Equal;
        assert!(!fs.passes_entry(&equal));
    }

    #[test]
    fn passes_entry_hides_dot_names() {
        // The `ignore_hidden` other filter and the display toggle both
        // hide dot-prefixed names.
        let fs = filter_set(OtherFilters {
            ignore_hidden: true,
            ..Default::default()
        });
        assert!(!fs.passes_entry(&entry(".hidden", None, None)));
        assert!(fs.passes_entry(&entry("visible.txt", None, None)));

        let fs = FilterSet::new(
            &[],
            OtherFilters::default(),
            DisplayFilters {
                show_hidden: false,
                ..DisplayFilters::all()
            },
        );
        assert!(!fs.passes_entry(&entry(".hidden", None, None)));
        assert!(fs.passes_entry(&entry("visible.txt", None, None)));
    }

    #[test]
    fn passes_entry_ignore_system() {
        let fs = filter_set(OtherFilters {
            ignore_system: true,
            ..Default::default()
        });

        assert!(!fs.passes_entry(&entry(".DS_Store", None, None)));
        assert!(!fs.passes_entry(&entry("Thumbs.db", None, None)));
        assert!(!fs.passes_entry(&entry("._fork", None, None)));
        assert!(fs.passes_entry(&entry("notes.txt", None, None)));
    }

    #[test]
    fn passes_entry_size_prefers_left_falls_back_to_right() {
        let fs = filter_set(OtherFilters {
            size_range: Some(1024..2048),
            ..Default::default()
        });

        // Left size wins even when the right side would match.
        let both = entry(
            "a.bin",
            Some(info(10, "", false, false)),
            Some(info(1500, "", false, false)),
        );
        assert!(!fs.passes_entry(&both));
        let left_only =
            entry("b.bin", Some(info(1500, "", false, false)), None);
        assert!(fs.passes_entry(&left_only));
        // Without a left side the right size decides.
        let right_only =
            entry("c.bin", None, Some(info(1500, "", false, false)));
        assert!(fs.passes_entry(&right_only));
        let right_too_small =
            entry("d.bin", None, Some(info(10, "", false, false)));
        assert!(!fs.passes_entry(&right_too_small));
        // Missing on both sides there is no size to test.
        assert!(!fs.passes_entry(&entry("e.bin", None, None)));
    }

    #[test]
    fn passes_entry_date_range_parses_rfc3339() {
        let fs = filter_set(OtherFilters {
            date_range: Some(
                DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
                    .unwrap()
                    .with_timezone(&Utc)
                    ..DateTime::parse_from_rfc3339(
                        "2026-07-01T00:00:00+00:00",
                    )
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            ..Default::default()
        });

        let in_range = entry(
            "spring.txt",
            Some(info(0, "2026-03-01T12:00:00+00:00", false, false)),
            None,
        );
        assert!(fs.passes_entry(&in_range));
        // A right-side timestamp is used when there is no left side.
        let right_fallback = entry(
            "summer.txt",
            None,
            Some(info(0, "2026-05-01T12:00:00+02:00", false, false)),
        );
        assert!(fs.passes_entry(&right_fallback));
        let out_of_range = entry(
            "winter.txt",
            Some(info(0, "2025-12-31T23:59:59+00:00", false, false)),
            None,
        );
        assert!(!fs.passes_entry(&out_of_range));
        // Unparseable timestamps and entries missing on both sides fail.
        let malformed = entry(
            "broken.txt",
            Some(info(0, "not a date", false, false)),
            None,
        );
        assert!(!fs.passes_entry(&malformed));
        assert!(!fs.passes_entry(&entry("ghost.txt", None, None)));
    }

    #[test]
    fn passes_entry_file_type() {
        let file = entry("f.txt", Some(info(1, "", false, false)), None);
        let dir = entry("sub", Some(info(1, "", true, false)), None);
        let link = entry("l", Some(info(1, "", false, true)), None);

        let fs = filter_set(OtherFilters {
            file_type: FileTypeFilter::Files,
            ..Default::default()
        });
        assert!(fs.passes_entry(&file));
        assert!(!fs.passes_entry(&dir));
        assert!(!fs.passes_entry(&link));

        let fs = filter_set(OtherFilters {
            file_type: FileTypeFilter::Dirs,
            ..Default::default()
        });
        assert!(!fs.passes_entry(&file));
        assert!(fs.passes_entry(&dir));

        let fs = filter_set(OtherFilters {
            file_type: FileTypeFilter::Symlinks,
            ..Default::default()
        });
        assert!(!fs.passes_entry(&file));
        assert!(fs.passes_entry(&link));

        // `All` shows everything, including entries on one side only.
        let fs = filter_set(OtherFilters::default());
        assert!(fs.passes_entry(&file));
        assert!(fs.passes_entry(&dir));
        assert!(fs.passes_entry(&link));
        assert!(fs.passes_entry(&entry("ghost", None, None)));
    }

    #[test]
    fn compile_name_filters_bare_glob_is_case_sensitive() {
        let fs = compile_name_filters("foo*", &[]).unwrap();

        assert!(fs.passes("foo.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("FOO.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("bar.rs", &DirEntryStatus::Same));
    }

    #[test]
    fn compile_name_filters_exclude_token() {
        let fs = compile_name_filters("*.txt !delta*", &[]).unwrap();

        assert!(fs.passes("alpha.txt", &DirEntryStatus::Same));
        assert!(!fs.passes("delta.txt", &DirEntryStatus::Same));
        assert!(!fs.passes("delta.rs", &DirEntryStatus::Same));
    }

    #[test]
    fn compile_name_filters_regex_token() {
        let fs = compile_name_filters(r"re:^foo\d+$", &[]).unwrap();

        assert!(fs.passes("foo42", &DirEntryStatus::Same));
        assert!(!fs.passes("foo42.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("foo.rs", &DirEntryStatus::Same));
    }

    #[test]
    fn compile_name_filters_exact_name_token() {
        let fs = compile_name_filters("name:a*b", &[]).unwrap();

        assert!(fs.passes("a*b", &DirEntryStatus::Same));
        assert!(!fs.passes("axb", &DirEntryStatus::Same));
    }

    #[test]
    fn compile_name_filters_exclude_applies_to_prefixed_grammar() {
        let fs = compile_name_filters("* !re:^\\.", &[]).unwrap();

        assert!(fs.passes("visible.txt", &DirEntryStatus::Same));
        assert!(!fs.passes(".hidden", &DirEntryStatus::Same));
    }

    #[test]
    fn compile_name_filters_merges_rules_with_quick_pattern() {
        let rules = vec!["*.rs".to_string(), "!*vendor*".to_string()];
        let fs = compile_name_filters("src*", &rules).unwrap();

        assert!(fs.passes("src.rs", &DirEntryStatus::Same));
        // The `*.rs` rule joins the quick pattern's includes.
        assert!(fs.passes("test.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("src_vendor.rs", &DirEntryStatus::Same));
        assert!(!fs.passes("test.txt", &DirEntryStatus::Same));
    }

    #[test]
    fn compile_name_filters_returns_none_without_tokens() {
        assert!(compile_name_filters("", &[]).is_none());
        assert!(compile_name_filters("   ", &[]).is_none());
        // Tokens that carry no pattern are skipped.
        assert!(compile_name_filters("!", &[]).is_none());
        assert!(compile_name_filters("re:", &[]).is_none());
        assert!(compile_name_filters("name:", &[]).is_none());
        assert!(compile_name_filters("!", &["".to_string()]).is_none());
    }

    #[test]
    fn compile_filters_combines_tokens_with_other_criteria() {
        let other = OtherFilters {
            size_range: Some(10..20),
            ..Default::default()
        };
        let fs = compile_filters("*.txt !skip.txt", &[], other).unwrap();

        assert!(fs.passes_entry(&entry(
            "a.txt",
            Some(info(10, "2026-01-01T00:00:00Z", false, false)),
            None,
        )));
        // The name tokens still apply alongside the size criterion.
        assert!(!fs.passes_entry(&entry(
            "a.bin",
            Some(info(10, "2026-01-01T00:00:00Z", false, false)),
            None,
        )));
        assert!(!fs.passes_entry(&entry(
            "skip.txt",
            Some(info(10, "2026-01-01T00:00:00Z", false, false)),
            None,
        )));
        // The size range end stays exclusive.
        assert!(!fs.passes_entry(&entry(
            "a.txt",
            Some(info(20, "2026-01-01T00:00:00Z", false, false)),
            None,
        )));
    }

    #[test]
    fn compile_filters_keeps_errors_and_criteria_without_tokens() {
        // A broken token is a requested filter: Some with an error, so
        // callers can surface it instead of silently filtering nothing.
        let fs = compile_filters("re:(", &[], OtherFilters::default())
            .expect("broken token still compiles a set");
        assert!(!fs.compilation_errors().is_empty());
        // No name token but a criterion is still a filter.
        assert!(
            compile_filters(
                "",
                &[],
                OtherFilters {
                    ignore_system: true,
                    ..Default::default()
                },
            )
            .is_some()
        );
        assert!(compile_filters("", &[], OtherFilters::default()).is_none());
    }
}
