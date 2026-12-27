// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Pure snapshot browser and listing logic, independent of ratatui.
//!
//! [`SNAPSHOT_EXTENSION`] is the extension the snapshot browser lists
//! (issue #170). [`SnapshotListing`] summarizes one loaded `.snap` file for
//! display, and [`sort_listings`] orders the browser's list newest first.
//! Keeping it here makes it testable without the renderer and keeps the
//! modal and the listing task thin.

use chrono::{DateTime, Local};
use cocomo_lib::Snapshot;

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

    /// The multi-line summary shown in the snapshot info alert. Absent
    /// labels render as an em dash so the row shape stays stable.
    pub fn info_text(&self) -> String {
        let labels = if self.labels.is_empty() {
            String::from("\u{2014}")
        } else {
            self.labels.join(", ")
        };
        format!(
            "Snapshot: {}\nCreated:  {}\nProvider: {}\nRoot:     \
             {}\nEntries:  {}\nLabels:   {labels}",
            self.id,
            self.created_at.format("%Y-%m-%d %H:%M:%S"),
            self.provider,
            self.root,
            self.entry_count,
        )
    }
}

/// Sort the browser's list newest first; listings with equal timestamps keep
/// the order they arrived in (file-name order from the listing task).
pub fn sort_listings(listings: &mut [SnapshotListing]) {
    listings.sort_by_key(|listing| std::cmp::Reverse(listing.created_at));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::TimeZone;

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

    #[test]
    fn info_text_lists_every_field() {
        let entry = listing(
            "00000000-0000-4000-8000-000000000004",
            0,
            "file",
            "/srv/data",
            9,
        );
        let text = entry.info_text();
        assert!(
            text.contains("Snapshot: 00000000-0000-4000-8000-000000000004"),
            "{text}"
        );
        assert!(text.contains("Created:  2026-12-27 12:00:00"), "{text}");
        assert!(text.contains("Provider: file"), "{text}");
        assert!(text.contains("Root:     /srv/data"), "{text}");
        assert!(text.contains("Entries:  9"), "{text}");
        assert!(text.contains("Labels:   before-deploy"), "{text}");
    }

    #[test]
    fn info_text_shows_a_dash_without_labels() {
        let mut entry = listing(
            "00000000-0000-4000-8000-000000000005",
            0,
            "file",
            "/x",
            1,
        );
        entry.labels.clear();
        assert!(entry.info_text().contains("Labels:   \u{2014}"));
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
