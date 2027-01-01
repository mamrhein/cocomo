// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Folder session state: endpoints, comparison result, settings, and merge
//! status.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use cocomo_lib::{
    ContentCache, CopyOptions, DirComparison, DirEntry, DirEntryStatus,
    Endpoint, SessionConfig, SessionSettings, SessionType, compare_defaults,
    copy_defaults, resolve_copy_options, resolve_follow_links,
};

use super::view::entry_tree_path;

/// Absolute endpoints for an entry's two sides.
///
/// An entry's side `path` is relative to the comparison root, so it is
/// joined onto the root to obtain the absolute endpoint; a side missing
/// the entry falls back to the entry name.
pub(crate) fn entry_endpoints(
    entry: &DirEntry,
    left_root: &Endpoint,
    right_root: &Endpoint,
) -> (Endpoint, Endpoint) {
    let left = left_root.join(
        entry
            .left
            .as_ref()
            .map_or(entry.name.as_str(), |l| l.path.as_str()),
    );
    let right = right_root.join(
        entry
            .right
            .as_ref()
            .map_or(entry.name.as_str(), |r| r.path.as_str()),
    );
    (left, right)
}

// ---------------------------------------------------------------------------
// Folder merge
// ---------------------------------------------------------------------------

/// How one path relates across the three sides of a folder merge.
///
/// Derived from two ancestor comparisons (ancestor↔left and
/// ancestor↔right): a path only one side changed can be taken from that
/// side; a path both sides changed differently is a conflict.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MergeRowStatus {
    /// All three sides agree, or neither side changed it.
    Unchanged,
    /// Only the left differs from the ancestor: safe to take left.
    TakeLeft,
    /// Only the right differs from the ancestor: safe to take right.
    TakeRight,
    /// Both sides changed the path and they disagree: a conflict.
    Conflict,
}

/// Whether an ancestor-comparison status means "this side changed the
/// path": a difference or an orphan (added/removed) both count.
fn side_changed(status: Option<DirEntryStatus>) -> bool {
    status.is_some_and(|s| !s.intersects(DirEntryStatus::EQUAL))
}

/// Derive per-path merge statuses from the two ancestor comparisons.
///
/// `left_changes` and `right_changes` map a path to its status in the
/// ancestor↔side comparison (absent means the side matches the ancestor).
/// `both_changed` reports whether the direct left↔right comparison also
/// finds the two sides disagreeing on the path, which turns a
/// both-changed path into a conflict rather than a coincidental match.
pub(super) fn derive_merge_status(
    left_changes: &HashMap<String, DirEntryStatus>,
    right_changes: &HashMap<String, DirEntryStatus>,
    both_changed: &mut impl FnMut(&str) -> bool,
) -> HashMap<String, MergeRowStatus> {
    let mut out = HashMap::new();
    let paths: HashSet<&String> =
        left_changes.keys().chain(right_changes.keys()).collect();
    for path in paths {
        let left = side_changed(left_changes.get(path).copied());
        let right = side_changed(right_changes.get(path).copied());
        let status = match (left, right) {
            (false, false) => MergeRowStatus::Unchanged,
            (true, false) => MergeRowStatus::TakeLeft,
            (false, true) => MergeRowStatus::TakeRight,
            (true, true) => {
                if both_changed(path) {
                    MergeRowStatus::Conflict
                } else {
                    // Both sides changed the path the same way; there is
                    // nothing to reconcile.
                    MergeRowStatus::Unchanged
                }
            }
        };
        out.insert(path.clone(), status);
    }
    out
}

/// Collect the paths whose status is not plain equality from a
/// comparison, keyed by the entry's tree path (already root-relative).
pub(super) fn collect_changes(
    comparison: &DirComparison,
    out: &mut HashMap<String, DirEntryStatus>,
) {
    for entry in &comparison.entries {
        if !entry.status.intersects(DirEntryStatus::EQUAL) {
            out.insert(entry_tree_path(entry), entry.status);
        }
        if let Some(sub) = &entry.sub_entries {
            collect_changes(sub, out);
        }
    }
}

/// Session-level state of one folder comparison: endpoints, comparison
/// result, settings, session type, and merge status.
pub(crate) struct FolderSession {
    /// Left-side endpoint (directory).
    pub(super) left: Endpoint,
    /// Right-side endpoint (directory).
    pub(super) right: Endpoint,
    /// Ancestor endpoint of a folder merge session (`DirMerge`).
    pub(super) center: Option<Endpoint>,
    /// Comparison result, or `None` if not yet loaded.
    pub(super) comparison: Option<DirComparison>,
    /// Per-session comparison settings.
    pub(super) settings: SessionSettings,
    /// Session type.
    pub(super) session_type: SessionType,
    /// Per-path merge status derived from the ancestor comparisons of a
    /// folder merge; empty until both ancestor scans complete.
    pub(super) merge_status: HashMap<String, MergeRowStatus>,
    /// Hash cache shared by the metadata scan, the background content
    /// pass, and later reloads of this session.
    pub(super) content_cache: Arc<ContentCache>,
}

impl FolderSession {
    /// Create a folder session for the given endpoints and config.
    pub(super) fn new(
        left: Endpoint,
        right: Endpoint,
        center: Option<Endpoint>,
        settings: SessionSettings,
        session_type: SessionType,
    ) -> Self {
        Self {
            left,
            right,
            center,
            comparison: None,
            settings,
            session_type,
            merge_status: HashMap::new(),
            content_cache: Arc::new(ContentCache::default_config()),
        }
    }

    /// Return the left-side endpoint.
    pub(super) fn left(&self) -> &Endpoint {
        &self.left
    }

    /// Return the right-side endpoint.
    pub(super) fn right(&self) -> &Endpoint {
        &self.right
    }

    /// Return the comparison result, if loaded.
    pub(super) fn comparison(&self) -> Option<&DirComparison> {
        self.comparison.as_ref()
    }

    /// Whether a comparison result is currently displayed.
    pub(super) fn has_comparison(&self) -> bool {
        self.comparison.is_some()
    }

    /// The ancestor endpoint of a folder merge session, if any.
    #[expect(dead_code, reason = "part of the FolderSession facade API")]
    pub(super) fn center(&self) -> Option<&Endpoint> {
        self.center.as_ref()
    }

    /// Return the session type.
    #[expect(dead_code, reason = "part of the FolderSession facade API")]
    pub(super) fn session_type(&self) -> SessionType {
        self.session_type
    }

    /// Whether this session is a folder sync: only actionable rows are
    /// shown and the same-content filter stays off.
    pub(super) fn is_sync_mode(&self) -> bool {
        self.session_type == SessionType::DirSync
    }

    /// Whether this session is a three-folder merge.
    pub(super) fn is_merge_mode(&self) -> bool {
        self.session_type == SessionType::DirMerge
    }

    /// The merge status of the tree row at `path`, once the ancestor
    /// scans have completed. `None` outside merge mode or for paths the
    /// scans do not cover.
    pub(super) fn merge_row_status(
        &self,
        path: &str,
    ) -> Option<MergeRowStatus> {
        self.merge_status.get(path).copied()
    }

    /// Number of merge rows that both sides changed differently.
    pub(super) fn merge_conflict_count(&self) -> usize {
        self.merge_status
            .values()
            .filter(|s| **s == MergeRowStatus::Conflict)
            .count()
    }

    /// Return the session settings.
    pub(super) fn settings(&self) -> &SessionSettings {
        &self.settings
    }

    /// Replace the session settings.
    pub(super) fn update_settings(&mut self, settings: SessionSettings) {
        self.settings = settings;
    }

    /// The current session settings, for the rules dialog.
    #[expect(dead_code, reason = "part of the FolderSession facade API")]
    pub(super) fn settings_mut(&mut self) -> &mut SessionSettings {
        &mut self.settings
    }

    /// The effective copy options for this session: the per-session
    /// overrides in the settings resolved against the global defaults in
    /// the shared `config.toml`.
    ///
    /// An unreadable config (first run, restrictive permissions) falls
    /// back to the built-in defaults rather than failing the transfer.
    pub(super) fn resolved_copy_options(&self) -> CopyOptions {
        let global = copy_defaults().unwrap_or_default();
        resolve_copy_options(&self.settings, &global)
    }

    /// The effective "Follow links" comparison option for this
    /// session: the per-session override in the settings resolved
    /// against the global default in the shared `config.toml`.
    ///
    /// Like [`Self::resolved_copy_options`], an unreadable config falls
    /// back to the built-in default rather than failing the comparison.
    pub(super) fn resolved_follow_links(&self) -> bool {
        let global = compare_defaults().unwrap_or_default();
        resolve_follow_links(&self.settings, global)
    }

    /// Whether the entry name is marked ignored in the session settings.
    pub(super) fn is_ignored(&self, name: &str) -> bool {
        self.settings.ignored.iter().any(|n| n == name)
    }

    /// Whether the comparison hashes file contents.
    pub(super) fn set_compare_files(&mut self, compare_files: bool) -> bool {
        if self.settings.compare_files == compare_files {
            return false;
        }
        self.settings.compare_files = compare_files;
        true
    }

    /// Convert the current state to a serializable session config.
    pub(super) fn to_config(&self, name: String) -> SessionConfig {
        SessionConfig {
            name,
            session_type: self.session_type,
            left: self.left.to_provider_ref(),
            right: self.right.to_provider_ref(),
            center: self.center.as_ref().map(Endpoint::to_provider_ref),
            settings: self.settings.clone(),
        }
    }
}
