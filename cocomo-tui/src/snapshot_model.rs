// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Pure snapshot browser, listing, and comparison logic, independent of
//! ratatui.
//!
//! [`SNAPSHOT_EXTENSION`] is the extension the snapshot browser lists
//! (issue #170). [`SnapshotListing`] summarizes one loaded `.snap` file for
//! display, and [`sort_listings`] orders the browser's list newest first.
//! [`classify_entries`] compares a snapshot's entries against a live
//! capture and yields the change rows of the diff modal (issue #171).
//! Keeping it here makes it testable without the renderer and keeps the
//! modals and their tasks thin.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Local};
use cocomo_lib::{Snapshot, SnapshotEntry, SnapshotEntryStatus};

/// The extension of a snapshot file, as written by
/// [`cocomo_lib::SnapshotManager`].
pub const SNAPSHOT_EXTENSION: &str = "snap";

/// One `.snap` file in the snapshot directory, summarized for the browser.
///
/// A plain value: the listing task loads it from the snapshot file, the
/// browser renders it. `path` is the identity the browser selects on (the
/// UUID is unique but not user-facing, so it can't key a row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotListing {
    /// Where the snapshot lives on disk.
    pub path: std::path::PathBuf,
    /// The snapshot's UUID, rendered shortened in the row label.
    pub id: String,
    /// When the snapshot was taken, shown in local time in the row label.
    pub created_at: DateTime<Local>,
    /// The snapshot's provider label, e.g. `file` or `s3/prod`.
    pub provider: String,
    /// The captured root path, e.g. `/home/user/project`.
    pub root: String,
    /// The snapshot's labels, shown in the row hint.
    pub labels: Vec<String>,
    /// The number of entries the snapshot captured.
    pub entry_count: usize,
}

impl SnapshotListing {
    /// Summarize a loaded snapshot from the file it was read from.
    pub fn new(path: std::path::PathBuf, snapshot: &Snapshot) -> Self {
        Self {
            path,
            id: snapshot.id.to_string(),
            created_at: snapshot.created_at.with_timezone(&Local),
            provider: snapshot.provider_id.label(),
            root: snapshot.path.display().to_string(),
            labels: snapshot.labels.clone(),
            entry_count: snapshot.entry_count(),
        }
    }

    /// The browser row label: `YYYY-MM-DD HH:MM  [<short-id>]  root`. The
    /// timestamp leads so the newest-first order reads top-down, and the
    /// UUID is shortened to its first 8 hex digits — enough to tell two
    /// snapshots of the same root apart at a glance.
    pub fn row_label(&self) -> String {
        let digits: String = self.id.chars().filter(|c| *c != '-').collect();
        let short_id = &digits[..8.min(digits.len())];
        format!(
            "{}  [{short_id}]  {}",
            self.created_at.format("%Y-%m-%d %H:%M"),
            self.root
        )
    }

    /// The row's right-aligned hint: provider, entry count and labels.
    pub fn row_hint(&self) -> String {
        let mut hint =
            format!("{} \u{b7} {} items", self.provider, self.entry_count);
        for label in &self.labels {
            hint.push_str(", ");
            hint.push_str(label);
        }
        hint
    }
}

/// Sort the browser's list newest first; listings with equal timestamps keep
/// the order they arrived in (file-name order from the listing task).
pub fn sort_listings(listings: &mut [SnapshotListing]) {
    listings.sort_by_key(|listing| std::cmp::Reverse(listing.created_at));
}

// ---------------------------------------------------------------------------
// Snapshot comparison (issue #171)
// ---------------------------------------------------------------------------

/// Page size for [`SnapshotDiffView::move_page`] — the modal cannot know
/// the body height from the model, so paging uses a fixed step like a
/// plain pager.
pub const DIFF_PAGE_STEP: usize = 10;

/// One change row of a snapshot comparison.
///
/// A plain view model: the diff modal formats [`cocomo_lib::format_size`]
/// lazily per rendered window, so the classification stays free of
/// presentation. `path` is the root-relative entry path, shown as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotDiffRow {
    /// How the entry changed since the snapshot.
    pub status: SnapshotEntryStatus,
    /// Root-relative entry path, identical key on both sides.
    pub path: String,
    /// Size in the snapshot; `None` for an added entry.
    pub snapshot_size: Option<u64>,
    /// Size on the live filesystem; `None` for a deleted entry.
    pub live_size: Option<u64>,
}

/// How many entries changed in which way, including the unchanged ones the
/// row list omits (the footer shows them as a completeness cue).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotDiffCounts {
    /// Present on both sides with different size, mtime, or hash.
    pub modified: usize,
    /// Present only in the live capture.
    pub added: usize,
    /// Present only in the snapshot.
    pub deleted: usize,
    /// Present on both sides without a detectable change.
    pub unchanged: usize,
}

impl SnapshotDiffCounts {
    /// Whether the comparison found any change at all.
    pub fn has_changes(&self) -> bool {
        self.modified + self.added + self.deleted > 0
    }

    /// One-line summary for the modal footer: `2 modified · 1 added · …`.
    /// Unchanged entries are only listed when there are also changes, so a
    /// clean comparison reads as the empty string (the modal shows its
    /// "no changes" message instead).
    pub fn summary(&self) -> String {
        if !self.has_changes() {
            return String::new();
        }
        let mut parts = Vec::with_capacity(4);
        for (count, label) in [
            (self.modified, "modified"),
            (self.added, "added"),
            (self.deleted, "deleted"),
            (self.unchanged, "unchanged"),
        ] {
            if count > 0 {
                parts.push(format!("{count} {label}"));
            }
        }
        parts.join(" \u{b7} ")
    }
}

/// The outcome of comparing a snapshot against a live capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotDiff {
    /// The changed rows, sorted by path; unchanged entries are omitted.
    pub rows: Vec<SnapshotDiffRow>,
    /// How many entries fell into each class.
    pub counts: SnapshotDiffCounts,
}

/// Classify snapshot entries against a fresh capture of the same tree.
///
/// Mirrors the CLI's `snapshot compare` loop: an entry on both sides is
/// modified when size or mtime differ — plus hash when both sides carry
/// one — an entry only in the live capture was added, and one only in the
/// snapshot was deleted. Both captures key on the same root-relative
/// paths, so no normalization is needed. Unchanged entries never become
/// rows but are counted.
pub fn classify_entries(
    snapshot_entries: &[SnapshotEntry],
    live_entries: &[SnapshotEntry],
) -> SnapshotDiff {
    let snapshot_map: HashMap<&std::path::Path, &SnapshotEntry> =
        snapshot_entries
            .iter()
            .map(|e| (e.path.as_path(), e))
            .collect();
    let live_map: HashMap<&std::path::Path, &SnapshotEntry> =
        live_entries.iter().map(|e| (e.path.as_path(), e)).collect();
    let mut all_paths: BTreeSet<&std::path::Path> = BTreeSet::new();
    for entry in snapshot_entries {
        all_paths.insert(entry.path.as_path());
    }
    for entry in live_entries {
        all_paths.insert(entry.path.as_path());
    }

    let mut rows = Vec::new();
    let mut counts = SnapshotDiffCounts::default();
    for path in all_paths {
        let (snapshot_entry, live_entry) =
            (snapshot_map.get(path), live_map.get(path));
        let status = match (snapshot_entry, live_entry) {
            (Some(l), Some(r)) => {
                if is_modified(l, r) {
                    counts.modified += 1;
                    SnapshotEntryStatus::Modified
                } else {
                    counts.unchanged += 1;
                    continue;
                }
            }
            (None, Some(_)) => {
                counts.added += 1;
                SnapshotEntryStatus::Added
            }
            (Some(_), None) => {
                counts.deleted += 1;
                SnapshotEntryStatus::Deleted
            }
            // The path came from one of the two maps, so at least one
            // side has an entry.
            (None, None) => unreachable!(),
        };
        rows.push(SnapshotDiffRow {
            status,
            path: path.display().to_string(),
            snapshot_size: snapshot_entry.map(|e| e.size),
            live_size: live_entry.map(|e| e.size),
        });
    }
    SnapshotDiff { rows, counts }
}

/// Whether the live entry differs from its snapshot counterpart.
///
/// Size or mtime decide, exactly like the CLI comparison; when both sides
/// carry a content hash (files captured with hashing on), a hash
/// difference marks a change too, catching same-size same-mtime edits.
fn is_modified(snapshot: &SnapshotEntry, live: &SnapshotEntry) -> bool {
    snapshot.size != live.size
        || snapshot.modified != live.modified
        || (!snapshot.hash.is_empty()
            && !live.hash.is_empty()
            && snapshot.hash != live.hash)
}

/// The state behind the snapshot diff modal: the compared snapshot's
/// listing (header), the classification result (rows), and the row
/// selection. Owned by [`crate::state::AppState`]; mutated only through
/// controller functions. The rows live in an `Arc` so the modal's
/// per-frame clones stay cheap even for a large tree; only the selection
/// moves during navigation.
#[derive(Clone, Debug)]
pub struct SnapshotDiffView {
    /// The snapshot the live tree was compared against (header data).
    pub listing: SnapshotListing,
    /// The classification result.
    pub diff: std::sync::Arc<SnapshotDiff>,
    /// Selected change row (0 when the list is empty).
    pub selected: usize,
}

impl SnapshotDiffView {
    /// Wrap a classification result for display.
    pub fn new(listing: SnapshotListing, diff: SnapshotDiff) -> Self {
        Self {
            listing,
            diff: std::sync::Arc::new(diff),
            selected: 0,
        }
    }

    /// Number of change rows.
    pub fn row_count(&self) -> usize {
        self.diff.rows.len()
    }

    /// Move the selection by `delta` rows, clamped to the list. An empty
    /// list keeps the selection at 0.
    pub fn move_selection(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            self.selected = 0;
            return;
        }
        let current = isize::try_from(self.selected).unwrap_or(isize::MAX);
        let last = isize::try_from(count - 1).unwrap_or(isize::MAX);
        let moved = (current + delta).clamp(0, last);
        self.selected = usize::try_from(moved).unwrap_or(0);
    }

    /// Jump to the first row.
    pub fn select_first(&mut self) {
        self.selected = 0;
    }

    /// Jump to the last row.
    pub fn select_last(&mut self) {
        self.selected = self.row_count().saturating_sub(1);
    }

    /// Move the selection one page down (`forward`) or up, clamped.
    pub fn move_page(&mut self, forward: bool) {
        let step = isize::try_from(DIFF_PAGE_STEP).unwrap_or(isize::MAX);
        self.move_selection(if forward { step } else { -step });
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::{TimeZone, Utc};

    use super::*;

    fn listing(
        id: &str,
        minute_offset: i64,
        provider: &str,
        root: &str,
        entry_count: usize,
    ) -> SnapshotListing {
        SnapshotListing {
            path: PathBuf::from(format!("/tmp/{id}.snap")),
            id: id.to_string(),
            created_at: Local
                .with_ymd_and_hms(2026, 12, 27, 12, 0, 0)
                .unwrap()
                + chrono::Duration::minutes(minute_offset),
            provider: provider.to_string(),
            root: root.to_string(),
            labels: vec!["before-deploy".to_string()],
            entry_count,
        }
    }

    #[test]
    fn row_label_shows_local_time_short_id_and_root() {
        let entry = listing(
            "00000000-0000-4000-8000-000000000001",
            0,
            "file",
            "/srv/data",
            42,
        );
        let label = entry.row_label();
        assert!(label.contains("2026-12-27 12:00"), "{label}");
        assert!(label.contains("[00000000]"), "{label}");
        assert!(label.contains("/srv/data"), "{label}");
    }

    #[test]
    fn row_hint_shows_provider_entry_count_and_labels() {
        let entry = listing(
            "00000000-0000-4000-8000-000000000002",
            0,
            "s3/prod",
            "/x",
            7,
        );
        assert_eq!(entry.row_hint(), "s3/prod \u{b7} 7 items, before-deploy");
    }

    #[test]
    fn row_hint_omits_labels_when_there_are_none() {
        let mut entry = listing(
            "00000000-0000-4000-8000-000000000003",
            0,
            "file",
            "/x",
            0,
        );
        entry.labels.clear();
        assert_eq!(entry.row_hint(), "file \u{b7} 0 items");
    }

    #[test]
    fn sort_listings_puts_the_newest_first() {
        let older = listing(
            "00000000-0000-4000-8000-00000000000a",
            -10,
            "file",
            "/a",
            1,
        );
        let newer = listing(
            "00000000-0000-4000-8000-00000000000b",
            5,
            "file",
            "/b",
            2,
        );
        let mut entries = vec![older.clone(), newer.clone()];
        sort_listings(&mut entries);
        assert_eq!(&entries, &[newer, older]);
    }

    fn snapshot_entry(
        path: &str,
        size: u64,
        minute: i64,
        hash: &str,
    ) -> SnapshotEntry {
        SnapshotEntry::file(
            PathBuf::from(path),
            size,
            Utc.with_ymd_and_hms(2026, 12, 27, 12, 0, 0).unwrap()
                + chrono::Duration::minutes(minute),
            hash.to_string(),
        )
    }

    #[test]
    fn classify_detects_modified_by_size() {
        let snap = vec![snapshot_entry("a.txt", 10, 0, "")];
        let live = vec![snapshot_entry("a.txt", 11, 0, "")];
        let diff = classify_entries(&snap, &live);
        assert_eq!(diff.rows.len(), 1);
        assert_eq!(diff.rows[0].status, SnapshotEntryStatus::Modified);
        assert_eq!(diff.rows[0].snapshot_size, Some(10));
        assert_eq!(diff.rows[0].live_size, Some(11));
        assert_eq!(diff.counts.modified, 1);
        assert_eq!(diff.counts.unchanged, 0);
    }

    #[test]
    fn classify_detects_modified_by_mtime() {
        let snap = vec![snapshot_entry("a.txt", 10, 0, "")];
        let live = vec![snapshot_entry("a.txt", 10, 5, "")];
        let diff = classify_entries(&snap, &live);
        assert_eq!(diff.counts.modified, 1);
    }

    #[test]
    fn classify_detects_modified_by_hash_when_sizes_match() {
        let snap = vec![snapshot_entry("a.txt", 10, 0, "aaa")];
        let live = vec![snapshot_entry("a.txt", 10, 0, "bbb")];
        let diff = classify_entries(&snap, &live);
        assert_eq!(diff.counts.modified, 1);
    }

    #[test]
    fn classify_ignores_hash_when_one_side_has_none() {
        // A snapshot captured without hashing (or a directory pair)
        // cannot use the hash to decide, mirroring the CLI rule.
        let snap = vec![snapshot_entry("a.txt", 10, 0, "")];
        let live = vec![snapshot_entry("a.txt", 10, 0, "bbb")];
        let diff = classify_entries(&snap, &live);
        assert_eq!(diff.counts.unchanged, 1);
        assert!(diff.rows.is_empty());
    }

    #[test]
    fn classify_reports_added_and_deleted_rows() {
        let snap = vec![snapshot_entry("gone.txt", 3, 0, "")];
        let live = vec![snapshot_entry("new.txt", 7, 0, "")];
        let diff = classify_entries(&snap, &live);
        assert_eq!(diff.rows.len(), 2);
        assert_eq!(diff.rows[0].status, SnapshotEntryStatus::Deleted);
        assert_eq!(diff.rows[0].snapshot_size, Some(3));
        assert_eq!(diff.rows[0].live_size, None);
        assert_eq!(diff.rows[1].status, SnapshotEntryStatus::Added);
        assert_eq!(diff.rows[1].snapshot_size, None);
        assert_eq!(diff.rows[1].live_size, Some(7));
        assert_eq!(diff.counts.deleted, 1);
        assert_eq!(diff.counts.added, 1);
    }

    #[test]
    fn classify_omits_unchanged_rows_but_counts_them() {
        let snap = vec![
            snapshot_entry("a.txt", 10, 0, "h"),
            snapshot_entry("b.txt", 1, 0, ""),
        ];
        let live = vec![
            snapshot_entry("a.txt", 10, 0, "h"),
            snapshot_entry("b.txt", 1, 0, ""),
        ];
        let diff = classify_entries(&snap, &live);
        assert!(diff.rows.is_empty());
        assert_eq!(diff.counts.unchanged, 2);
        assert!(!diff.counts.has_changes());
    }

    #[test]
    fn classify_sorts_rows_by_path() {
        let snap = vec![
            snapshot_entry("z.txt", 1, 0, ""),
            snapshot_entry("m/sub.txt", 1, 0, ""),
        ];
        let live = vec![snapshot_entry("a.txt", 2, 0, "")];
        let diff = classify_entries(&snap, &live);
        let paths: Vec<&str> =
            diff.rows.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "m/sub.txt", "z.txt"]);
    }

    #[test]
    fn summary_lists_nonzero_classes_omitting_clean_comparisons() {
        let counts = SnapshotDiffCounts {
            modified: 2,
            added: 1,
            deleted: 0,
            unchanged: 9,
        };
        assert_eq!(
            counts.summary(),
            "2 modified \u{b7} 1 added \u{b7} 9 unchanged"
        );
        let clean = SnapshotDiffCounts {
            unchanged: 5,
            ..Default::default()
        };
        assert_eq!(clean.summary(), "");
    }

    #[test]
    fn diff_view_moves_the_selection_within_bounds() {
        let listing = listing(
            "00000000-0000-4000-8000-00000000000c",
            0,
            "file",
            "/x",
            3,
        );
        let mut view = SnapshotDiffView::new(
            listing,
            SnapshotDiff {
                rows: (0..3)
                    .map(|i| SnapshotDiffRow {
                        status: SnapshotEntryStatus::Added,
                        path: format!("{i}.txt"),
                        snapshot_size: None,
                        live_size: Some(i),
                    })
                    .collect(),
                counts: SnapshotDiffCounts::default(),
            },
        );
        assert_eq!(view.selected, 0);
        view.move_selection(1);
        assert_eq!(view.selected, 1);
        view.move_selection(5);
        assert_eq!(view.selected, 2, "clamped to the last row");
        view.move_selection(-100);
        assert_eq!(view.selected, 0, "clamped to the first row");
        view.select_last();
        assert_eq!(view.selected, 2);
        view.select_first();
        assert_eq!(view.selected, 0);
    }

    #[test]
    fn diff_view_pages_by_a_fixed_step() {
        let listing = listing(
            "00000000-0000-4000-8000-00000000000d",
            0,
            "file",
            "/x",
            3,
        );
        let mut view = SnapshotDiffView::new(
            listing,
            SnapshotDiff {
                rows: (0..25)
                    .map(|i| SnapshotDiffRow {
                        status: SnapshotEntryStatus::Added,
                        path: format!("{i}.txt"),
                        snapshot_size: None,
                        live_size: Some(i),
                    })
                    .collect(),
                counts: SnapshotDiffCounts::default(),
            },
        );
        view.move_page(true);
        assert_eq!(view.selected, DIFF_PAGE_STEP);
        view.move_page(true);
        view.move_page(false);
        assert_eq!(view.selected, DIFF_PAGE_STEP);
        view.selected = 24;
        view.move_page(true);
        assert_eq!(view.selected, 24, "clamped to the last row");
    }

    #[test]
    fn diff_view_survives_an_empty_list() {
        let listing = listing(
            "00000000-0000-4000-8000-00000000000e",
            0,
            "file",
            "/x",
            0,
        );
        let mut view = SnapshotDiffView::new(listing, SnapshotDiff::default());
        view.move_selection(1);
        view.move_page(true);
        view.select_last();
        assert_eq!(view.selected, 0);
        assert_eq!(view.row_count(), 0);
    }

    #[test]
    fn new_summarizes_a_loaded_snapshot() {
        use cocomo_lib::ProviderId;
        let mut snapshot = Snapshot::new(
            ProviderId::new("local", Some("backup".to_string())),
            PathBuf::from("/home/user/project"),
        );
        snapshot.labels.push("milestone".to_string());
        let entry =
            SnapshotListing::new(PathBuf::from("/tmp/snap.snap"), &snapshot);
        assert_eq!(entry.id, snapshot.id.to_string());
        assert_eq!(entry.provider, "local/backup");
        assert_eq!(entry.root, "/home/user/project");
        assert_eq!(entry.labels, vec!["milestone".to_string()]);
        assert_eq!(entry.entry_count, 0);
    }
}
