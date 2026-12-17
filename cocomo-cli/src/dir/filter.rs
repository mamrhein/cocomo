// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! CLI view of the shared filtering system.
//!
//! The name matching, the hidden-name rule and the status show-mask are
//! the library's [`FilterSet`]; this module only adapts the CLI flags to it
//! and adds the one rule the library cannot express, `--dirs-only`.

use cocomo_lib::{
    compare::{DirEntry, DirEntryStatus},
    filter::{DisplayFilters, FilterSet, NameFilter, OtherFilters, Pattern},
};

use crate::{cli::DirCompareArgs, error::CliError};

// ---------------------------------------------------------------------------
// Entry filtering
// ---------------------------------------------------------------------------

/// Entry filters compiled once per run and applied to every entry.
///
/// The patterns go through the library's [`FilterSet`], so the CLI matches
/// names exactly like the other frontends and the patterns are compiled a
/// single time instead of once per entry. Patterns that fail to compile are
/// reported by [`EntryFilter::from_args`] as a usage error rather than
/// silently dropping the filter, which would present an unfiltered
/// comparison as the result the user asked for.
#[derive(Debug)]
pub(super) struct EntryFilter {
    /// Name and hidden rules, without any status mask; used by tree mode,
    /// which decides on the status only for non-directory entries.
    by_name: FilterSet,
    /// Name and hidden rules combined with the status show-mask.
    by_status: FilterSet,
    /// `--dirs-only`. Kept here because the library filters by name and has
    /// no view on the per-side entry info a comparison carries.
    dirs_only: bool,
}

impl EntryFilter {
    /// Compile the filters implied by `args`, rejecting an uncompilable
    /// `--filter` pattern.
    pub(super) fn from_args(args: &DirCompareArgs) -> Result<Self, CliError> {
        let mut name_filters = Vec::new();
        if let Some(pattern) = &args.filter {
            name_filters
                .push(NameFilter::Include(Pattern::Glob(pattern.clone())));
        }
        let other = OtherFilters {
            ignore_hidden: args.excl_hidden,
            ..Default::default()
        };

        let by_name = FilterSet::new(
            &name_filters,
            other.clone(),
            DisplayFilters::all(),
        );
        let by_status = FilterSet::new(
            &name_filters,
            other,
            DisplayFilters {
                show_statuses: show_mask(args),
                ..Default::default()
            },
        );

        let errors = by_status.compilation_errors();
        if !errors.is_empty() {
            return Err(CliError::Usage(format!(
                "invalid --filter pattern: {}",
                errors.join("; ")
            )));
        }

        Ok(Self {
            by_name,
            by_status,
            dirs_only: args.dirs_only,
        })
    }

    /// Check whether an entry should be shown in CSV or JSON output.
    /// Applies the name/type and status filters.
    pub(super) fn should_show_entry(&self, entry: &DirEntry) -> bool {
        self.passes_name_filter(entry)
            && self.by_status.passes(&entry.name, &entry.status)
    }

    /// Check whether an entry should be shown in tree mode.
    ///
    /// The name/type filter applies to all entries (so hidden or
    /// non-matching directories are excluded entirely). Directories are
    /// always shown as structural nodes unless filtered by name/type,
    /// preserving the tree skeleton when status filters like
    /// `--show-different` are active.
    pub(super) fn should_show_in_tree(&self, entry: &DirEntry) -> bool {
        self.passes_name_filter(entry)
            && (is_dir_entry(entry)
                || self.by_status.passes(&entry.name, &entry.status))
    }

    /// Check whether an entry passes the name/type filters:
    /// `--excl-hidden`, `--dirs-only`, and `--filter`.
    fn passes_name_filter(&self, entry: &DirEntry) -> bool {
        (!self.dirs_only || is_dir_entry(entry))
            && self.by_name.passes(&entry.name, &entry.status)
    }
}

/// The CLI flags together with the filters compiled from them.
///
/// Rendering and counting take this instead of the bare arguments, so that
/// nothing can filter entries with a filter set that was never validated.
pub(super) struct ViewOptions<'a> {
    /// The parsed `dir compare` flags.
    pub(super) args: &'a DirCompareArgs,
    /// The entry filters compiled from those flags.
    pub(super) filter: EntryFilter,
}

impl<'a> ViewOptions<'a> {
    /// Compile the filters implied by `args`, rejecting an uncompilable
    /// `--filter` pattern.
    pub(super) fn from_args(
        args: &'a DirCompareArgs,
    ) -> Result<Self, CliError> {
        Ok(Self {
            args,
            filter: EntryFilter::from_args(args)?,
        })
    }
}

/// Return the status show-mask derived from the `--show-different` and
/// `--show-orphans` flags. The mask is the set of status bits to show;
/// when neither flag is set, every status is shown.
fn show_mask(args: &DirCompareArgs) -> DirEntryStatus {
    let mut mask = DirEntryStatus::empty();
    if args.show_different {
        mask |= DirEntryStatus::DIFFERENT;
    }
    if args.show_orphans {
        mask |= DirEntryStatus::ORPHAN;
    }
    if mask.is_empty() {
        DirEntryStatus::all()
    } else {
        mask
    }
}

/// Return `true` when the entry is a directory on any side.
pub(super) fn is_dir_entry(entry: &DirEntry) -> bool {
    entry.left.as_ref().map(|l| l.is_dir).unwrap_or(false)
        || entry.right.as_ref().map(|r| r.is_dir).unwrap_or(false)
        || entry.center.as_ref().map(|c| c.is_dir).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use cocomo_lib::compare::{DirEntry, DirEntryStatus, EntryInfo};

    use super::{
        super::test_helpers::{
            make_dir_entry, make_hidden_file_entry, make_test_comparison,
        },
        EntryFilter, is_dir_entry, show_mask,
    };
    use crate::cli::DirCompareArgs;

    /// Build a `DirCompareArgs` with all flags set to their defaults, suitable
    /// for unit tests that need an args instance.
    fn test_args() -> DirCompareArgs {
        DirCompareArgs::test_defaults()
    }

    /// Compile the filters of `args`; a pattern error fails the test.
    fn test_filter(args: &DirCompareArgs) -> EntryFilter {
        EntryFilter::from_args(args).unwrap()
    }

    /// Look up a fixture entry by name.
    fn entry_named<'a>(comp: &'a [DirEntry], name: &str) -> &'a DirEntry {
        comp.iter().find(|e| e.name == name).unwrap()
    }

    #[test]
    fn is_dir_entry_detects_files_as_non_dirs() {
        let comp = make_test_comparison();
        for entry in &comp.entries {
            assert!(!is_dir_entry(entry));
        }
    }

    #[test]
    fn is_dir_entry_detects_directory_on_left_only() {
        let dir_info = EntryInfo {
            name: "mydir".to_string(),
            path: "mydir".to_string(),
            size: 4096,
            modified: "2024-03-15 14:30".to_string(),
            is_dir: true,
            is_symlink: false,
            hash: None,
        };
        let entry = DirEntry {
            name: "mydir".to_string(),
            status: DirEntryStatus::LeftOrphan,
            left: Some(dir_info),
            right: None,
            center: None,
            sub_entries: None,
            name_conflict: false,
        };
        assert!(is_dir_entry(&entry));
    }

    #[test]
    fn excl_hidden_excludes_dotfiles() {
        let entry = make_hidden_file_entry();
        let mut args = test_args();
        args.excl_hidden = true;
        assert!(!test_filter(&args).should_show_entry(&entry));
    }

    #[test]
    fn excl_hidden_keeps_visible_files() {
        let comp = make_test_comparison();
        let entry = &comp.entries[0]; // "same.txt"
        let mut args = test_args();
        args.excl_hidden = true;
        assert!(test_filter(&args).should_show_entry(entry));
    }

    #[test]
    fn dirs_only_filters_files() {
        let comp = make_test_comparison();
        let entry = &comp.entries[0]; // "same.txt" — a file
        let mut args = test_args();
        args.dirs_only = true;
        assert!(!test_filter(&args).should_show_entry(entry));
    }

    #[test]
    fn dirs_only_keeps_directories() {
        let entry = make_dir_entry();
        let mut args = test_args();
        args.dirs_only = true;
        assert!(test_filter(&args).should_show_entry(&entry));
    }

    #[test]
    fn filter_glob_matches_txt() {
        let comp = make_test_comparison();
        let entry = &comp.entries[0]; // "same.txt"
        let mut args = test_args();
        args.filter = Some("*.txt".to_string());
        assert!(test_filter(&args).should_show_entry(entry));
    }

    #[test]
    fn filter_glob_excludes_unmatched() {
        let comp = make_test_comparison();
        let entry = &comp.entries[0]; // "same.txt"
        let mut args = test_args();
        args.filter = Some("*.log".to_string());
        assert!(!test_filter(&args).should_show_entry(entry));
    }

    #[test]
    fn invalid_filter_glob_is_a_usage_error() {
        let mut args = test_args();
        args.filter = Some("*.txt[".to_string());
        let err = EntryFilter::from_args(&args).unwrap_err();
        assert!(
            err.to_string().contains("--filter"),
            "expected the offending flag in: {err}"
        );
    }

    #[test]
    fn should_show_in_tree_preserves_dirs_with_show_different() {
        let dir_entry = make_dir_entry();
        let mut args = test_args();
        args.show_different = true;
        // A directory with LeftOrphan status should be shown in tree mode
        // even though LeftOrphan is not a difference status.
        assert!(test_filter(&args).should_show_in_tree(&dir_entry));
    }

    #[test]
    fn status_filter_without_flags_shows_every_status() {
        let comp = make_test_comparison();
        let args = test_args();
        assert_eq!(show_mask(&args), DirEntryStatus::all());
        let filter = test_filter(&args);
        for entry in &comp.entries {
            assert!(filter.should_show_entry(entry), "{}", entry.name);
        }
    }

    #[test]
    fn status_filter_show_different_keeps_only_differences() {
        let comp = make_test_comparison();
        let mut args = test_args();
        args.show_different = true;
        let comp_entries = comp.entries.as_slice();
        let filter = test_filter(&args);
        assert!(
            filter.should_show_entry(entry_named(comp_entries, "diff.txt"))
        );
        assert!(
            !filter.should_show_entry(entry_named(comp_entries, "same.txt"))
        );
        assert!(
            !filter
                .should_show_entry(entry_named(comp_entries, "only_left.txt"))
        );
        assert!(
            !filter.should_show_entry(entry_named(
                comp_entries,
                "only_right.txt"
            ))
        );
    }

    #[test]
    fn status_filter_show_orphans_keeps_only_orphans() {
        let comp = make_test_comparison();
        let mut args = test_args();
        args.show_orphans = true;
        let comp_entries = comp.entries.as_slice();
        let filter = test_filter(&args);
        assert!(
            filter
                .should_show_entry(entry_named(comp_entries, "only_left.txt"))
        );
        assert!(
            filter.should_show_entry(entry_named(
                comp_entries,
                "only_right.txt"
            ))
        );
        assert!(
            !filter.should_show_entry(entry_named(comp_entries, "same.txt"))
        );
        assert!(
            !filter.should_show_entry(entry_named(comp_entries, "diff.txt"))
        );
    }

    #[test]
    fn status_filter_both_flags_show_differences_and_orphans() {
        // With both flags the mask is the union of the DIFFERENT and
        // ORPHAN bits; equal entries stay hidden.
        let comp = make_test_comparison();
        let mut args = test_args();
        args.show_different = true;
        args.show_orphans = true;
        assert_eq!(
            show_mask(&args),
            DirEntryStatus::DIFFERENT | DirEntryStatus::ORPHAN
        );
        let comp_entries = comp.entries.as_slice();
        let filter = test_filter(&args);
        assert!(
            filter.should_show_entry(entry_named(comp_entries, "diff.txt"))
        );
        assert!(
            filter
                .should_show_entry(entry_named(comp_entries, "only_left.txt"))
        );
        assert!(
            !filter.should_show_entry(entry_named(comp_entries, "same.txt"))
        );
    }

    #[test]
    fn status_filter_matches_aggregated_dir_bitmaps() {
        // A dir whose aggregated bitmap mixes an equal base with an
        // orphan child survives the orphan filter.
        let dir_entry = DirEntry {
            name: "sub".to_string(),
            status: DirEntryStatus::Equal | DirEntryStatus::LeftOrphan,
            left: Some(EntryInfo {
                name: "sub".to_string(),
                path: "sub".to_string(),
                size: 4096,
                modified: "2024-03-15 14:30".to_string(),
                is_dir: true,
                is_symlink: false,
                hash: None,
            }),
            right: Some(EntryInfo {
                name: "sub".to_string(),
                path: "sub".to_string(),
                size: 4096,
                modified: "2024-03-15 14:30".to_string(),
                is_dir: true,
                is_symlink: false,
                hash: None,
            }),
            center: None,
            sub_entries: None,
            name_conflict: false,
        };
        let mut args = test_args();
        args.show_orphans = true;
        assert!(test_filter(&args).should_show_entry(&dir_entry));
        args.show_orphans = false;
        args.show_different = true;
        assert!(!test_filter(&args).should_show_entry(&dir_entry));
    }

    #[test]
    fn should_show_in_tree_excludes_hidden_dirs() {
        let hidden_dir = DirEntry {
            name: ".git".to_string(),
            status: DirEntryStatus::LeftOrphan,
            left: Some(EntryInfo {
                name: ".git".to_string(),
                path: ".git".to_string(),
                size: 4096,
                modified: "2024-03-15 14:30".to_string(),
                is_dir: true,
                is_symlink: false,
                hash: None,
            }),
            right: None,
            center: None,
            sub_entries: None,
            name_conflict: false,
        };
        let mut args = test_args();
        args.excl_hidden = true;
        assert!(!test_filter(&args).should_show_in_tree(&hidden_dir));
    }
}
