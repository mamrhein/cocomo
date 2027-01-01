// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Application state: sessions, tabs, and the global atom.
//!
//! The TUI supports multiple comparison sessions, each displayed in its own
//! tab. The [`AppState`] owns all sessions and tracks which tab is active.
//! Each [`SessionView`] splits its state by role: a [`SessionCore`] with the
//! domain identity (id, name, paths), a [`SessionContent`] that encodes
//! whether the session compares directories or text (so no separate session
//! type flag can drift from the data), and a [`UiState`] with the view state
//! shared by both content types.

use std::{
    collections::HashSet,
    fmt,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use chrono::{DateTime, Utc};
pub use cocomo_lib::TextSide;
use cocomo_lib::{
    CopyOptions, DirComparison, DirEntry, DirEntryStatus, Endpoint, Grammar,
    MergedDiffRow, MergedRowStatus, ScanWarning, SessionSettings,
    SummaryBucket, SyncOperation, SyncResult, TextCompareSettings,
    TextContentEdit, TextDiff, TransferAction, TransferItem, WhitespaceMode,
    compare_texts,
    filter::{
        DisplayFilters, FileTypeFilter, FilterSet, OtherFilters,
        compile_filters,
    },
    format_size, parse_size,
    report::{ReportConfig, ReportFormat},
    resolve_copy_options, resolve_follow_links, sanitize_name,
};
use ratatui_kit::{Atom, components::table::TableState};

use crate::menu::MenuView;

/// The current input mode of a session.
///
/// Each text-entry mode owns its input buffers, so a buffer cannot leak
/// from one mode into another: leaving a mode drops its state with it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum SessionMode {
    #[default]
    Normal,
    /// The filter panel modal (`f`) is open, holding its draft in a box
    /// so the enum stays small.
    FilterPanel { draft: Box<FilterDraft> },
    /// The user is typing a session name to save, with the cursor
    /// position (character index) within `name`.
    ///
    /// The buffer is preset with the session's tab title when the mode
    /// opens; the prompt (`ui::save_input`) owns an exclusive input layer
    /// from its first frame, so the first keystroke lands in the buffer.
    SaveSession { name: String, cursor: usize },
    /// The settings modal (`,`) is open.
    Settings,
    /// The report modal (`R`) is open, holding its draft in a box.
    Report { draft: Box<ReportDraft> },
    /// The export-patch modal (`p`, text sessions) is open, holding its
    /// draft in a box. Like [`SessionMode::Report`], it owns the text input
    /// through the shared patch-modal scope.
    ExportPatch { draft: Box<ExportPatchDraft> },
    /// The apply-patch modal (`P`, text sessions) is open, holding its
    /// draft in a box. Like [`SessionMode::ExportPatch`], it owns the text
    /// input through the shared patch-modal scope.
    ApplyPatch { draft: Box<ApplyPatchDraft> },
    /// The user is typing a search pattern (`/`); submitting jumps to the
    /// next matching row.
    Search { query: String },
    /// The user is typing a command-line command (`:`).
    Command { input: String },
    /// The transfer dialog (`c` copy, `d` delete, `v` move) is open for the
    /// selected entry. Not a text-entry mode: the dialog's own input layer
    /// keeps the shell and the table from seeing keys, so `is_editing` stays
    /// `false`.
    Transfer { op: TransferOp },
    /// The sync confirmation modal is open for the planned sync. Like
    /// [`SessionMode::Transfer`], the modal's exclusive input layer owns
    /// every key while it is open, so this is not a text-entry mode either.
    SyncConfirm,
    /// The content-edit confirmation modal is open for a pending
    /// content-level Copy/Move/Delete (issue #114). Like
    /// [`SessionMode::SyncConfirm`], the modal's exclusive input layer
    /// owns every key while it is open, so this is not a text-entry mode
    /// either.
    TextConfirm,
    /// A save name clashed with an already saved session; the overwrite
    /// prompt awaits the decision, carrying the clashed `name`. Like
    /// [`SessionMode::SyncConfirm`], the modal's exclusive input layer owns
    /// every key while it is open, so this is not a text-entry mode either.
    SaveOverwrite { name: String },
    /// The session info modal (`I`) is open, showing the pair paths, the
    /// status summary and the active filters of the current session. Like
    /// [`SessionMode::Settings`], the modal's exclusive input layer owns
    /// every key while it is open, so this is not a text-entry mode either.
    Info,
}

/// Which transfer the [`SessionMode::Transfer`] dialog offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOp {
    /// Copy the entry to the other side.
    Copy,
    /// Delete the entry from one or both sides.
    Delete,
    /// Move the entry to the other side (the lib executes it as a copy
    /// plus a delete of the source).
    Move,
}

impl TransferOp {
    /// Title of the dialog for this operation.
    pub fn title(self) -> &'static str {
        match self {
            Self::Copy => "Copy",
            Self::Delete => "Delete",
            Self::Move => "Move",
        }
    }

    /// The dialog's fixed option list, in display order.
    ///
    /// All four options are always listed; [`TransferChoice::is_enabled`]
    /// decides which ones the selected entry actually activates, so the
    /// user sees the full key map instead of a list that shifts shape per
    /// entry.
    pub fn choices(self) -> [TransferChoice; 4] {
        [
            TransferChoice::Left,
            TransferChoice::Right,
            TransferChoice::Both,
            TransferChoice::Abort,
        ]
    }
}

/// One option of the transfer dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferChoice {
    /// Copy left → right, respectively delete the left side.
    Left,
    /// Copy right → left, respectively delete the right side.
    Right,
    /// Delete both sides; only offered by [`TransferOp::Delete`].
    Both,
    /// Close the dialog without transferring.
    Abort,
}

impl TransferChoice {
    /// Return the dialog label of this option under `op`.
    pub fn label(self, op: TransferOp) -> &'static str {
        match (self, op) {
            (Self::Left, TransferOp::Copy | TransferOp::Move) => {
                "left \u{2192} right"
            }
            (Self::Right, TransferOp::Copy | TransferOp::Move) => {
                "right \u{2192} left"
            }
            (Self::Left, TransferOp::Delete) => "left",
            (Self::Right, TransferOp::Delete) => "right",
            (Self::Both, _) => "both",
            (Self::Abort, _) => "abort",
        }
    }

    /// Return the accelerator key shown next to the option.
    pub fn key(self) -> &'static str {
        match self {
            Self::Left => "l",
            Self::Right => "r",
            Self::Both => "b",
            Self::Abort => "Esc",
        }
    }

    /// Return whether an entry present on the given sides activates this
    /// option under `op`.
    ///
    /// `l` needs a left side, `r` a right side, and `b` both sides; `abort`
    /// is always active. `both` stays a delete-only option: transferring in
    /// both directions is order-dependent and nets out to a no-op in a 2-way
    /// compare.
    ///
    /// The sides come from [`transferable_sides`], which already drops the
    /// targets a copy or move cannot reconcile (name clashes, equal
    /// content), so those options are disabled for them without an extra
    /// flag here.
    pub fn is_enabled(
        self,
        op: TransferOp,
        has_left: bool,
        has_right: bool,
    ) -> bool {
        match self {
            Self::Left => has_left,
            Self::Right => has_right,
            Self::Both => op == TransferOp::Delete && has_left && has_right,
            Self::Abort => true,
        }
    }

    /// The items this choice would transfer across `targets` under `op`.
    ///
    /// The dialog shows this preview as the option's approval summary, so
    /// the user sees what will change before confirming; it is built from
    /// the same [`TransferTarget::items`] the executor runs with.
    pub fn preview(
        self,
        op: TransferOp,
        targets: &[TransferTarget],
    ) -> Vec<TransferItem> {
        targets
            .iter()
            .flat_map(|target| target.items(op, self))
            .collect()
    }
}

/// The entry a transfer acts on, resolved from the current selection.
///
/// Carries exactly what the dialog needs to offer its options (which sides
/// hold the entry) and what the executor needs to run the transfer, so the
/// two cannot disagree about the target.
#[derive(Clone, Debug, PartialEq)]
pub struct TransferTarget {
    /// Entry name; the executor addresses both sides by it.
    pub name: String,
    /// Path of the entry relative to the comparison root.
    pub rel_path: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// The entry exists on the left side.
    pub has_left: bool,
    /// The entry exists on the right side.
    pub has_right: bool,
    /// Both endpoints address the same root, so one delete removes the entry
    /// for both sides.
    pub same_side: bool,
    /// The name denotes a file on one side and a directory on the other.
    /// Copying or moving across such a clash is impossible: the
    /// counterpart would have to be replaced by an entry of a different
    /// type. A delete only removes the half that exists, so deletes stay
    /// offered.
    pub name_conflict: bool,
    /// The entry is present on both sides with equal content, so a copy or
    /// move would only rewrite identical content: like the GUI, those
    /// transfers are not offered for equal entries. Deletes stay offered.
    pub is_equal: bool,
    /// Why no side option could be offered, shown dimmed in the dialog.
    pub note: Option<&'static str>,
}

impl TransferTarget {
    /// Build the [`TransferItem`]s for `choice`.
    ///
    /// Empty for [`TransferChoice::Abort`] and for options the entry does
    /// not support, so a stale accelerator can never transfer something
    /// the dialog never offered. Across a file-vs-directory name clash
    /// only deletes are supported: each half stays deletable on the side
    /// that holds it, while copy and move are impossible. Copying or
    /// moving an equal entry would only rewrite identical content, so
    /// those options are empty for it too; deletes stay offered.
    pub fn items(
        &self,
        op: TransferOp,
        choice: TransferChoice,
    ) -> Vec<TransferItem> {
        if op != TransferOp::Delete && (self.name_conflict || self.is_equal) {
            return Vec::new();
        }
        let actions: Vec<TransferAction> = match (op, choice) {
            (TransferOp::Copy, TransferChoice::Left) if self.has_left => {
                vec![TransferAction::CopyRight]
            }
            (TransferOp::Copy, TransferChoice::Right) if self.has_right => {
                vec![TransferAction::CopyLeft]
            }
            (TransferOp::Move, TransferChoice::Left) if self.has_left => {
                vec![TransferAction::MoveRight]
            }
            (TransferOp::Move, TransferChoice::Right) if self.has_right => {
                vec![TransferAction::MoveLeft]
            }
            (TransferOp::Delete, TransferChoice::Left) if self.has_left => {
                vec![TransferAction::DeleteLeft]
            }
            (TransferOp::Delete, TransferChoice::Right) if self.has_right => {
                vec![TransferAction::DeleteRight]
            }
            (TransferOp::Delete, TransferChoice::Both)
                if self.has_left && self.has_right =>
            {
                // On a shared root the two sides are the same entry, so a
                // second delete would fail on the file the first removed.
                let mut actions = vec![TransferAction::DeleteLeft];
                if !self.same_side {
                    actions.push(TransferAction::DeleteRight);
                }
                actions
            }
            _ => Vec::new(),
        };
        actions
            .into_iter()
            .map(|action| {
                TransferItem::new(
                    action,
                    self.name.clone(),
                    self.is_dir,
                    self.rel_path.clone(),
                )
            })
            .collect()
    }
}

/// Which sides any target in `targets` offers under `op`.
///
/// An option activates when at least one target holds the side it acts
/// on. A file-vs-directory name clash blocks copy and move for its
/// halves, since the counterpart could not hold the transferred entry, and
/// an equal entry offers nothing to reconcile in either direction;
/// deletes stay offered because they only remove what exists.
pub fn transferable_sides(
    op: TransferOp,
    targets: &[TransferTarget],
) -> (bool, bool) {
    let fits = |t: &TransferTarget| {
        op == TransferOp::Delete || !(t.name_conflict || t.is_equal)
    };
    (
        targets.iter().any(|t| t.has_left && fits(t)),
        targets.iter().any(|t| t.has_right && fits(t)),
    )
}

/// Availability of the File menu's per-entry transfer commands for the
/// current selection.
///
/// A bitset over `(TransferOp, TransferChoice)` derived from the active
/// session's [`transfer_targets`](SessionView::transfer_targets), so the
/// dropdown, its flyouts and the confirmation path share one snapshot of
/// the selection-aware rules. An option is enabled exactly when its
/// [`TransferChoice::preview`] over the targets is non-empty, which is
/// also what dims the options of the `c`/`d`/`v` dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferMenuState(u16);

impl TransferMenuState {
    /// Bit index of `(op, choice)` in the set.
    fn bit(op: TransferOp, choice: TransferChoice) -> u16 {
        let op = match op {
            TransferOp::Copy => 0,
            TransferOp::Delete => 1,
            TransferOp::Move => 2,
        };
        let choice = match choice {
            TransferChoice::Left => 0,
            TransferChoice::Right => 1,
            TransferChoice::Both => 2,
            // `abort` is not a menu command; its bit stays unset.
            TransferChoice::Abort => 3,
        };
        1 << (op * 4 + choice)
    }

    /// Derive the command availability from `targets`: a command is
    /// enabled when at least one target would transfer under it. The
    /// `Default` state denies everything, so a missing selection never
    /// lights a menu row.
    pub fn from_targets(targets: &[TransferTarget]) -> Self {
        let mut bits = 0_u16;
        for op in [TransferOp::Copy, TransferOp::Delete, TransferOp::Move] {
            for choice in [
                TransferChoice::Left,
                TransferChoice::Right,
                TransferChoice::Both,
            ] {
                if !choice.preview(op, targets).is_empty() {
                    bits |= Self::bit(op, choice);
                }
            }
        }
        Self(bits)
    }

    /// Whether the menu command for `(op, choice)` is available for the
    /// selection this snapshot was derived from.
    pub fn is_enabled(self, op: TransferOp, choice: TransferChoice) -> bool {
        self.0 & Self::bit(op, choice) != 0
    }
}

impl SessionMode {
    /// Returns `true` when the user is typing into a text field.
    ///
    /// While editing, printable keys belong to the input component's layer;
    /// the shell and session handlers must not claim them (e.g. `q` must
    /// not quit). `SaveSession` owns its exclusive layer from its first
    /// frame (see `ui::save_input`), so its keys arrive through
    /// `controller::dispatch_save_key` and the `Editing` keymap
    /// scope is only a fallback guard; `Search` and `Command` raise their
    /// layer from their `SearchInput` once editing is activated. The modal
    /// panels (`FilterPanel`, `Settings`, `Report`, `ExportPatch`, `Info`)
    /// are not text-entry modes: like [`SessionMode::Transfer`] they own an
    /// exclusive input layer that keeps the shell and the table from seeing
    /// keys.
    pub fn is_editing(&self) -> bool {
        matches!(
            self,
            Self::SaveSession { .. }
                | Self::Search { .. }
                | Self::Command { .. }
        )
    }
}

/// A compiled session filter over directory entries.
///
/// `def` keeps the raw tokens and typed criteria so the filter can be
/// displayed, re-seeded into the filter panel, persisted, and compared
/// cheaply; `set` is the compiled form that [`Self::def`]'s criteria are
/// evaluated through.
#[derive(Clone, Debug)]
pub struct SessionFilter {
    /// The filter criteria in their raw form.
    pub def: FilterDef,
    /// The compiled form of `def`.
    pub set: FilterSet,
}

impl PartialEq for SessionFilter {
    /// Compares the raw criteria only, since `FilterSet` is not
    /// comparable and two compiled forms of equal criteria are equal.
    fn eq(&self, other: &Self) -> bool {
        self.def == other.def
    }
}

/// The raw filter criteria of a folder session, mirroring
/// [`cocomo_lib::session::SessionSettings`] so a filter round-trips
/// through a saved session without re-parsing.
///
/// `pattern` holds the quick-pattern token string; `rules` holds extra
/// tokens, one per entry, mirroring the GUI's `filter_rules` field. The
/// GUI and TUI share these settings fields, so the token forms must stay
/// compatible.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FilterDef {
    /// Whitespace-separated filter tokens (see
    /// [`compile_filters`](cocomo_lib::filter::compile_filters)).
    pub pattern: String,
    /// Extra filter tokens, one per entry.
    pub rules: Vec<String>,
    /// File-type criterion.
    pub file_type: FileTypeFilter,
    /// Hide operating-system metadata entries.
    pub ignore_system: bool,
    /// Inclusive minimum size in bytes.
    pub size_min: Option<u64>,
    /// Inclusive maximum size in bytes.
    pub size_max: Option<u64>,
    /// Inclusive earliest modification date.
    pub date_after: Option<DateTime<Utc>>,
    /// Inclusive latest modification date.
    pub date_before: Option<DateTime<Utc>>,
    /// Content-regex criterion (matches file content).
    pub content: Option<String>,
}

/// Inclusive `(after, before)` modification-date bounds, the shared shape
/// of the panel's parsed and seeded date criteria.
type DateBounds = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

impl FilterDef {
    /// Read the filter criteria out of session settings.
    ///
    /// The GUI stores the quick pattern as the newest entry of
    /// [`SessionSettings::name_filter`] (oldest first, the full token
    /// string per entry) and the filter editor tokens in `filter_rules`,
    /// so loading follows the same convention. A date string that does
    /// not parse as RFC 3339 drops that criterion instead of failing
    /// the load.
    pub fn from_settings(settings: &SessionSettings) -> Self {
        let date = |value: &Option<String>| {
            value
                .as_deref()
                .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
                .map(|ts| ts.with_timezone(&Utc))
        };
        Self {
            pattern: settings.name_filter.last().cloned().unwrap_or_default(),
            rules: settings.filter_rules.clone(),
            file_type: file_type_from_name(&settings.file_type),
            ignore_system: settings.ignore_system,
            size_min: settings.size_min,
            size_max: settings.size_max,
            date_after: date(&settings.date_after),
            date_before: date(&settings.date_before),
            content: settings.content_filter.clone(),
        }
    }

    /// Whether any criterion beyond the name tokens is active.
    ///
    /// The tree's status glyphs already report the name filter, so the
    /// extra-filter status indicator fires only on the criteria they
    /// cannot show: file type, system-file hiding, size, dates and the
    /// content regex (issue #97, phase 5).
    pub fn has_extra_criteria(&self) -> bool {
        self.file_type != FileTypeFilter::All
            || self.ignore_system
            || self.size_min.is_some()
            || self.size_max.is_some()
            || self.date_after.is_some()
            || self.date_before.is_some()
            || self.content.is_some()
    }

    /// Returns the quick-pattern and rule tokens as one token list.
    ///
    /// Tokens never contain whitespace, so joining the pattern and the
    /// rules with a space and re-splitting it is lossless; the filter
    /// panel seeds its single field with the result.
    pub fn tokens(&self) -> String {
        let mut tokens = self.pattern.clone();
        for rule in &self.rules {
            if !tokens.is_empty() {
                tokens.push(' ');
            }
            tokens.push_str(rule);
        }
        tokens
    }

    /// The settings-compatible rules list: the quick-pattern tokens as
    /// individual entries, kept for the `filter_rules` persistence field.
    pub fn rule_tokens(&self) -> impl Iterator<Item = String> + '_ {
        self.pattern
            .split_whitespace()
            .chain(self.rules.iter().map(String::as_str))
            .map(str::to_owned)
    }

    /// Build the [`OtherFilters`] the criteria select.
    ///
    /// The persisted size and date bounds are inclusive; `OtherFilters`
    /// uses half-open ranges, so the inclusive ends become the next
    /// value. A `u64::MAX` size or a date at `DateTime::MAX` stays
    /// open-ended rather than wrapping.
    fn other_filters(&self) -> OtherFilters {
        let size_range = match (self.size_min, self.size_max) {
            (Some(min), Some(max)) => Some(min..max.saturating_add(1)),
            (Some(min), None) => Some(min..u64::MAX),
            (None, Some(max)) => Some(0..max.saturating_add(1)),
            (None, None) => None,
        };
        let date_range = match (self.date_after, self.date_before) {
            (Some(after), Some(before)) => {
                let end = before
                    .checked_add_signed(chrono::Duration::nanoseconds(1))
                    .unwrap_or(before);
                Some(after..end)
            }
            (Some(after), None) => Some(after..DateTime::<Utc>::MAX_UTC),
            (None, Some(before)) => Some(
                DateTime::<Utc>::MIN_UTC
                    ..before
                        .checked_add_signed(chrono::Duration::nanoseconds(1))
                        .unwrap_or(before),
            ),
            (None, None) => None,
        };
        OtherFilters {
            size_range,
            date_range,
            file_type: self.file_type,
            status: Vec::new(),
            regular_expression: self.content.clone(),
            ignore_hidden: false,
            ignore_system: self.ignore_system,
        }
    }

    /// The size bounds as the panel's `min..max` text (the inverse of
    /// [`Self::parse_sizes`]), empty when no bound is set.
    pub fn size_text(&self) -> String {
        match (self.size_min, self.size_max) {
            (Some(min), Some(max)) => {
                format!("{}..{}", format_size(min), format_size(max))
            }
            (Some(min), None) => format!("{}..", format_size(min)),
            (None, Some(max)) => format!("..{}", format_size(max)),
            (None, None) => String::new(),
        }
    }

    /// The date bounds as the panel's `after..before` text (the inverse
    /// of [`Self::parse_dates`]), empty when no bound is set. Dates are
    /// rendered as plain `YYYY-MM-DD`; a time component is only produced
    /// when the bound does not fall on midnight.
    pub fn date_text(&self) -> String {
        let date = |ts: &DateTime<Utc>| {
            let midnight = ts.date_naive().and_hms_opt(0, 0, 0).unwrap();
            if ts.naive_utc() == midnight {
                ts.format("%Y-%m-%d").to_string()
            } else {
                ts.to_rfc3339()
            }
        };
        match (self.date_after, self.date_before) {
            (Some(after), Some(before)) => {
                format!("{}..{}", date(&after), date(&before))
            }
            (Some(after), None) => format!("{}..", date(&after)),
            (None, Some(before)) => format!("..{}", date(&before)),
            (None, None) => String::new(),
        }
    }

    /// The content regex, or the empty string when no criterion is set.
    pub fn content_text(&self) -> String {
        self.content.clone().unwrap_or_default()
    }

    /// Parse the panel's `min..max` size text into the inclusive bounds.
    ///
    /// Both ends are optional (`..500k`, `10k..`, `10k..500k`); a single
    /// number without `..` sets the minimum only. Empty input clears both
    /// bounds. Each end goes through
    /// [`human::parse_size`](cocomo_lib::human::parse_size), so plain
    /// byte counts and `K`/`M`/`G` units are accepted. An unparsable end
    /// or a minimum above the maximum is a `String` error.
    pub fn parse_sizes(
        text: &str,
    ) -> Result<(Option<u64>, Option<u64>), String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok((None, None));
        }
        let parse_end = |end: &str| -> Result<Option<u64>, String> {
            let end = end.trim();
            if end.is_empty() {
                return Ok(None);
            }
            parse_size(end)
                .map(Some)
                .map_err(|e| format!("invalid size {end:?}: {e}"))
        };
        let (min, max) = match text.split_once("..") {
            Some((min, max)) => (parse_end(min)?, parse_end(max)?),
            None => (parse_end(text)?, None),
        };
        if let (Some(min), Some(max)) = (min, max)
            && min > max
        {
            return Err("minimum size above maximum".to_string());
        }
        Ok((min, max))
    }

    /// Parse the panel's `after..before` date text into the inclusive
    /// bounds.
    ///
    /// Both ends are optional, like in [`Self::parse_sizes`], and each
    /// end accepts `YYYY-MM-DD` (midnight UTC) or a full RFC 3339
    /// timestamp. An unparsable end or a minimum date above the maximum
    /// is a `String` error.
    pub fn parse_dates(text: &str) -> Result<DateBounds, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok((None, None));
        }
        let parse_end = |end: &str| -> Result<Option<DateTime<Utc>>, String> {
            let end = end.trim();
            if end.is_empty() {
                return Ok(None);
            }
            if let Ok(date) =
                chrono::NaiveDate::parse_from_str(end, "%Y-%m-%d")
            {
                let midnight =
                    date.and_hms_opt(0, 0, 0).expect("midnight is valid");
                return Ok(Some(midnight.and_utc()));
            }
            DateTime::parse_from_rfc3339(end)
                .map(|ts| Some(ts.with_timezone(&Utc)))
                .map_err(|_| {
                    format!("invalid date {end:?} (expected YYYY-MM-DD)")
                })
        };
        let (after, before) = match text.split_once("..") {
            Some((after, before)) => (parse_end(after)?, parse_end(before)?),
            None => (parse_end(text)?, None),
        };
        if let (Some(after), Some(before)) = (after, before)
            && after > before
        {
            return Err("earliest date after latest date".to_string());
        }
        Ok((after, before))
    }

    /// Compile the criteria into a [`SessionFilter`].
    ///
    /// Returns `None` when the def carries no criteria at all: an empty
    /// filter is the absence of a filter, not a filter matching nothing.
    /// Broken tokens still compile a set carrying
    /// [`FilterSet::compilation_errors`], so callers can surface them.
    pub fn compile(&self) -> Option<SessionFilter> {
        let other = self.other_filters();
        let set = compile_filters(&self.pattern, &self.rules, other)?;
        Some(SessionFilter {
            def: self.clone(),
            set,
        })
    }
}

/// Map the settings' `file_type` string onto a [`FileTypeFilter`].
///
/// The GUI persists the file-type filter as a lowercase string; unknown
/// values fall back to showing everything, matching the settings default.
pub(crate) fn file_type_from_name(name: &str) -> FileTypeFilter {
    match name {
        "files" => FileTypeFilter::Files,
        "dirs" => FileTypeFilter::Dirs,
        "symlinks" => FileTypeFilter::Symlinks,
        _ => FileTypeFilter::All,
    }
}

/// The settings-compatible name for `file_type` (the inverse of
/// [`file_type_from_name`]).
pub(crate) fn file_type_name(file_type: FileTypeFilter) -> &'static str {
    match file_type {
        FileTypeFilter::All => "all",
        FileTypeFilter::Files => "files",
        FileTypeFilter::Dirs => "dirs",
        FileTypeFilter::Symlinks => "symlinks",
    }
}

/// Which section of the filter panel owns the keys.
///
/// The folder panel cycles through every variant (`Tab` in panel order:
/// pattern, file type, size, date, content, checkboxes); the text panel
/// only ever holds [`Self::Checks`], as it has no field sections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterFocus {
    /// The filter token field.
    #[default]
    Pattern,
    /// The file-type cycle row.
    FileType,
    /// The size-range text field.
    Size,
    /// The date-range text field.
    Date,
    /// The content-regex text field.
    Content,
    /// The "Show items:" checkbox list (the "Show chunks:" list in a
    /// text session).
    Checks,
}

/// Draft state of the filter panel modal (`f`).
///
/// The fields stay `PartialEq` (neither a compiled [`FilterSet`] nor
/// [`DisplayFilters`] is comparable); `statuses` and `show_hidden` mirror
/// the two [`DisplayFilters`] fields they will replace on apply, `chunks`
/// the text view's chunk show-mask. The folder panel edits five field
/// sections on top of the checkbox list: the token buffer (`pattern`), the
/// file-type cycle, the size text (`min..max`, parsed through
/// [`FilterDef::parse_sizes`]), the date text (`after..before`, parsed
/// through [`FilterDef::parse_dates`]) and the content regex; each text
/// field owns its cursor. A text session has no filter tokens, so
/// its draft leaves the fields empty and the panel drops that section. The
/// panel applies the draft to the session on `Enter`; an invalid token,
/// size, date, or regex keeps the panel open with [`Self::error`] set.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterDraft {
    /// Filter token text (see [`compile_filters`] in the library).
    pub pattern: String,
    /// Cursor position within [`Self::pattern`] (character index).
    pub cursor: usize,
    /// Draft of [`FilterDef::file_type`].
    pub file_type: FileTypeFilter,
    /// Size range text (`min..max`), see [`FilterDef::parse_sizes`].
    pub size: String,
    /// Cursor position within [`Self::size`] (character index).
    pub size_cursor: usize,
    /// Date range text (`after..before`), see
    /// [`FilterDef::parse_dates`].
    pub date: String,
    /// Cursor position within [`Self::date`] (character index).
    pub date_cursor: usize,
    /// Content regex text, see [`FilterDef::content`].
    pub content: String,
    /// Cursor position within [`Self::content`] (character index).
    pub content_cursor: usize,
    /// Draft of [`FilterDef::ignore_system`].
    pub show_system: bool,
    /// Draft of `DisplayFilters::show_statuses`.
    pub statuses: DirEntryStatus,
    /// Draft of `DisplayFilters::show_hidden`.
    pub show_hidden: bool,
    /// Draft of `TextDiffView::show_chunks`.
    pub chunks: ChunkStatus,
    /// Which section owns the keys.
    pub focus: FilterFocus,
    /// Index of the highlighted checkbox row (into [`FilterRow::rows`])
    /// while [`FilterFocus::Checks`] owns the keys.
    pub selected: usize,
    /// Validation message shown in the panel (e.g. a broken `re:` token).
    pub error: Option<String>,
}

impl Default for FilterDraft {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            cursor: 0,
            file_type: FileTypeFilter::All,
            size: String::new(),
            size_cursor: 0,
            date: String::new(),
            date_cursor: 0,
            content: String::new(),
            content_cursor: 0,
            show_system: true,
            statuses: DirEntryStatus::all(),
            show_hidden: true,
            chunks: ChunkStatus::all(),
            focus: FilterFocus::default(),
            selected: 0,
            error: None,
        }
    }
}

impl FilterDraft {
    /// Whether the checkbox of `row` is checked in this draft.
    pub fn row_shown(&self, row: FilterRow) -> bool {
        match row {
            FilterRow::Hidden => self.show_hidden,
            FilterRow::System => self.show_system,
            FilterRow::Status(filter) => filter.is_shown(self.statuses),
            FilterRow::Chunk(filter) => filter.is_shown(self.chunks),
        }
    }

    /// Toggle the checkbox of `row`, keeping the umbrella and sub-checkbox
    /// groups consistent (see [`StatusFilter::toggle`]).
    pub fn toggle_row(&mut self, row: FilterRow) {
        match row {
            FilterRow::Hidden => self.show_hidden = !self.show_hidden,
            FilterRow::System => self.show_system = !self.show_system,
            FilterRow::Status(filter) => {
                self.statuses = filter.toggle(self.statuses);
            }
            FilterRow::Chunk(filter) => {
                self.chunks = filter.toggle(self.chunks);
            }
        }
    }

    /// Advance the file-type cycle by `delta`, wrapping (`all` → `files` →
    /// `dirs` → `symlinks` → `all`).
    pub fn cycle_file_type(&mut self, delta: isize) {
        const ORDER: [FileTypeFilter; 4] = [
            FileTypeFilter::All,
            FileTypeFilter::Files,
            FileTypeFilter::Dirs,
            FileTypeFilter::Symlinks,
        ];
        let index = ORDER
            .iter()
            .position(|kind| *kind == self.file_type)
            .unwrap_or(0);
        self.file_type = ORDER[(index as isize + delta)
            .rem_euclid(ORDER.len() as isize)
            as usize];
    }

    /// Move the checkbox cursor by `delta`, wrapping at both ends.
    ///
    /// `row_count` is the length of the row set the panel lists, which
    /// differs between the folder and the text variant.
    pub fn move_cursor(&mut self, delta: isize, row_count: usize) {
        self.selected = (self.selected as isize + delta)
            .rem_euclid(row_count as isize) as usize;
    }
}

/// Which section of the report modal owns the keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReportFocus {
    /// The format list.
    #[default]
    Format,
    /// The destination path field.
    Destination,
    /// The inclusion checkboxes.
    Options,
}

/// Draft state of the report modal (`R`).
///
/// Like [`FilterDraft`] the fields are primitives so the draft stays
/// `PartialEq`; the [`ReportConfig`] is built from it only when the report
/// is generated.
#[derive(Clone, Debug, PartialEq)]
pub struct ReportDraft {
    /// Output format.
    pub format: ReportFormat,
    /// Output file path text.
    pub destination: String,
    /// Cursor position within [`Self::destination`] (character index).
    pub cursor: usize,
    /// Include identical entries.
    pub include_same: bool,
    /// Include differing entries.
    pub include_different: bool,
    /// Include orphan entries.
    pub include_orphans: bool,
    /// Recurse into subdirectory entries.
    pub include_subdirectories: bool,
    /// Include detailed file metadata.
    pub include_file_details: bool,
    /// Which section owns the keys.
    pub focus: ReportFocus,
    /// Validation message shown in the modal (e.g. a missing path).
    pub error: Option<String>,
}

impl Default for ReportDraft {
    fn default() -> Self {
        Self {
            format: ReportFormat::default(),
            destination: String::new(),
            cursor: 0,
            include_same: false,
            include_different: true,
            include_orphans: true,
            include_subdirectories: true,
            include_file_details: true,
            focus: ReportFocus::default(),
            error: None,
        }
    }
}

impl ReportDraft {
    /// Build the [`ReportConfig`] the draft's checkboxes describe.
    pub fn config(&self) -> ReportConfig {
        ReportConfig {
            include_same: self.include_same,
            include_different: self.include_different,
            include_orphans: self.include_orphans,
            include_subdirectories: self.include_subdirectories,
            include_file_details: self.include_file_details,
            // The TUI report always covers the full tree.
            max_depth: None,
        }
    }
}

/// The state of the export-patch modal (`p`, text sessions).
///
/// Like [`ReportDraft`] the fields are primitives so the draft stays
/// `PartialEq`; the patch is generated from the session's retained text
/// source only when the modal is submitted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExportPatchDraft {
    /// Output file path text.
    pub destination: String,
    /// Cursor position within [`Self::destination`] (character index).
    pub cursor: usize,
    /// Validation message shown in the modal (e.g. a missing path).
    pub error: Option<String>,
}

/// The state of the apply-patch modal (`P`, text sessions).
///
/// Like [`ExportPatchDraft`] the fields are primitives so the draft stays
/// `PartialEq`; the patch is read from disk only when the modal is
/// submitted. `side` names the session endpoint whose file the patch
/// applies to, and `focus_path` decides which of the modal's two controls
/// owns the keyboard (Tab cycles them).
#[derive(Clone, Debug, PartialEq)]
pub struct ApplyPatchDraft {
    /// Patch file path text.
    pub patch_path: String,
    /// Cursor position within [`Self::patch_path`] (character index).
    pub cursor: usize,
    /// Which session side the patch applies to.
    pub side: TextSide,
    /// Whether the path input (`true`) or the side selector (`false`)
    /// holds the keyboard.
    pub focus_path: bool,
    /// Validation message shown in the modal (e.g. a missing path).
    pub error: Option<String>,
}

impl Default for ApplyPatchDraft {
    /// Opens with the left side selected and the path input focused, so
    /// a pasted path can be confirmed with `Enter` right away.
    fn default() -> Self {
        Self {
            patch_path: String::new(),
            cursor: 0,
            side: TextSide::Left,
            focus_path: true,
            error: None,
        }
    }
}

/// The entry-status class a visibility toggle affects.
///
/// Used by [`crate::keys::Cmd::ToggleStatusFilter`] and the filter panel's
/// checkbox rows so a single command can target any status group or
/// single-side class. Umbrella targets (`Equal`, `Different`, `Orphans`)
/// cover two bits; the sub-targets address one side each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusFilter {
    /// Entries that are identical or compare equal (umbrella over both
    /// equal bits).
    Equal,
    /// Entries that differ, either side newer, or an unresolvable link
    /// (umbrella over both direction bits and the unresolvable bit, since
    /// an unresolvable link is a difference like any other).
    Different,
    /// The left side has the newer modification date.
    LeftNewer,
    /// The right side has the newer modification date.
    RightNewer,
    /// Entries that exist on only one side (umbrella over both orphan
    /// bits).
    Orphans,
    /// Entries that exist only on the left side.
    LeftOnly,
    /// Entries that exist only on the right side.
    RightOnly,
}

impl StatusFilter {
    /// The show-mask bits this toggle controls.
    pub fn mask(self) -> DirEntryStatus {
        match self {
            Self::Equal => DirEntryStatus::EQUAL,
            Self::Different => {
                DirEntryStatus::DIFFERENT | DirEntryStatus::Unresolvable
            }
            Self::LeftNewer => DirEntryStatus::LeftNewer,
            Self::RightNewer => DirEntryStatus::RightNewer,
            Self::Orphans => DirEntryStatus::ORPHAN,
            Self::LeftOnly => DirEntryStatus::LeftOrphan,
            Self::RightOnly => DirEntryStatus::RightOrphan,
        }
    }

    /// Whether the given show-mask currently displays this status group.
    ///
    /// Uses `contains` (not `intersects`) so a partial umbrella — one sub
    /// bit shown, its sibling hidden — reads as unchecked: the umbrella
    /// checkbox is checked exactly when all of its bits are in the mask.
    pub fn is_shown(self, show_statuses: DirEntryStatus) -> bool {
        show_statuses.contains(self.mask())
    }

    /// The show-mask after toggling this checkbox.
    ///
    /// An umbrella target sets or clears both of its sub-bits together;
    /// a single-side target flips its one bit, after which the umbrella
    /// checkbox state falls out of the AND over its children automatically
    /// (it is derived through [`Self::is_shown`], never stored).
    pub fn toggle(self, show_statuses: DirEntryStatus) -> DirEntryStatus {
        if self.is_shown(show_statuses) {
            show_statuses.difference(self.mask())
        } else {
            show_statuses.union(self.mask())
        }
    }
}

/// A checkbox row of the filter panel's checkbox list.
///
/// The rows are the draft's checkbox view over a show-mask: a folder
/// session lists the hidden group plus one row per [`StatusFilter`]
/// target, a text session one row per [`ChunkFilter`] group, in both cases
/// in panel and menu order (see [`FilterRow::rows`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterRow {
    /// The hidden (dot-prefixed) entries toggle; not a status bit.
    Hidden,
    /// The operating-system metadata entries toggle; like [`Self::Hidden`]
    /// not a status bit, but it drives [`FilterDef::ignore_system`]
    /// instead of the display mask.
    System,
    /// A status-class checkbox.
    Status(StatusFilter),
    /// A chunk-group checkbox of the text view.
    Chunk(ChunkFilter),
}

impl FilterRow {
    /// The checkbox rows of the folder panel, in panel and menu order.
    pub const DIR_ROWS: [Self; 9] = [
        Self::Hidden,
        Self::System,
        Self::Status(StatusFilter::Equal),
        Self::Status(StatusFilter::Different),
        Self::Status(StatusFilter::LeftNewer),
        Self::Status(StatusFilter::RightNewer),
        Self::Status(StatusFilter::Orphans),
        Self::Status(StatusFilter::LeftOnly),
        Self::Status(StatusFilter::RightOnly),
    ];

    /// The checkbox rows of the text panel, in View-menu order.
    pub const TEXT_ROWS: [Self; 4] = [
        Self::Chunk(ChunkFilter::Equal),
        Self::Chunk(ChunkFilter::Different),
        Self::Chunk(ChunkFilter::LeftOnly),
        Self::Chunk(ChunkFilter::RightOnly),
    ];

    /// The rows the panel lists for a session of kind `text`.
    ///
    /// The draft indexes [`FilterDraft::selected`] into this slice, so
    /// every caller that addresses the row cursor has to use the row set
    /// of the session the panel belongs to.
    pub fn rows(text: bool) -> &'static [Self] {
        if text {
            &Self::TEXT_ROWS
        } else {
            &Self::DIR_ROWS
        }
    }

    /// The row's checkbox label, as in the design sketch.
    pub fn label(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::System => "system",
            Self::Status(StatusFilter::Equal) => "same / equal",
            Self::Status(StatusFilter::Different) => "different",
            Self::Status(StatusFilter::LeftNewer) => "left newer",
            Self::Status(StatusFilter::RightNewer) => "right newer",
            Self::Status(StatusFilter::Orphans) => "orphan",
            Self::Status(StatusFilter::LeftOnly) => "left-only",
            Self::Status(StatusFilter::RightOnly) => "right-only",
            // Same wording as the View menu's chunk toggles.
            Self::Chunk(ChunkFilter::Equal) => "identical lines",
            Self::Chunk(ChunkFilter::Different) => "changed lines",
            Self::Chunk(ChunkFilter::LeftOnly) => "left-only lines",
            Self::Chunk(ChunkFilter::RightOnly) => "right-only lines",
        }
    }

    /// Whether the row is a sub-checkbox indented under its umbrella row.
    pub fn is_child(self) -> bool {
        matches!(
            self,
            Self::Status(
                StatusFilter::LeftNewer
                    | StatusFilter::RightNewer
                    | StatusFilter::LeftOnly
                    | StatusFilter::RightOnly
            )
        )
    }
}

/// A toggleable entry of the settings modal (`,`).
///
/// The modal only offers the items that apply to the active session kind:
/// [`SettingItem::CompareContent`], [`SettingItem::HideSame`] and the
/// per-session copy overrides are folder-session items, the text-rule items
/// are text-session items, so no control in the modal is ever a no-op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingItem {
    /// Toggle content comparison (mirrors `C`, folder sessions).
    CompareContent,
    /// Toggle hiding identical entries (mirrors `F`, folder sessions).
    HideSame,
    /// Override whether the comparison follows links to their final
    /// targets (folder sessions; `None` inherits the global default).
    FollowLinks,
    /// Override whether copies preserve symlinks and hard links (folder
    /// sessions; `None` inherits the global default).
    CopyPreserveLinks,
    /// Override whether copies preserve mode bits, ACLs and extended
    /// attributes (folder sessions).
    CopyPreserveMode,
    /// Override whether copies preserve all available timestamps (folder
    /// sessions).
    CopyPreserveTimestamps,
    /// Ignore whitespace differences in the diff (mirrors
    /// `SessionSettings::ignore_whitespace`, text sessions).
    IgnoreWhitespace,
    /// Skip blank lines in the diff (mirrors
    /// `SessionSettings::skip_blank_lines`, text sessions).
    SkipBlankLines,
    /// Skip comment lines in the diff (mirrors
    /// `SessionSettings::skip_comments`, text sessions; only meaningful
    /// with a grammar that classifies comments).
    SkipComments,
}

/// A [`ReportConfig`] with field-wise equality.
///
/// `ReportConfig` itself does not implement `PartialEq`, but
/// [`SessionAction`] needs one so tests can assert on dispatched actions;
/// the newtype compares the inclusion flags directly.
#[derive(Clone, Debug)]
pub struct ReportSelection(pub ReportConfig);

impl PartialEq for ReportSelection {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (&self.0, &other.0);
        a.include_same == b.include_same
            && a.include_different == b.include_different
            && a.include_orphans == b.include_orphans
            && a.include_subdirectories == b.include_subdirectories
            && a.include_file_details == b.include_file_details
    }
}

/// Actions that a session's key handler can request from the App component.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionAction {
    /// Open a subdirectory comparison in a new session.
    OpenDir { left: Endpoint, right: Endpoint },
    /// Open a file comparison (text diff) in a new session.
    OpenFile { left: Endpoint, right: Endpoint },
    /// Navigate to the parent directories in a new session.
    GoUp,
    /// Reload the current session's comparison.
    Reload,
    /// Scan both sides of the active directory session for file content
    /// matching the session filter's content regex (issue #97, phase 4);
    /// dispatched when the filter panel applies a draft with a content
    /// criterion. The results gate the tree rows once the scan finishes.
    ScanContent,
    /// Plan a sync (dry-run), then ask for approval of the execution in
    /// the confirmation modal.
    PlanSync { operation: SyncOperation },
    /// Execute the planned sync; dispatched when the confirmation modal is
    /// approved.
    ExecuteSync,
    /// Capture point-in-time snapshots of both endpoints of the active
    /// directory session into the default snapshot directory (issue #95).
    CaptureSnapshot,
    /// Write the pending content-level edit of the active text session
    /// back to its files; dispatched when the content-edit confirmation
    /// modal is approved (issue #114).
    ExecuteTextOp,
    /// Save the current session config to a file.
    ///
    /// With `overwrite` set to `false` the controller checks for a name
    /// clash first and opens the overwrite prompt instead of silently
    /// replacing the saved session.
    SaveSession { name: String, overwrite: bool },
    /// Open the app-level session browser and list saved session files
    /// for loading.
    OpenSessionBrowser,
    /// Load a session config from a file.
    LoadSession { path: PathBuf },
    /// Open the app-level snapshot browser and list snapshot files
    /// (issue #170).
    OpenSnapshotBrowser,
    /// Compare the live tree of the snapshot the browser selected against
    /// it (issue #171): the controller re-captures the snapshot's provider
    /// and root, classifies the entries, and opens the diff modal.
    CompareSnapshot { path: PathBuf },
    /// Execute the transfers the dialog confirmed on the selected entry,
    /// then re-run the comparison so the view reflects the change.
    Transfer { items: Vec<TransferItem> },
    /// Generate a comparison report and write it to `destination`; the
    /// report modal dispatches this on `Enter`.
    GenerateReport {
        format: ReportFormat,
        config: ReportSelection,
        destination: PathBuf,
    },
    /// Generate a unified diff of the active text session's retained
    /// sources and write it to `destination`; the export-patch modal
    /// dispatches this on `Enter` (issue #94).
    ExportPatch { destination: PathBuf },
    /// Apply the unified diff stored in `patch_path` to the `side`
    /// endpoint's file of the active text session; the apply-patch modal
    /// dispatches this on `Enter` (issue #94).
    ApplyPatch { side: TextSide, patch_path: PathBuf },
    /// No action required.
    None,
}

/// Per-session state for one comparison tab.
///
/// Each tab in the TUI corresponds to one `SessionView`. Its state is split
/// by role: [`SessionCore`] holds the domain identity (id, display name,
/// compared paths), [`SessionContent`] holds the comparison-specific data
/// (a directory comparison or a text diff, never both), and [`UiState`]
/// holds the view state shared by both content types.
pub struct SessionView {
    /// Domain identity of this session.
    pub core: SessionCore,
    /// The comparison this session displays.
    pub content: SessionContent,
    /// View state shared by both content types.
    pub ui: UiState,
}

/// The domain identity of a session: what is compared and how it is named.
pub struct SessionCore {
    /// Stable identity of this session.
    ///
    /// Spawned async tasks capture this id at spawn time and write their
    /// results back to the originating session, even if the user switches
    /// tabs while the task is running.
    pub id: usize,
    /// Display name shown in the tab bar.
    pub name: String,
    /// Left-side endpoint (directory or file).
    pub left: Endpoint,
    /// Right-side endpoint (directory or file).
    pub right: Endpoint,
}

/// The content of a session.
///
/// The variant encodes the session type, so no separate type flag can drift
/// from the data that is actually present, and dir-only fields are simply
/// absent from text sessions (and vice versa).
pub enum SessionContent {
    /// Two-way folder comparison.
    Dir(DirView),
    /// Two-way text diff.
    Text(TextDiffView),
}

impl SessionContent {
    /// Returns `true` for a directory comparison session.
    pub fn is_dir(&self) -> bool {
        matches!(self, Self::Dir(_))
    }

    /// Returns `true` for a text diff session.
    pub fn is_text(&self) -> bool {
        matches!(self, Self::Text(_))
    }
}

/// Directory comparison state: the result plus the settings that drive it.
pub struct DirView {
    /// Directory comparison result, or `None` if still loading or not yet
    /// run.
    pub comparison: Option<DirComparison>,
    /// Bumped on every replacement of [`Self::comparison`].
    ///
    /// `DirComparison` does not implement `PartialEq`, so this counter is
    /// the change signal the dir view uses as its row-memoization key.
    pub comparison_revision: u64,
    /// Relative paths (`/`-separated, comparison-root based) of the
    /// directories the user has expanded in the tree view.
    ///
    /// Keyed by path rather than by entry identity so the set survives a
    /// reload: directories that still exist in the fresh comparison stay
    /// open, vanished ones simply never match a row.
    pub expanded: HashSet<String>,
    /// Bumped on every expand/collapse. Together with
    /// [`Self::comparison_revision`] keys the dir-row memoization.
    pub tree_revision: u64,
    /// Relative paths (`/`-separated, comparison-root based) of the files
    /// whose content matched the active filter's content regex, plus
    /// their ancestor directories.
    ///
    /// This is the result of the async content scan (issue #97, phase 4):
    /// `None` while no scan result is available — no content regex is
    /// set, or the scan has not finished — and `Some(set)` gates
    /// [`SessionView::entry_visible`] while it is current.
    pub content_matches: Option<HashSet<String>>,
    /// Bumped on every replacement of [`Self::content_matches`]; part of
    /// the dir-row memoization key beside [`Self::comparison_revision`]
    /// and [`Self::tree_revision`].
    pub content_revision: u64,
    /// Compare file contents (vs. meta data only).
    pub compare_content: bool,
    /// Which entry statuses and hidden entries the tree displays (driven
    /// by the filter panel, the View menu's filter group and the digit
    /// toggles).
    pub display: DisplayFilters,
    /// The dry-run plan awaiting approval in the confirmation modal, or
    /// `None` while no sync is pending. Cleared once the plan has been
    /// executed (or the session reloaded).
    pub pending_sync: Option<SyncResult>,
    /// Sync operation of the last plan (labels the confirmation modal,
    /// drives the `sync` command-line command, and is snapshotted by the
    /// execute task).
    pub sync_operation: SyncOperation,
    /// Completion notice of the last directory operation (sync, snapshot
    /// capture), shown in the status bar.
    ///
    /// A sync sets it only when the run left entries untouched because the
    /// target side alone was newer; a run that skipped nothing and any
    /// fresh comparison reset it to `None`.
    pub operation_notice: Option<String>,
    /// Non-fatal scan warnings of the current comparison and the last sync
    /// run, highlighted in the status bar.
    ///
    /// Replaced by every fresh comparison (so a reload drops stale
    /// warnings) and extended without duplicates by sync planning and
    /// execution.
    pub warnings: Vec<ScanWarning>,
    /// Per-session override of the global "Follow links" comparison
    /// default. `None` inherits the global default.
    pub follow_links: Option<bool>,
    /// Per-session override of the global `preserve_links` copy default
    /// (`cp -d`). `None` inherits the global default.
    pub copy_preserve_links: Option<bool>,
    /// Per-session override of the global `preserve_mode` copy default.
    /// `None` inherits the global default.
    pub copy_preserve_mode: Option<bool>,
    /// Per-session override of the global `preserve_timestamps` copy
    /// default. `None` inherits the global default.
    pub copy_preserve_timestamps: Option<bool>,
}

impl DirView {
    /// Whether entries that compare equal currently pass the display
    /// filters (the state of the filter panel's "same / equal" checkbox).
    pub fn shows_equal(&self) -> bool {
        StatusFilter::Equal.is_shown(self.display.show_statuses)
    }

    /// Whether hidden (dot-prefixed) entries currently pass the display
    /// filters (the state of the filter panel's "hidden" checkbox).
    pub fn shows_hidden(&self) -> bool {
        self.display.show_hidden
    }

    /// The copy options this session applies to transfers: its explicit
    /// overrides where set, `global` elsewhere.
    ///
    /// Delegates to the lib's [`resolve_copy_options`] so the inheritance
    /// rule lives in one place shared with the GUI.
    pub fn resolved_copy_options(&self, global: &CopyOptions) -> CopyOptions {
        resolve_copy_options(
            &SessionSettings {
                copy_preserve_links: self.copy_preserve_links,
                copy_preserve_mode: self.copy_preserve_mode,
                copy_preserve_timestamps: self.copy_preserve_timestamps,
                ..SessionSettings::default()
            },
            global,
        )
    }

    /// The effective "Follow links" comparison option for this session:
    /// the per-session override where set, `global` elsewhere.
    ///
    /// Delegates to the lib's [`resolve_follow_links`] so the inheritance
    /// rule lives in one place shared with the GUI.
    pub fn resolved_follow_links(&self, global: bool) -> bool {
        resolve_follow_links(
            &SessionSettings {
                follow_links: self.follow_links,
                ..SessionSettings::default()
            },
            global,
        )
    }

    /// Add non-fatal scan warnings to the view, dropping duplicates a
    /// sync run reports on top of the comparison's own scan.
    pub fn add_warnings(
        &mut self,
        warnings: impl IntoIterator<Item = ScanWarning>,
    ) {
        for warning in warnings {
            let duplicate = self.warnings.iter().any(|existing| {
                existing.provider == warning.provider
                    && existing.entry == warning.entry
            });
            if !duplicate {
                self.warnings.push(warning);
            }
        }
    }

    /// The status-bar notice summarizing the current warnings, if any.
    ///
    /// Provider labels and entry names are untrusted archive content, so
    /// they are sanitized before reaching the terminal. Multiple warnings
    /// are summarized by count plus the first warning to keep the bar
    /// readable.
    pub fn warning_notice(&self) -> Option<String> {
        let first = self.warnings.first()?;
        let text = format!(
            "provider `{}` skipped rejected entry `{}`",
            sanitize_name(&first.provider),
            sanitize_name(&first.entry),
        );
        Some(if self.warnings.len() == 1 {
            format!("warning: {text}")
        } else {
            format!("warnings ({}): {text}", self.warnings.len())
        })
    }

    /// Replace the content-scan results and bump the memoization
    /// revision so the tree re-derives its rows.
    ///
    /// `None` puts the view into the no-result state: the content rule
    /// is not applied until a scan completes (issue #97, phase 4).
    pub fn set_content_matches(&mut self, matches: Option<HashSet<String>>) {
        self.content_matches = matches;
        self.content_revision += 1;
    }
}

/// Per-status entry counts for the session info modal.
///
/// Mirrors the GUI's `StatusSummary`: the counts are taken over the rows
/// the tree currently shows (filters applied, collapsed subtrees
/// excluded), split by kind (file vs.
/// directory) and by summary bucket (see
/// [`DirEntryStatus::summary_bucket`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusSummary {
    /// Total number of entries.
    pub total: usize,
    /// Number of entries that are directories on either side.
    pub dirs: usize,
    /// Number of entries that are files on both existing sides.
    pub files: usize,
    /// Number of identical entries.
    pub same: usize,
    /// Number of different entries.
    pub different: usize,
    /// Number of orphan entries (exist on one side only).
    pub orphans: usize,
}

/// One visible row of the directory view's expandable tree.
///
/// The rows are the filtered comparison flattened depth-first: a directory
/// row is followed by its children exactly while the directory is expanded,
/// so the table selection indexes into this list, not into the entry tree.
pub struct DirRow<'a> {
    /// The comparison entry rendered by this row.
    pub entry: &'a DirEntry,
    /// The entry's path relative to the comparison root, `/`-separated.
    /// This is the key the expand/collapse state is tracked by.
    pub rel_path: String,
    /// Nesting level below the comparison root; top-level rows are `0`.
    pub depth: usize,
    /// Whether the entry is a directory and can therefore be expanded.
    pub is_dir: bool,
    /// Whether the directory row is currently expanded.
    pub expanded: bool,
    /// The row's tree indent: the accumulated continuation prefixes of its
    /// ancestors (`│  ` / `   `) plus the row's own `├─ ` / `└─ `
    /// indicator, empty at the top level. This mirrors the indicators
    /// rendered by `cocomo-cli`'s tree output.
    pub tree_prefix: String,
}

/// The comparison rules a text session applies to its content.
///
/// Mirrors the text-related [`SessionSettings`] fields so a saved text
/// session round-trips its rules through the shared session-file format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextRules {
    /// Ignore whitespace differences.
    pub ignore_whitespace: bool,
    /// Skip blank lines.
    pub skip_blank_lines: bool,
    /// Skip comment lines; requires a grammar that classifies comments.
    pub skip_comments: bool,
}

impl TextRules {
    /// The rules stored in a saved session config.
    pub fn from_settings(settings: &SessionSettings) -> Self {
        Self {
            ignore_whitespace: settings.ignore_whitespace,
            skip_blank_lines: settings.skip_blank_lines,
            skip_comments: settings.skip_comments,
        }
    }

    /// The `cocomo-lib` comparison settings these rules produce for
    /// `grammar`.
    pub fn compare_settings(&self, grammar: &Grammar) -> TextCompareSettings {
        TextCompareSettings {
            grammar: Some(grammar.clone()),
            whitespace_mode: if self.ignore_whitespace {
                WhitespaceMode::Insensitive
            } else {
                WhitespaceMode::Sensitive
            },
            ignore_blank_lines: self.skip_blank_lines,
            ignore_comments: self.skip_comments,
            ..TextCompareSettings::new()
        }
    }
}

/// The file contents a text diff was computed from, plus the rules that
/// produced it.
///
/// Retained on the session so a rule toggle in the settings modal can
/// re-run the diff synchronously instead of re-reading the files.
#[derive(Clone, Debug, Default)]
pub struct TextSource {
    /// Full content of the left file.
    pub left: String,
    /// Full content of the right file.
    pub right: String,
    /// The rules the current diff was computed with.
    pub rules: TextRules,
}

/// A content-level selection in the text view (issue #114).
///
/// Addresses the rows a content-level Copy/Move/Delete operation acts
/// on: an inclusive range of [`TextDiffView::merged_rows`] indices plus
/// the side whose lines the range covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSelection {
    /// Inclusive range of `merged_rows` indices the selection covers.
    pub rows: (usize, usize),
    /// Side the operation reads its lines from.
    pub side: TextSide,
}

impl TextSelection {
    /// Number of merged rows covered by the selection.
    pub fn row_count(&self) -> usize {
        self.rows.1 - self.rows.0 + 1
    }

    /// Whether the selection covers more than one row.
    pub fn is_multi_row(&self) -> bool {
        self.rows.0 != self.rows.1
    }
}

bitflags::bitflags! {
    /// The chunk groups the text view displays.
    ///
    /// The show-mask mirrors [`DisplayFilters`] on the node level: one bit
    /// per row group derived from [`MergedRowStatus`]. A chunk whose bit is
    /// cleared drops out of the display list only; the diff model and any
    /// transfer or merge scope keep the hidden rows.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ChunkStatus: u8 {
        /// Runs of identical lines.
        const EQUAL = 1 << 0;
        /// Blocks with a changed line on both sides.
        const DIFFERENT = 1 << 1;
        /// Blocks with lines only on the left.
        const LEFT_ONLY = 1 << 2;
        /// Blocks with lines only on the right.
        const RIGHT_ONLY = 1 << 3;
        /// Every group.
        const ALL = Self::EQUAL.bits() | Self::DIFFERENT.bits()
            | Self::LEFT_ONLY.bits() | Self::RIGHT_ONLY.bits();
    }
}

impl From<MergedRowStatus> for ChunkStatus {
    /// The display-filter group the rows of a merged row's chunk belong
    /// to.
    fn from(status: MergedRowStatus) -> Self {
        match status {
            MergedRowStatus::Same => Self::EQUAL,
            MergedRowStatus::Changed => Self::DIFFERENT,
            MergedRowStatus::Deleted => Self::LEFT_ONLY,
            MergedRowStatus::Inserted => Self::RIGHT_ONLY,
        }
    }
}

/// A chunk group whose visibility the View menu toggles in the text view.
///
/// The state is derived from the show-mask rather than stored, and the
/// left/right-only groups are the text-level counterparts of the folder
/// view's orphan sub-bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkFilter {
    /// Chunks of identical lines.
    Equal,
    /// Chunks with a changed line on both sides.
    Different,
    /// Chunks with lines only on the left.
    LeftOnly,
    /// Chunks with lines only on the right.
    RightOnly,
}

impl ChunkFilter {
    /// All chunk groups, in the order the filter panel lists them.
    pub const ALL: [Self; 4] = [
        Self::Equal,
        Self::Different,
        Self::LeftOnly,
        Self::RightOnly,
    ];

    /// The show-mask bit this toggle controls.
    pub fn mask(self) -> ChunkStatus {
        match self {
            Self::Equal => ChunkStatus::EQUAL,
            Self::Different => ChunkStatus::DIFFERENT,
            Self::LeftOnly => ChunkStatus::LEFT_ONLY,
            Self::RightOnly => ChunkStatus::RIGHT_ONLY,
        }
    }

    /// Whether the given show-mask currently displays this chunk group.
    pub fn is_shown(self, show_chunks: ChunkStatus) -> bool {
        show_chunks.contains(self.mask())
    }

    /// The show-mask after toggling this group.
    pub fn toggle(self, show_chunks: ChunkStatus) -> ChunkStatus {
        if self.is_shown(show_chunks) {
            show_chunks.difference(self.mask())
        } else {
            show_chunks.union(self.mask())
        }
    }
}

/// Build the display list of the merged rows under a chunk show-mask.
///
/// Returns the display→model map (the model index of every visible row, in
/// model order) and the model→display map (`None` for a hidden row). The
/// model itself is untouched: filtering only decides which rows the view
/// renders and navigates.
fn display_rows(
    merged_rows: &[MergedDiffRow],
    show_chunks: ChunkStatus,
) -> (Vec<usize>, Vec<Option<usize>>) {
    let mut to_model = Vec::with_capacity(merged_rows.len());
    let mut to_display = Vec::with_capacity(merged_rows.len());
    for (model, row) in merged_rows.iter().enumerate() {
        let shown = show_chunks.contains(ChunkStatus::from(row.status));
        to_display.push(shown.then_some(to_model.len()));
        if shown {
            to_model.push(model);
        }
    }
    (to_model, to_display)
}

/// Text diff state: the diff result plus the derived display model.
pub struct TextDiffView {
    /// Text diff result, or `None` while loading.
    pub text_diff: Option<TextDiff>,
    /// Aligned side-by-side rows derived from [`Self::text_diff`]: the row
    /// model that content-level operations address. What the view renders
    /// and navigates is the filtered projection of these rows, the display
    /// list (see [`Self::display_rows`]).
    ///
    /// Always in sync with the diff; replace the diff only through
    /// [`Self::set_text_diff`] to preserve the invariant.
    pub merged_rows: Vec<MergedDiffRow>,
    /// The chunk groups the view displays (see [`ChunkStatus`]).
    ///
    /// Display-only state: hidden rows stay in [`Self::merged_rows`] and
    /// in the diff, so transfers, diff-group navigation and the report keep
    /// seeing the full model.
    pub show_chunks: ChunkStatus,
    /// The display list: display index → index into [`Self::merged_rows`].
    ///
    /// Rebuilt whenever the diff or [`Self::show_chunks`] changes (see
    /// [`Self::rebuild_display_rows`]); with the full mask it is the
    /// identity, so an unfiltered view pays nothing but a copy.
    display_rows: Vec<usize>,
    /// The reverse display list: model index → display index, `None` for a
    /// hidden row.
    display_index: Vec<Option<usize>>,
    /// Grammar used for syntax classification.
    pub grammar: Grammar,
    /// The compared contents and the rules the current diff was computed
    /// with (see [`TextSource`]).
    pub source: TextSource,
    /// Bumped on every replacement of [`Self::text_diff`]. `TextDiff`
    /// does not implement `PartialEq`, so this counter is the change
    /// signal the text view uses as its row-memoization key.
    pub revision: u64,
    /// Side a content-level operation (Copy/Move/Delete) acts on.
    pub content_side: TextSide,
    /// The staged content edit awaiting approval in the confirmation
    /// modal, `None` while no edit is pending.
    pub pending_text_op: Option<TextContentEdit>,
    /// One-line summary of the last patch export (or apply, Phase 2 of
    /// issue #94), shown once in the status bar. Cleared whenever the
    /// diff is replaced, so a stale notice never outlives the diff it
    /// describes; unlike the error path, which reports through the
    /// `AlertModal`. Modeled on [`DirView::operation_notice`].
    pub last_patch_result: Option<String>,
}

impl TextDiffView {
    /// Replace the diff and rebuild the derived [`Self::merged_rows`]
    /// model in one step, keeping the two in sync.
    pub fn set_text_diff(&mut self, text_diff: Option<TextDiff>) {
        self.merged_rows = text_diff
            .as_ref()
            .map_or_else(Vec::new, TextDiff::merged_rows);
        self.text_diff = text_diff;
        self.revision += 1;
        // The patch notice describes the diff it was set against; a fresh
        // comparison or re-run makes it stale.
        self.last_patch_result = None;
        self.rebuild_display_rows();
    }

    /// Rebuild the display list from the current [`Self::show_chunks`]
    /// mask.
    fn rebuild_display_rows(&mut self) {
        (self.display_rows, self.display_index) =
            display_rows(&self.merged_rows, self.show_chunks);
    }

    /// Number of rows the view currently displays.
    pub fn display_row_count(&self) -> usize {
        self.display_rows.len()
    }

    /// The display list itself: display index → index into
    /// [`Self::merged_rows`].
    ///
    /// The row view models read the merged rows through this map, so the
    /// rendered list and the navigation share one source of truth for what
    /// the mask shows.
    pub fn display_list(&self) -> &[usize] {
        &self.display_rows
    }

    /// The model row behind display index `display`, `None` when the mask
    /// hides it or the index is out of range.
    pub fn model_row(&self, display: usize) -> Option<usize> {
        self.display_rows.get(display).copied()
    }

    /// The display index of model row `model`, `None` while the mask hides
    /// it.
    pub fn display_row_of(&self, model: usize) -> Option<usize> {
        self.display_index.get(model).copied().flatten()
    }

    /// The display index of the first visible row at or after model row
    /// `model`, falling back to the last visible row. `None` when nothing
    /// is visible.
    pub fn display_row_at_or_after(&self, model: usize) -> Option<usize> {
        let display = self.display_rows.partition_point(|&m| m < model);
        let last = self.display_rows.len().checked_sub(1)?;
        Some(display.min(last))
    }

    /// Toggle one chunk group in the show-mask and rebuild the display
    /// list.
    pub fn toggle_chunk_filter(&mut self, filter: ChunkFilter) {
        self.show_chunks = filter.toggle(self.show_chunks);
        self.rebuild_display_rows();
    }

    /// Show every chunk group again, the `Show all` command.
    pub fn show_all_chunk_filters(&mut self) {
        self.show_chunks = ChunkStatus::ALL;
        self.rebuild_display_rows();
    }

    /// Replace the whole show-mask and rebuild the display list.
    ///
    /// The filter panel applies a draft mask in one step instead of
    /// toggling single groups, so the result never depends on the order
    /// the checkboxes were clicked in.
    pub fn set_chunk_filters(&mut self, show_chunks: ChunkStatus) {
        self.show_chunks = show_chunks;
        self.rebuild_display_rows();
    }

    /// Re-run the diff from the retained [`Self::source`] contents with
    /// the current rules, keeping [`Self::merged_rows`] in sync.
    pub fn recompare_with_rules(&mut self) {
        let settings = self.source.rules.compare_settings(&self.grammar);
        let diff =
            compare_texts(&self.source.left, &self.source.right, &settings);
        self.set_text_diff(Some(diff));
    }
}

/// View state shared by both session content types.
#[derive(Default)]
pub struct UiState {
    /// Selected row in the entry table.
    pub table_state: TableState,
    /// Anchor row of a mouse drag selection.
    ///
    /// While set, the selection covers the inclusive range between the
    /// anchor and the table cursor. Keyboard navigation always produces a
    /// single-row selection and clears it (see [`SessionView::set_cursor`]).
    pub selection_anchor: Option<usize>,
    /// Current input mode (owns the save-name buffer and the panel drafts).
    pub mode: SessionMode,
    /// Active session filter. `None` means no filter.
    pub name_filter: Option<SessionFilter>,
}

/// Monotonic counter assigning stable ids to sessions.
static NEXT_SESSION_ID: AtomicUsize = AtomicUsize::new(1);

impl SessionCore {
    /// Create the core for a session comparing `left` with `right`, deriving
    /// the tab title from the two endpoints.
    fn new(left: Endpoint, right: Endpoint) -> Self {
        let name = left.pair_title(&right);
        Self {
            id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            name,
            left,
            right,
        }
    }
}

impl SessionView {
    /// Create a new directory comparison session.
    pub fn new_dir_compare(
        left: Endpoint,
        right: Endpoint,
        compare_content: bool,
    ) -> Self {
        Self {
            core: SessionCore::new(left, right),
            content: SessionContent::Dir(DirView {
                comparison: None,
                comparison_revision: 0,
                content_matches: None,
                content_revision: 0,
                expanded: HashSet::new(),
                tree_revision: 0,
                compare_content,
                display: DisplayFilters::all(),
                pending_sync: None,
                sync_operation: SyncOperation::default(),
                operation_notice: None,
                warnings: Vec::new(),
                follow_links: None,
                copy_preserve_links: None,
                copy_preserve_mode: None,
                copy_preserve_timestamps: None,
            }),
            ui: UiState::default(),
        }
    }

    /// Create a new text comparison session.
    ///
    /// The merged row model is derived from the diff at construction, so
    /// the session always carries the exact rows its view renders.
    /// `source` must be the content `text_diff` was computed from, with
    /// the rules that produced it, so rule toggles can re-run the diff.
    pub fn new_text_compare(
        left: Endpoint,
        right: Endpoint,
        text_diff: TextDiff,
        grammar: Grammar,
        source: TextSource,
    ) -> Self {
        let merged_rows = text_diff.merged_rows();
        let show_chunks = ChunkStatus::ALL;
        let (display_rows, display_index) =
            display_rows(&merged_rows, show_chunks);
        Self {
            core: SessionCore::new(left, right),
            content: SessionContent::Text(TextDiffView {
                text_diff: Some(text_diff),
                merged_rows,
                show_chunks,
                display_rows,
                display_index,
                grammar,
                source,
                revision: 0,
                content_side: TextSide::default(),
                pending_text_op: None,
                last_patch_result: None,
            }),
            ui: UiState::default(),
        }
    }

    /// Return the directory comparison state, or `None` for a text session.
    pub fn dir(&self) -> Option<&DirView> {
        match &self.content {
            SessionContent::Dir(dir) => Some(dir),
            SessionContent::Text(_) => None,
        }
    }

    /// Return the directory comparison state mutably, or `None` for a text
    /// session.
    pub fn dir_mut(&mut self) -> Option<&mut DirView> {
        match &mut self.content {
            SessionContent::Dir(dir) => Some(dir),
            SessionContent::Text(_) => None,
        }
    }

    /// Return the text diff state, or `None` for a directory session.
    pub fn text(&self) -> Option<&TextDiffView> {
        match &self.content {
            SessionContent::Text(text) => Some(text),
            SessionContent::Dir(_) => None,
        }
    }

    /// Return the text diff state mutably, or `None` for a directory
    /// session.
    pub fn text_mut(&mut self) -> Option<&mut TextDiffView> {
        match &mut self.content {
            SessionContent::Text(text) => Some(text),
            SessionContent::Dir(_) => None,
        }
    }

    /// Set the directory comparison result and reset the table selection to
    /// the first row.
    ///
    /// `None` puts the session into the loading state, `Some(result)` shows
    /// a fresh comparison. The selection is reset in both cases so content
    /// and selection can never disagree; callers no longer pair the
    /// assignment with a manual `select(Some(0))`. A no-op on a text
    /// session, which has no directory comparison.
    pub fn set_comparison(&mut self, comparison: Option<DirComparison>) {
        if let Some(dir) = self.dir_mut() {
            // The warnings belong to the result being replaced; a reload
            // clears them together with the loading state.
            dir.warnings = comparison
                .as_ref()
                .map(|result| result.warnings.clone())
                .unwrap_or_default();
            dir.comparison = comparison;
            dir.comparison_revision += 1;
            // A fresh comparison invalidates a plan derived from the old
            // one; the modal cannot be open here, since the session is
            // busy until this task completes.
            dir.pending_sync = None;
            // It invalidates the content-scan results just the same:
            // entries may have changed and the scan that produced the
            // set is stale (issue #97, phase 4).
            dir.content_matches = None;
            // The notice describes what a previous sync did to the old
            // table; once the table is re-derived it no longer applies.
            dir.operation_notice = None;
            self.set_cursor(Some(0));
        }
    }

    /// Set a fresh directory comparison, keeping the selection on the entry
    /// it currently points at.
    ///
    /// Used after a transfer or a sync: the entry under the cursor usually
    /// still exists (its status merely changed), so the user keeps their
    /// place in the tree. Only when the entry is gone — removed by the
    /// transfer or hidden by the display filters — does the selection fall
    /// back to the first row, matching [`SessionView::set_comparison`]. The
    /// drag selection anchor is dropped either way.
    pub fn set_comparison_keeping_selection(
        &mut self,
        comparison: DirComparison,
    ) {
        // Capture the path before the assignment drops the entries the
        // selected row borrows from.
        let selected = self.selected_row().map(|row| row.rel_path);
        self.set_comparison(Some(comparison));
        let index =
            selected.as_deref().and_then(|path| self.row_index_of(path));
        self.set_cursor(Some(index.unwrap_or(0)));
    }

    /// Move the table cursor to `index` and drop the drag-selection anchor.
    ///
    /// Keyboard navigation and programmatic jumps always produce a
    /// single-row selection, so they must not leave a stale range behind.
    /// Mouse click/drag selection goes through the controller
    /// (`select_row`/`extend_selection`) instead, which manages the anchor.
    pub fn set_cursor(&mut self, index: Option<usize>) {
        self.ui.selection_anchor = None;
        self.ui.table_state.select(index);
    }

    /// The inclusive row range covered by a drag selection.
    ///
    /// `None` while there is no drag anchor — then only the selected row
    /// is highlighted (the table widget already marks it).
    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let selected = self.ui.table_state.selected()?;
        let anchor = self.ui.selection_anchor?;
        Some((anchor.min(selected), anchor.max(selected)))
    }

    /// The content-level selection of a text session (issue #114).
    ///
    /// The row range follows the [`SessionView::selection_range`] drag
    /// semantics: while a drag anchor is set, the selection spans
    /// anchor..=cursor; without one it covers only the cursor row.
    /// `None` for a directory session or while no row is selected.
    ///
    /// The cursor and the drag anchor are display indices; the returned
    /// range addresses model rows, since a content-level operation rewrites
    /// the merged model, not the filtered view. Rows hidden between two
    /// visible ones therefore stay inside the range, exactly as they do in
    /// an unfiltered selection.
    pub fn text_selection(&self) -> Option<TextSelection> {
        let text = self.text()?;
        let cursor = self.ui.table_state.selected()?;
        let rows = self.selection_range().unwrap_or((cursor, cursor));
        let first = text.model_row(rows.0)?;
        let last = text.model_row(rows.1)?;
        Some(TextSelection {
            rows: (first, last),
            side: text.content_side,
        })
    }

    /// Select the side a content-level operation acts on. A no-op on a
    /// directory session.
    pub fn set_text_content_side(&mut self, side: TextSide) {
        if let Some(text) = self.text_mut() {
            text.content_side = side;
        }
    }

    /// Return the tab title for this session.
    pub fn tab_title(&self) -> &str {
        &self.core.name
    }

    /// Number of table rows this session currently displays.
    ///
    /// Directory sessions show the visible tree rows; text sessions show one
    /// row per line of the merged side-by-side view. Navigation must clamp
    /// against this count, not against [`SessionView::visible_rows`],
    /// which is empty for text sessions.
    pub fn row_count(&self) -> usize {
        match &self.content {
            SessionContent::Dir(_) => self.visible_rows().len(),
            SessionContent::Text(text) => text.display_row_count(),
        }
    }

    /// Toggle a chunk group on the active text session and keep the cursor
    /// on a visible row.
    ///
    /// Hiding the chunk the cursor sits in moves it to the next visible row
    /// (or the last one), so the selection can never point at a row the
    /// view no longer renders. A silent no-op on a directory session.
    pub fn toggle_chunk_filter(&mut self, filter: ChunkFilter) {
        self.apply_chunk_filter(|text| text.toggle_chunk_filter(filter));
    }

    /// Show every chunk group on the active text session (see
    /// [`Self::toggle_chunk_filter`] for the cursor handling).
    pub fn show_all_chunk_filters(&mut self) {
        self.apply_chunk_filter(TextDiffView::show_all_chunk_filters);
    }

    /// Apply a chunk show-mask to the active text session (see
    /// [`Self::toggle_chunk_filter`] for the cursor handling).
    pub fn set_chunk_filters(&mut self, show_chunks: ChunkStatus) {
        self.apply_chunk_filter(|text| text.set_chunk_filters(show_chunks));
    }

    /// Change the chunk show-mask and snap the text cursor back onto the
    /// display list.
    fn apply_chunk_filter(&mut self, change: impl FnOnce(&mut TextDiffView)) {
        // The cursor is a display index, so capture the model row it
        // addresses *before* the mask changes the display list.
        let anchor = self.text().zip(self.ui.table_state.selected()).and_then(
            |(text, cursor)| {
                // A stale cursor beyond the model anchors on its last row.
                text.model_row(cursor)
                    .or_else(|| text.merged_rows.len().checked_sub(1))
            },
        );
        let Some(text) = self.text_mut() else {
            return;
        };
        change(text);
        let target =
            anchor.and_then(|model| text.display_row_at_or_after(model));
        self.set_cursor(target);
    }

    /// Return the visible tree rows: the filtered entries flattened
    /// depth-first, with a directory's children included while the
    /// directory is expanded.
    ///
    /// Empty for text sessions, which have no directory entries.
    pub fn visible_rows(&self) -> Vec<DirRow<'_>> {
        let Some(dir) = self.dir() else {
            return Vec::new();
        };
        let Some(comparison) = dir.comparison.as_ref() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        self.collect_rows(&comparison.entries, "", "", 0, &mut rows);
        rows
    }

    /// Recursively append the visible rows of one comparison level.
    ///
    /// The filters apply at every depth; a directory hidden by the name
    /// filter hides its whole subtree with it. The tree indicators are
    /// computed after filtering, so `└─` always marks the last *visible*
    /// sibling, exactly as in `cocomo-cli`'s tree rendering.
    ///
    /// `path_prefix` builds the rows' `/`-separated relative paths,
    /// `display_prefix` the accumulated box-drawing continuations
    /// (`│  ` / `   `).
    fn collect_rows<'a>(
        &self,
        entries: &'a [DirEntry],
        path_prefix: &str,
        display_prefix: &str,
        depth: usize,
        rows: &mut Vec<DirRow<'a>>,
    ) {
        let Some(dir) = self.dir() else {
            return;
        };
        let visible: Vec<&DirEntry> = entries
            .iter()
            .filter(|e| self.entry_visible(dir, path_prefix, e))
            .collect();
        let count = visible.len();
        for (i, entry) in visible.into_iter().enumerate() {
            // Box-drawing indicator and continuation, as in `cocomo-cli`:
            // the top-most level is flush left, deeper levels carry a
            // 3-character connector. Directories are marked with a `/`
            // suffix in the view model's consumer, not here.
            let (indicator, continuation) = if depth == 0 {
                ("", "")
            } else if i == count - 1 {
                ("\u{2514}\u{2500} ", "   ") // └─
            } else {
                ("\u{251c}\u{2500} ", "\u{2502}  ") // ├─ and │
            };
            let rel_path = if path_prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{path_prefix}/{}", entry.name)
            };
            let is_dir = entry.left.as_ref().is_some_and(|l| l.is_dir)
                || entry.right.as_ref().is_some_and(|r| r.is_dir);
            let expanded = is_dir && dir.expanded.contains(&rel_path);
            rows.push(DirRow {
                entry,
                rel_path: rel_path.clone(),
                depth,
                is_dir,
                expanded,
                tree_prefix: format!("{display_prefix}{indicator}"),
            });
            if expanded && let Some(sub) = entry.sub_entries.as_deref() {
                self.collect_rows(
                    &sub.entries,
                    &rel_path,
                    &format!("{display_prefix}{continuation}"),
                    depth + 1,
                    rows,
                );
            }
        }
    }

    /// Whether an entry passes the display, name and content filters.
    ///
    /// `path_prefix` is the entry's parent path relative to the
    /// comparison root (`""` at the top level), used to build the entry's
    /// relative path for the content-match lookup.
    fn entry_visible(
        &self,
        dir: &DirView,
        path_prefix: &str,
        entry: &DirEntry,
    ) -> bool {
        // Hide entries whose status is switched off in the display filters.
        if !dir.display.should_show(&entry.status) {
            return false;
        }

        // Hide dot-prefixed entries while the hidden group is switched
        // off. The check runs per entry while walking the tree, so a
        // hidden directory hides its whole subtree with it (like the name
        // filter, and the CLI's `--excl-hidden`).
        if !dir.display.show_hidden && entry.name.starts_with('.') {
            return false;
        }

        // Apply the session filter (compiled name tokens and criteria).
        if self
            .ui
            .name_filter
            .as_ref()
            .is_some_and(|f| !f.set.passes_entry(entry))
        {
            return false;
        }

        // Apply the content criterion from the completed scan's results
        // (issue #97, phase 4). While `content_matches` is `None` the
        // rule is not applied — either no content regex is set or the
        // scan is still running (the busy spinner tells the user). The
        // scan records matching files *and* their ancestor directories,
        // so a plain membership test keeps the path to each hit visible.
        if let Some(matches) = &dir.content_matches {
            let rel_path = if path_prefix.is_empty() {
                entry.name.as_str()
            } else {
                &format!("{path_prefix}/{}", entry.name)
            };
            if !matches.contains(rel_path) {
                return false;
            }
        }

        true
    }

    /// Per-status counts over the rows [`Self::visible_rows`] currently
    /// produces, or `None` while no comparison is loaded.
    ///
    /// Children of collapsed directories are not counted, so the numbers
    /// match the rows the tree actually shows (like the GUI's
    /// `AppState::visible_summary`). A directory excluded by a filter
    /// drops its whole subtree, exactly as in the tree view.
    pub fn visible_summary(&self) -> Option<StatusSummary> {
        let dir = self.dir()?;
        dir.comparison.as_ref()?;
        let mut summary = StatusSummary::default();
        for row in self.visible_rows() {
            summary.total += 1;
            if row.is_dir {
                summary.dirs += 1;
            } else {
                summary.files += 1;
            }
            match row.entry.status.summary_bucket() {
                SummaryBucket::Same => summary.same += 1,
                SummaryBucket::Different => summary.different += 1,
                SummaryBucket::Orphan => summary.orphans += 1,
            }
        }
        Some(summary)
    }

    /// The row under the table selection, `None` when nothing is selected
    /// or the selection is out of range.
    pub fn selected_row(&self) -> Option<DirRow<'_>> {
        let selected = self.ui.table_state.selected()?;
        self.visible_rows().into_iter().nth(selected)
    }

    /// Return the index of the row with the given relative path.
    pub fn row_index_of(&self, rel_path: &str) -> Option<usize> {
        self.visible_rows()
            .iter()
            .position(|row| row.rel_path == rel_path)
    }

    /// Expand every directory in the tree, recursively (View menu "expand
    /// all").
    ///
    /// The name and display filters are not consulted here; a directory
    /// hidden by a filter is still marked expanded and simply stays
    /// invisible until the filter changes.
    pub fn expand_all_dirs(&mut self) {
        let Some(dir) = self.dir_mut() else {
            return;
        };
        let Some(comparison) = &dir.comparison else {
            return;
        };
        let mut paths = Vec::new();
        Self::collect_dir_paths(&comparison.entries, "", &mut paths);
        let before = dir.expanded.len();
        dir.expanded.extend(paths);
        if dir.expanded.len() != before {
            dir.tree_revision += 1;
        }
    }

    /// Collapse every expanded directory (View menu "collapse all").
    pub fn collapse_all_dirs(&mut self) {
        let Some(dir) = self.dir_mut() else {
            return;
        };
        if !dir.expanded.is_empty() {
            dir.expanded.clear();
            dir.tree_revision += 1;
        }
    }

    /// Collect the `/`-separated relative paths of every directory in
    /// `entries` (and its subtrees) into `paths`. `prefix` is the parent's
    /// relative path (empty at the root).
    fn collect_dir_paths(
        entries: &[DirEntry],
        prefix: &str,
        paths: &mut Vec<String>,
    ) {
        for entry in entries {
            let is_dir = entry.left.as_ref().is_some_and(|l| l.is_dir)
                || entry.right.as_ref().is_some_and(|r| r.is_dir);
            if !is_dir {
                continue;
            }
            let rel_path = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{prefix}/{}", entry.name)
            };
            paths.push(rel_path.clone());
            if let Some(sub) = entry.sub_entries.as_deref() {
                Self::collect_dir_paths(&sub.entries, &rel_path, paths);
            }
        }
    }

    /// Resolve the transfer target for the current selection.
    ///
    /// Only a directory session has transfer targets: a text session
    /// compares two files as a whole, which the folder-view transfers are
    /// not meant to overwrite, so it resolves to `None`. For a directory
    /// session the target is the selected entry, or `None` when nothing is
    /// selected or the selected entry exists on neither side.
    pub fn transfer_target(&self) -> Option<TransferTarget> {
        let same_side = self.same_side();
        match &self.content {
            SessionContent::Dir(_) => {
                let row = self.selected_row()?;
                Self::dir_target(&row, same_side)
            }
            SessionContent::Text(_) => None,
        }
    }

    /// Resolve the transfer targets for the current selection.
    ///
    /// A drag-selected range transfers every row in it that exists on at
    /// least one side; without a drag anchor this is just the selected row
    /// (matching [`SessionView::transfer_target`]). Text sessions have no
    /// targets at all.
    pub fn transfer_targets(&self) -> Vec<TransferTarget> {
        let same_side = self.same_side();
        match &self.content {
            SessionContent::Dir(_) => {
                let selected = self.ui.table_state.selected();
                let Some((lo, hi)) = self
                    .selection_range()
                    .or_else(|| selected.map(|i| (i, i)))
                else {
                    return Vec::new();
                };
                let rows = self.visible_rows();
                if rows.is_empty() || lo >= rows.len() {
                    return Vec::new();
                }
                let hi = hi.min(rows.len() - 1);
                rows[lo..=hi]
                    .iter()
                    .filter_map(|row| Self::dir_target(row, same_side))
                    .collect()
            }
            SessionContent::Text(_) => Vec::new(),
        }
    }

    /// Whether both endpoints address the same root, so one delete removes
    /// an entry for both sides.
    fn same_side(&self) -> bool {
        self.core.left.same_provider(&self.core.right)
            && self.core.left.path() == self.core.right.path()
    }

    /// Build the transfer target for one visible directory row, `None`
    /// when the entry exists on neither side.
    fn dir_target(
        row: &DirRow<'_>,
        same_side: bool,
    ) -> Option<TransferTarget> {
        let entry = row.entry;
        let info = entry.left.as_ref().or(entry.right.as_ref())?;
        // Equal content has nothing to reconcile, so copy and move are
        // blocked for it (matching the GUI's `transfer_plan_for`); only a
        // status entirely within `EQUAL` counts, on both sides.
        let is_equal = entry.left.is_some()
            && entry.right.is_some()
            && entry.status.intersection(!DirEntryStatus::EQUAL).is_empty();
        Some(TransferTarget {
            name: entry.name.clone(),
            rel_path: info.path.clone(),
            is_dir: info.is_dir,
            has_left: entry.left.is_some(),
            has_right: entry.right.is_some(),
            same_side,
            name_conflict: entry.name_conflict,
            is_equal,
            note: entry
                .name_conflict
                .then_some("a file and a directory share this name"),
        })
    }

    /// Return the first row at or after `after + 1` whose displayed text
    /// contains `query` (case-insensitive), wrapping around at the end.
    ///
    /// Directory rows match on the entry name, text rows on either side's
    /// line content. This is the search model behind `/`; `None` when no
    /// row matches or the query is empty.
    pub fn find_row_matching(
        &self,
        query: &str,
        after: usize,
    ) -> Option<usize> {
        if query.is_empty() {
            return None;
        }
        let query = query.to_lowercase();
        let rows = self.row_count();
        if rows == 0 {
            return None;
        }
        let start = after.saturating_add(1);
        (0..rows)
            .map(|k| (start + k) % rows)
            .find(|&i| self.row_matches(i, &query))
    }

    /// Return whether the row at index `i` contains the lowercased `query`.
    fn row_matches(&self, i: usize, query: &str) -> bool {
        match &self.content {
            SessionContent::Dir(_) => self
                .visible_rows()
                .get(i)
                .is_some_and(|r| r.entry.name.to_lowercase().contains(query)),
            SessionContent::Text(text) => {
                // `i` is a display index; the search reads the model row
                // the display list maps it to.
                let Some(model) = text.model_row(i) else {
                    return false;
                };
                let Some(row) = text.merged_rows.get(model) else {
                    return false;
                };
                [row.left.as_ref(), row.right.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|line| line.content.to_lowercase().contains(query))
            }
        }
    }
}

/// Which row of the new-comparison prompt owns the keys.
///
/// `Tab` cycles the four rows in declaration order (issue #177): each
/// endpoint buffer is followed by its profile picker, so the fields of
/// one side stay together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NewSessionFocus {
    /// The left endpoint buffer.
    #[default]
    Left,
    /// The left profile picker.
    LeftProfile,
    /// The right endpoint buffer.
    Right,
    /// The right profile picker.
    RightProfile,
}

impl NewSessionFocus {
    /// The next row; `Tab` cycles through the four rows.
    pub fn next(self) -> Self {
        match self {
            Self::Left => Self::LeftProfile,
            Self::LeftProfile => Self::Right,
            Self::Right => Self::RightProfile,
            Self::RightProfile => Self::Left,
        }
    }

    /// Whether the keys address a profile picker rather than a text
    /// buffer: pickers are cycled with the arrow keys, not edited.
    pub fn is_profile_picker(self) -> bool {
        matches!(self, Self::LeftProfile | Self::RightProfile)
    }
}

/// The open new-comparison prompt's draft: the two endpoint buffers and
/// the two profile pickers.
///
/// Modeled on [`SessionMode::SaveSession`]: each buffer carries its own
/// cursor position (character index), and [`Self::focus`] decides which
/// row the editing keys address. Like [`AppState::session_browser`]
/// the prompt lives at app level, so it works on the welcome screen,
/// where no session could carry it.
///
/// Each side authenticates with `Auto` (no explicit profile: the resolver
/// auto-matches the store, the pre-picker behavior) or one stored profile
/// (issue #177). The pickers cycle through `Auto` plus the ids in
/// [`Self::available_profiles`]; local and zip inputs ignore the choice,
/// since they need no credentials.
#[derive(Clone, Debug, Default)]
pub struct NewSessionDraft {
    /// Left endpoint buffer (a path or URL).
    pub left: String,
    /// Cursor position (character index) within `left`.
    pub left_cursor: usize,
    /// Right endpoint buffer (a path or URL).
    pub right: String,
    /// Cursor position (character index) within `right`.
    pub right_cursor: usize,
    /// Profile id the left side authenticates with, `None` for `Auto`
    /// (resolver auto-matching).
    pub left_profile: Option<String>,
    /// Profile id the right side authenticates with, `None` for `Auto`.
    pub right_profile: Option<String>,
    /// Ids of the stored profiles the pickers cycle through (sorted);
    /// seeded when the prompt opens. An unreadable store leaves this
    /// empty, so only `Auto` remains on both sides.
    pub available_profiles: Vec<String>,
    /// Which row owns the editing keys.
    pub focus: NewSessionFocus,
    /// Whether a submission is still resolving. `Enter` is ignored while
    /// this is set, so a double press cannot open two sessions.
    pub resolving: bool,
}

impl NewSessionDraft {
    /// Cycles the profile choice of the focused picker: `forward` walks
    /// the choices `Auto` → first id → … → `Auto`, wrapping at both
    /// ends. Keys on a text row do nothing.
    pub fn cycle_profile(&mut self, forward: bool) {
        let current = match self.focus {
            NewSessionFocus::LeftProfile => &mut self.left_profile,
            NewSessionFocus::RightProfile => &mut self.right_profile,
            _ => return,
        };
        // The choices are `Auto` at index 0 and every stored id after it;
        // a selected id that is no longer stored (a profile deleted since
        // the prompt opened) counts as `Auto`.
        let choices = self.available_profiles.len() + 1;
        let index = current
            .as_ref()
            .and_then(|id| {
                self.available_profiles
                    .iter()
                    .position(|stored| stored == id)
            })
            .map_or(0, |i| i + 1);
        let next = if forward {
            (index + 1) % choices
        } else {
            (index + choices - 1) % choices
        };
        *current = next
            .checked_sub(1)
            .map(|i| self.available_profiles[i].clone());
    }
}

/// Which line of the profile modal is shown (issue #96).
///
/// The three lines share one modal slot: the list of stored profiles is
/// the home line, the editor opens over it, and the delete confirmation
/// opens over the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfilesPage {
    /// The stored profiles.
    List,
    /// A new or existing profile being edited.
    Editor,
    /// The delete confirmation for the selected profile.
    ConfirmDelete,
}

/// Which editor row owns the editing keys (issue #96).
///
/// The rows are the id row, the provider row, the provider's fields,
/// and, for providers with a secret, two rows per secret (its name and
/// its masked value); `Tab`/`Down`/`Up` cycle through them. Text
/// editing keys belong to the focused field and never reach the keymap,
/// so the provider row and the Bool switches are the only rows the
/// arrow keys adjust.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileEditorFocus {
    /// The id row owns the keys (editable for a new profile only).
    Id,
    /// The provider row owns the keys; the arrow keys cycle the kind.
    Provider,
    /// The field with this index among the provider's fields.
    Field(usize),
    /// The name row of the secret with this index owns the keys.
    SecretName(usize),
    /// The masked value row of the secret with this index owns the keys.
    SecretValue(usize),
}

/// One settings row of the profile editor.
#[derive(Clone, Debug)]
pub struct ProfileFieldDraft {
    /// The settings key this row writes (see
    /// [`cocomo_lib::profile::fields_for`]).
    pub key: &'static str,
    /// The row label.
    pub label: &'static str,
    /// The control kind; `Bool` rows render as a switch and cycle with
    /// the arrow keys instead of taking text.
    pub kind: cocomo_lib::profile::FieldKind,
    /// The current value. For `Bool` rows always `"true"` or `"false"`,
    /// mirroring how the store writes switches.
    pub value: String,
    /// The text cursor within `value` (ignored on `Bool` rows).
    pub cursor: usize,
}

/// One encrypted secret row of the profile editor (issue #179).
///
/// The name is the key the secret is stored under (`"password"`,
/// `"key_file"`, or an arbitrary user-chosen name); the value is
/// plaintext only while the editor is open and is never rendered or
/// logged in clear. Saving rebuilds the profile's whole secret set
/// from the rows, so editing a name renames the secret and deleting a
/// row deletes it.
#[derive(Clone)]
pub struct ProfileSecretDraft {
    /// The secret name.
    pub name: String,
    /// The text cursor within `name`.
    pub name_cursor: usize,
    /// The secret value ("" = unset); never rendered in clear.
    pub value: String,
    /// The text cursor within `value`.
    pub cursor: usize,
}

impl fmt::Debug for ProfileSecretDraft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Show the name but never the value, like the lib's secrets Debug.
        f.debug_struct("ProfileSecretDraft")
            .field("name", &self.name)
            .field(
                "value",
                &format_args!("<{} chars>", self.value.chars().count()),
            )
            .finish()
    }
}

/// A new or edited connection profile (issue #96).
///
/// Mirrors [`NewSessionDraft`]: the modal is only mounted while
/// `AppState::profiles` holds an editor draft, so its exclusive input
/// layer routes the editing keys to the focused row. Editors load via
/// the decrypted store read, so the stored secrets carry through an
/// edit untouched until the user changes them.
#[derive(Clone, Debug)]
pub struct ProfileEditorDraft {
    /// The profile id. Immutable once the profile exists: the store
    /// keys everything (including the secret encryption) by id.
    pub id: String,
    /// The text cursor within `id` (0 while the profile exists, since
    /// the row is then read-only).
    pub id_cursor: usize,
    /// Whether `id` names a stored profile (`update` on save) or a new
    /// one (`add` on save).
    pub existing: bool,
    /// The provider kind, cycled with the arrow keys on its row.
    pub provider_type: cocomo_lib::ProviderType,
    /// The settings rows for `provider_type`, in field order. Changing
    /// the provider rebuilds them, carrying over same-key values.
    pub fields: Vec<ProfileFieldDraft>,
    /// The secret rows, shown for providers that have secrets. Saving
    /// writes exactly these rows (empty ones skipped), so deleting a
    /// row deletes the stored secret.
    pub secrets: Vec<ProfileSecretDraft>,
    /// Which row owns the editing keys.
    pub focus: ProfileEditorFocus,
}

/// The open profile modal (issue #96).
///
/// Keeps the modal's page, list selection, editor draft, and pending
/// delete together so every transition is a controller mutation, like
/// the browser modals. `profiles` caches the store listing (rows,
/// selection, and delete all address it); it is reloaded after every
/// save or delete.
#[derive(Clone, Debug)]
pub struct ProfilesState {
    /// The store the modal manages (see [`ProfileManager`]).
    pub manager: crate::profiles::ProfileManager,
    /// The line the modal shows.
    pub page: ProfilesPage,
    /// Which list row is selected (0 for an empty list).
    pub selected: usize,
    /// The cached store listing, sorted by id.
    pub profiles: Vec<cocomo_lib::StoredProfile>,
    /// The editor draft while [`ProfilesPage::Editor`] is shown.
    pub editor: Option<ProfileEditorDraft>,
    /// An inline error above the current page (store failures shown in
    /// place, so the draft under an editor failure stays editable).
    pub error: Option<String>,
    /// The id awaiting the delete confirmation.
    pub pending_delete: Option<String>,
}

impl ProfilesState {
    /// Opens the modal on the list page with `manager`'s current
    /// listing.
    ///
    /// # Errors
    ///
    /// Returns a [`cocomo_lib::ProfileError`] variant when the store
    /// cannot be read, so the opener can report it instead of showing
    /// an empty list of the wrong file.
    pub fn new(
        manager: crate::profiles::ProfileManager,
    ) -> std::result::Result<Self, cocomo_lib::ProfileError> {
        let mut state = Self {
            manager,
            page: ProfilesPage::List,
            selected: 0,
            profiles: Vec::new(),
            editor: None,
            error: None,
            pending_delete: None,
        };
        state.reload()?;
        Ok(state)
    }

    /// Reloads the cached listing, keeping the selected profile (or
    /// clamping to the first row once it is gone).
    ///
    /// # Errors
    ///
    /// Returns a [`cocomo_lib::ProfileError`] variant when the store
    /// cannot be read; the previous listing stays visible then.
    pub fn reload(
        &mut self,
    ) -> std::result::Result<(), cocomo_lib::ProfileError> {
        let keep = self.selected_id().map(str::to_string);
        let mut profiles = self.manager.list()?;
        profiles.sort_by(|a, b| a.id.cmp(&b.id));
        self.profiles = profiles;
        self.selected = match keep {
            Some(id) => {
                self.profiles.iter().position(|p| p.id == id).unwrap_or(0)
            }
            None => 0,
        };
        Ok(())
    }

    /// The id of the selected list row, `None` for an empty list.
    pub fn selected_id(&self) -> Option<&str> {
        self.profiles
            .get(self.selected)
            .or_else(|| self.profiles.last())
            .map(|p| p.id.as_str())
    }
}

/// The secret names a profile editor suggests for `kind`, in the order
/// rows are seeded and named: the login secret the provider resolves
/// from, plus the private key SFTP can additionally store as a secret.
fn suggested_secret_names(
    kind: cocomo_lib::ProviderType,
) -> &'static [&'static str] {
    use cocomo_lib::ProviderType;
    match kind {
        ProviderType::Ftp | ProviderType::WebDav => &["password"],
        ProviderType::Sftp => &["password", "key_file"],
        _ => &[],
    }
}

impl ProfileEditorDraft {
    /// A draft for a new profile, with a row for every suggested
    /// secret name of `provider_type`.
    pub fn new(provider_type: cocomo_lib::ProviderType) -> Self {
        let mut draft = Self {
            id: String::new(),
            id_cursor: 0,
            existing: false,
            provider_type,
            fields: Vec::new(),
            secrets: Vec::new(),
            focus: ProfileEditorFocus::Id,
        };
        // `rebuild_fields` seeds the suggested secret rows as well.
        draft.rebuild_fields();
        draft
    }

    /// A draft editing the decrypted `profile`; the stored secrets
    /// carry through so saving without touching them keeps them.
    pub fn from_profile(profile: cocomo_lib::PlainProfile) -> Self {
        let id = profile.id.clone();
        let mut draft = Self::new(profile.provider_type);
        draft.id = id;
        draft.existing = true;
        for field in &mut draft.fields {
            if let Some(value) = profile.setting(field.key) {
                field.value = value.to_string();
            }
        }
        draft.secrets = profile
            .secrets
            .keys()
            .map(|name| ProfileSecretDraft {
                name: name.to_string(),
                name_cursor: 0,
                value: profile
                    .secrets
                    .get(name)
                    .unwrap_or_default()
                    .to_string(),
                cursor: 0,
            })
            .collect();
        draft.seed_suggested_secrets();
        draft
    }

    /// Whether the provider takes secrets at all (see
    /// [`cocomo_lib::profile::has_secret`]): its editor can add rows
    /// and gets the lib's suggested names seeded.
    pub fn has_secrets(&self) -> bool {
        cocomo_lib::profile::has_secret(self.provider_type)
    }

    /// Appends a row for every suggested secret name that has no row
    /// yet, so the editor always offers the provider's names without
    /// the user typing them.
    fn seed_suggested_secrets(&mut self) {
        if !self.has_secrets() {
            return;
        }
        for name in suggested_secret_names(self.provider_type) {
            if !self.secrets.iter().any(|s| s.name == *name) {
                self.secrets.push(ProfileSecretDraft {
                    name: (*name).to_string(),
                    name_cursor: 0,
                    value: String::new(),
                    cursor: 0,
                });
            }
        }
    }

    /// Appends a secret row named with the first suggested name that
    /// is still free (blank once they are all used, for an arbitrary
    /// name), focuses the new row, and returns whether the provider
    /// takes secrets at all.
    pub fn add_secret(&mut self) -> bool {
        if !self.has_secrets() {
            return false;
        }
        let name = suggested_secret_names(self.provider_type)
            .iter()
            .find(|n| !self.secrets.iter().any(|s| s.name == **n))
            .unwrap_or(&"")
            .to_string();
        let index = self.secrets.len();
        self.secrets.push(ProfileSecretDraft {
            name: name.clone(),
            name_cursor: name.chars().count(),
            value: String::new(),
            cursor: 0,
        });
        // A blank name gets the focus so the user can type it; a
        // suggested name skips ahead to the value.
        self.focus = if name.is_empty() {
            ProfileEditorFocus::SecretName(index)
        } else {
            ProfileEditorFocus::SecretValue(index)
        };
        true
    }

    /// Removes the secret row the focus sits on and moves the focus to
    /// the value row of the neighbouring secret (or back to the
    /// provider row once the last one is gone); `false` if the focus
    /// is not on a secret row.
    pub fn remove_secret(&mut self) -> bool {
        let index = match self.focus {
            ProfileEditorFocus::SecretName(i)
            | ProfileEditorFocus::SecretValue(i) => i,
            _ => return false,
        };
        if index >= self.secrets.len() {
            return false;
        }
        self.secrets.remove(index);
        self.focus = if self.secrets.is_empty() {
            ProfileEditorFocus::Provider
        } else if index == self.secrets.len() {
            ProfileEditorFocus::SecretValue(index - 1)
        } else {
            ProfileEditorFocus::SecretValue(index)
        };
        self.park_cursor();
        true
    }

    /// The first secret-name violation, or `None` when the rows can
    /// be saved: every row with a value needs a name and names must
    /// be unique. Blank rows are skipped (saving ignores them). The
    /// message names the offending secret but never carries a value.
    pub fn validate_secrets(&self) -> Option<String> {
        let mut names: Vec<&str> = Vec::new();
        for (i, secret) in self.secrets.iter().enumerate() {
            let name = secret.name.trim();
            if name.is_empty() {
                if secret.value.is_empty() {
                    continue;
                }
                return Some(format!(
                    "Secret #{} has a value but no name.",
                    i + 1
                ));
            }
            if names.contains(&name) {
                return Some(format!("Duplicate secret name `{name}`."));
            }
            names.push(name);
        }
        None
    }

    /// The number of editor rows: id and provider, plus the provider's
    /// fields, plus two rows per secret row (name and value).
    pub fn row_count(&self) -> usize {
        2 + self.fields.len() + 2 * self.secrets.len()
    }

    /// The index of the focused row in the editor's row list.
    fn focus_index(&self) -> usize {
        let secrets_start = 2 + self.fields.len();
        match self.focus {
            ProfileEditorFocus::Id => 0,
            ProfileEditorFocus::Provider => 1,
            ProfileEditorFocus::Field(i) => 2 + i,
            ProfileEditorFocus::SecretName(i) => secrets_start + 2 * i,
            ProfileEditorFocus::SecretValue(i) => secrets_start + 2 * i + 1,
        }
    }

    /// The row at index `i` of the editor's row list.
    fn focus_at(&self, i: usize) -> ProfileEditorFocus {
        let secrets_start = 2 + self.fields.len();
        if i < secrets_start {
            match i {
                0 => ProfileEditorFocus::Id,
                1 => ProfileEditorFocus::Provider,
                i => ProfileEditorFocus::Field(i - 2),
            }
        } else {
            let offset = i - secrets_start;
            if offset % 2 == 0 {
                ProfileEditorFocus::SecretName(offset / 2)
            } else {
                ProfileEditorFocus::SecretValue(offset / 2)
            }
        }
    }

    /// Moves the focus by `delta` rows, wrapping, and parks the text
    /// cursor at the end of the newly focused value.
    pub fn move_focus(&mut self, delta: isize) {
        let rows = self.row_count() as isize;
        if rows == 0 {
            self.focus = ProfileEditorFocus::Id;
            return;
        }
        let next =
            (self.focus_index() as isize + delta).rem_euclid(rows) as usize;
        self.focus = self.focus_at(next);
        self.park_cursor();
    }

    /// Parks the focused row's text cursor at the end of its value —
    /// the line-editor idiom for moving onto a row. `keys::edit_text`
    /// keeps the cursor in step while the row is edited.
    fn park_cursor(&mut self) {
        if let Some((value, cursor)) = self.focused_text_mut() {
            *cursor = value.chars().count();
        }
    }

    /// The text buffer and cursor of the focused row, `None` on rows
    /// that take no text (the provider row and Bool switches).
    pub fn focused_text_mut(&mut self) -> Option<(&mut String, &mut usize)> {
        match self.focus {
            ProfileEditorFocus::Id if !self.existing => {
                Some((&mut self.id, &mut self.id_cursor))
            }
            ProfileEditorFocus::Field(i) => match self.fields.get_mut(i) {
                Some(field)
                    if field.kind == cocomo_lib::profile::FieldKind::Text =>
                {
                    Some((&mut field.value, &mut field.cursor))
                }
                _ => None,
            },
            ProfileEditorFocus::SecretName(i) => self
                .secrets
                .get_mut(i)
                .map(|s| (&mut s.name, &mut s.name_cursor)),
            ProfileEditorFocus::SecretValue(i) => self
                .secrets
                .get_mut(i)
                .map(|s| (&mut s.value, &mut s.cursor)),
            _ => None,
        }
    }

    /// Whether the focused row is a `Bool` switch (arrow keys set it
    /// instead of editing text).
    pub fn focused_is_bool(&self) -> bool {
        matches!(
            self.focus,
            ProfileEditorFocus::Field(i)
                if matches!(self.fields.get(i).map(|f| f.kind), Some(cocomo_lib::profile::FieldKind::Bool { .. }))
        )
    }

    /// Sets the focused `Bool` row to `value` (ignored elsewhere).
    pub fn set_focused_bool(&mut self, value: bool) {
        if let ProfileEditorFocus::Field(i) = self.focus
            && let Some(field) = self.fields.get_mut(i)
            && matches!(
                field.kind,
                cocomo_lib::profile::FieldKind::Bool { .. }
            )
        {
            field.value = value.to_string();
        }
    }

    /// Rebuilds the settings rows for `provider_type`, carrying over
    /// the value of every same-key row; `Bool` rows start at the kind's
    /// resolver default.
    pub fn rebuild_fields(&mut self) {
        let previous = std::mem::take(&mut self.fields);
        self.fields = cocomo_lib::profile::fields_for(self.provider_type)
            .iter()
            .map(|spec| {
                let value = match spec.kind {
                    cocomo_lib::profile::FieldKind::Text => previous
                        .iter()
                        .find(|f| f.key == spec.key)
                        .map(|f| f.value.clone())
                        .unwrap_or_default(),
                    cocomo_lib::profile::FieldKind::Bool { default } => {
                        previous
                            .iter()
                            .find(|f| f.key == spec.key)
                            .map(|f| f.value.clone())
                            .filter(|v| v == "true" || v == "false")
                            .unwrap_or_else(|| default.to_string())
                    }
                };
                ProfileFieldDraft {
                    key: spec.key,
                    label: spec.label,
                    kind: spec.kind,
                    cursor: 0,
                    value,
                }
            })
            .collect();
        // Cycling onto a kind with secrets offers its suggested
        // secret rows; cycling off keeps any rows the draft already
        // has so their values are never silently dropped.
        self.seed_suggested_secrets();
        // Only a focus on a row that no longer exists needs to move
        // (rows are never dropped here, so this just clamps).
        if self.secrets.is_empty()
            && matches!(
                self.focus,
                ProfileEditorFocus::SecretName(_)
                    | ProfileEditorFocus::SecretValue(_)
            )
        {
            self.focus =
                ProfileEditorFocus::Field(self.fields.len().saturating_sub(1));
            self.park_cursor();
        }
    }

    /// The provider kind after cycling by `delta` through
    /// [`cocomo_lib::profile::KINDS`].
    pub fn provider_cycled(&self, delta: isize) -> cocomo_lib::ProviderType {
        let kinds = cocomo_lib::profile::KINDS;
        let current = kinds
            .iter()
            .position(|k| *k == self.provider_type)
            .unwrap_or(0);
        let next = (current as isize + delta).rem_euclid(kinds.len() as isize)
            as usize;
        kinds[next]
    }

    /// Builds the profile to write to the store: text values trimmed
    /// and skipped when empty (matching the GUI editor), bool values
    /// always written, and the non-empty secret rows collected into
    /// the profile's `PlainSecrets` (the store encrypts them on the
    /// way out). Saving writes exactly the named, valued rows, so a
    /// deleted row deletes the stored secret.
    pub fn to_profile(&self) -> cocomo_lib::PlainProfile {
        let mut profile =
            cocomo_lib::Profile::new(self.id.trim(), self.provider_type);
        for field in &self.fields {
            match field.kind {
                cocomo_lib::profile::FieldKind::Text => {
                    let value = field.value.trim();
                    if !value.is_empty() {
                        profile.set_setting(
                            field.key.to_string(),
                            value.to_string(),
                        );
                    }
                }
                cocomo_lib::profile::FieldKind::Bool { .. } => {
                    profile.set_setting(
                        field.key.to_string(),
                        field.value.clone(),
                    );
                }
            }
        }
        for secret in &self.secrets {
            let name = secret.name.trim();
            if name.is_empty() || secret.value.is_empty() {
                continue;
            }
            profile.secrets.set(name.to_string(), secret.value.clone());
        }
        profile
    }
}

/// Top-level application state.
///
/// Manages multiple [`SessionView`] instances as tabs and tracks which tab
/// is currently active.
#[derive(Default)]
pub struct AppState {
    /// All open session tabs.
    pub sessions: Vec<SessionView>,
    /// Index of the currently active tab.
    pub active_tab: usize,
    /// The open dropdown of the menu bar.
    ///
    /// `None` means no menu is open; `Some` selects the menu at
    /// `bar_index`, the highlighted dropdown item and, when set, the open
    /// submenu flyout below it. While a menu is open, the App shell routes
    /// navigation keys to [`crate::keys::KeyScope::Menu`] instead of the
    /// session scopes.
    pub menu: Option<crate::menu::MenuState>,
    /// The open session browser modal.
    ///
    /// `None` means the browser is closed; `Some` holds the saved-session
    /// names the browser lists, empty until the listing task fills them.
    /// The browser lives at app level (not in a session mode) so it works
    /// on the welcome screen, where no session could carry it.
    pub session_browser: Option<Vec<String>>,
    /// The open snapshot browser modal.
    ///
    /// `None` means the browser is closed; `Some` holds the snapshot
    /// listings the browser shows, empty until the listing task fills
    /// them. Like [`AppState::session_browser`] it lives at app level (not
    /// in a session mode) so it works on the welcome screen, where no
    /// session could carry it.
    pub snapshot_browser: Option<Vec<crate::snapshot_model::SnapshotListing>>,
    /// The open snapshot diff modal (issue #171).
    ///
    /// `None` means no comparison result is displayed; `Some` holds the
    /// [`SnapshotDiffView`] the modal renders: the compared snapshot's
    /// listing, the classification result, and the row selection. Like
    /// [`AppState::snapshot_browser`] it lives at app level so a
    /// comparison result survives closing the last tab.
    pub snapshot_diff: Option<crate::snapshot_model::SnapshotDiffView>,
    /// The open new-comparison prompt.
    ///
    /// `None` means the prompt is closed; `Some` holds the two endpoint
    /// buffers being typed. Like [`AppState::session_browser`] it lives at
    /// app level (not in a session mode) so it works on the welcome
    /// screen, where no session could carry it.
    pub new_session: Option<NewSessionDraft>,
    /// The open profile modal (issue #96).
    ///
    /// `None` means the modal is closed; `Some` holds the
    /// [`ProfilesState`]: page, list selection, and editor draft. Like
    /// [`AppState::session_browser`] it lives at app level so it works
    /// on the welcome screen, where no session could carry it.
    pub profiles: Option<ProfilesState>,
    /// Whether the bottom help bar is shown.
    ///
    /// Hidden by default so the main view area gets the row; toggled with
    /// `?` (see [`crate::keys::Cmd::ToggleHelp`]).
    pub show_help: bool,
    /// Whether the shortcut overlay is shown.
    ///
    /// A scrollable reference of every labelled keymap binding, rendered
    /// by the framework's `ShortcutInfoModal`. `F1` toggles it
    /// ([`crate::keys::Cmd::ToggleShortcuts`]); `Esc`, `F1` or a click
    /// close it. Unlike the help bar it works without an active session.
    pub show_shortcuts: bool,
    /// Top-level error message to display in an `AlertModal`.
    ///
    /// Set when an operation that cannot be attributed to a specific session
    /// fails (e.g. the initial comparison launched at startup).
    pub error_message: Option<String>,
    /// Labels of the background tasks currently in flight.
    ///
    /// `crate::controller::spawn_task` registers the label when it spawns a
    /// task and removes it again when the task finishes (success, failure,
    /// or aborted extraction), so a non-empty list means the UI is waiting
    /// on work it cannot cancel. The comparison views render
    /// [`AppState::busy_label`] as a spinner in their status bar.
    pub pending_tasks: Vec<&'static str>,
    /// Whether a `Ctrl+C` press is awaiting its confirming second press.
    ///
    /// The framework's automatic `Ctrl+C` exit is disabled; the App shell
    /// arms this flag on the first press and quits on the second (see
    /// `controller::request_quit`). While it is set, the shell renders a
    /// confirmation prompt that `Esc`, `Enter` or a click dismiss (see
    /// `controller::cancel_quit`).
    pub quit_armed: bool,
    /// The global `cp`-like copy defaults, shared by all sessions.
    ///
    /// Loaded from the `[copy]` section of the shared `config.toml` at
    /// startup (see [`cocomo_lib::copy_defaults`]); the Options menu
    /// toggles flip an entry and persist it through
    /// [`cocomo_lib::set_copy_defaults`]. A session's own overrides take
    /// precedence over these values (see
    /// [`DirView::resolved_copy_options`]).
    pub copy_options: CopyOptions,
    /// The global "Follow links" comparison default, shared by all
    /// sessions.
    ///
    /// Loaded from the `[compare]` section of the shared `config.toml` at
    /// startup (see [`cocomo_lib::compare_defaults`]); the Options menu
    /// toggle flips it and persists it through
    /// [`cocomo_lib::set_compare_defaults`]. A session's own override
    /// takes precedence over this value (see
    /// [`DirView::resolved_follow_links`]).
    pub follow_links: bool,
}

/// Global reactive application state, subscribed to via
/// `use_atom(&APP_STATE)`.
///
/// Declared as a module-level static so that the controller and background
/// tasks can read or mutate it without a `Hooks` handle (via `.get()` /
/// `.set()`). Components subscribe with `hooks.use_atom(&APP_STATE)` to
/// receive re-render notifications on writes; they only ever read it — every
/// mutation goes through a function in [`crate::controller`].
#[allow(dead_code)] // subscribed via use_atom in the root App component (Step 2).
pub(crate) static APP_STATE: Atom<AppState> = Atom::new(AppState::new);

impl AppState {
    /// Create a new, empty application state.
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            active_tab: 0,
            menu: None,
            session_browser: None,
            snapshot_browser: None,
            snapshot_diff: None,
            new_session: None,
            profiles: None,
            show_help: false,
            show_shortcuts: false,
            error_message: None,
            pending_tasks: Vec::new(),
            quit_armed: false,
            copy_options: CopyOptions::default(),
            follow_links: false,
        }
    }

    /// Whether any controller-spawned background task is still running.
    pub fn is_busy(&self) -> bool {
        !self.pending_tasks.is_empty()
    }

    /// Label of the most recently started pending task.
    ///
    /// This is what the status bars' busy indicator shows; when several
    /// tasks run concurrently the newest one owns the indicator.
    pub fn busy_label(&self) -> Option<&'static str> {
        self.pending_tasks.last().copied()
    }

    /// Add a session and switch to it.
    pub fn add_session(&mut self, session: SessionView) {
        self.sessions.push(session);
        self.active_tab = self.sessions.len() - 1;
    }

    /// Close the active tab.
    ///
    /// If there are other tabs, switch to the previous one (or the last one
    /// if the active tab was already the last). If this was the last tab,
    /// [`AppState::sessions`] becomes empty; the caller (event handler)
    /// detects this and triggers `exit()`.
    pub fn close_active(&mut self) {
        let len = self.sessions.len();
        if len == 0 {
            return;
        }

        self.sessions.remove(self.active_tab);

        if !self.sessions.is_empty() {
            // Clamp the active tab index.
            if self.active_tab >= self.sessions.len() {
                self.active_tab = self.sessions.len() - 1;
            }
        }
    }

    /// Switch to the next or previous tab.
    ///
    /// A positive `delta` moves forward; a negative `delta` moves backward.
    /// Wraps around at the boundaries.
    pub fn switch_tab(&mut self, delta: isize) {
        let len = self.sessions.len();
        if len <= 1 {
            return;
        }

        let delta = if delta == 0 { 1 } else { delta };
        self.active_tab = ((self.active_tab as isize + delta + len as isize)
            % len as isize) as usize;
    }

    /// Return a mutable reference to the active session, if any.
    pub fn active_mut(&mut self) -> Option<&mut SessionView> {
        self.sessions.get_mut(self.active_tab)
    }

    /// Return an immutable reference to the active session, if any.
    pub fn active(&self) -> Option<&SessionView> {
        self.sessions.get(self.active_tab)
    }

    /// The menu-bar view of the active session, `None` on the welcome
    /// screen (where the full bar is shown).
    pub fn menu_view(&self) -> Option<MenuView> {
        self.active().map(|s| MenuView::from_content(&s.content))
    }

    /// Return a reference to the session with the given stable id.
    ///
    /// Unlike [`AppState::active`], this survives tab switches: spawned async
    /// tasks capture a session id at spawn time and write their results
    /// back to the originating session.
    pub fn session(&self, id: usize) -> Option<&SessionView> {
        self.sessions.iter().find(|s| s.core.id == id)
    }

    /// Return a mutable reference to the session with the given stable id.
    pub fn session_mut(&mut self, id: usize) -> Option<&mut SessionView> {
        self.sessions.iter_mut().find(|s| s.core.id == id)
    }

    /// Return the index of the active tab.
    pub fn active_index(&self) -> usize {
        self.active_tab
    }

    /// Activate the tab at `index`, ignoring out-of-range indices.
    ///
    /// The tab bar's click handler addresses tabs by absolute position,
    /// unlike [`AppState::switch_tab`]'s relative delta.
    pub fn set_active_tab(&mut self, index: usize) {
        if index < self.sessions.len() {
            self.active_tab = index;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cocomo_lib::{
        DirComparison, DirEntry, DirEntryStatus, EntryInfo, LocalEndpoints,
        ScanWarning, TextCompareSettings, compare_texts,
    };

    use super::*;

    fn dir_session() -> SessionView {
        let local = LocalEndpoints::new();
        SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        )
    }

    fn comparison(entries: &[(&str, DirEntryStatus)]) -> DirComparison {
        DirComparison {
            entries: entries
                .iter()
                .map(|(name, status)| DirEntry {
                    name: (*name).to_string(),
                    status: *status,
                    left: None,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// A directory entry present on both sides, with an optional
    /// sub-comparison attached as its tree children.
    fn dir_entry(
        name: &str,
        status: DirEntryStatus,
        sub: Option<DirComparison>,
    ) -> DirEntry {
        let info = || EntryInfo {
            name: name.to_string(),
            path: name.to_string(),
            is_dir: true,
            ..Default::default()
        };
        DirEntry {
            name: name.to_string(),
            status,
            left: Some(info()),
            right: Some(info()),
            center: None,
            sub_entries: sub.map(Arc::new),
            name_conflict: false,
        }
    }

    /// A plain file entry present on both sides (no subtree).
    fn file_entry(name: &str, status: DirEntryStatus) -> DirEntry {
        let info = || EntryInfo {
            name: name.to_string(),
            path: name.to_string(),
            ..Default::default()
        };
        DirEntry {
            name: name.to_string(),
            status,
            left: Some(info()),
            right: Some(info()),
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    /// A nested tree for tree tests: dir `a` contains dir `a1` (with
    /// `deep.txt`) and `b.txt`; at the top level there is also `top2.txt`.
    fn nested_tree() -> Vec<DirEntry> {
        let a1 = dir_entry(
            "a1",
            DirEntryStatus::LeftNewer,
            Some(comparison(&[("deep.txt", DirEntryStatus::Equal)])),
        );
        let mut a_sub = comparison(&[("b.txt", DirEntryStatus::Equal)]);
        a_sub.entries.insert(0, a1);
        let mut entries =
            vec![dir_entry("a", DirEntryStatus::LeftNewer, Some(a_sub))];
        entries.extend(
            comparison(&[("top2.txt", DirEntryStatus::Equal)]).entries,
        );
        entries
    }

    #[test]
    fn set_comparison_resets_selection() {
        let mut session = dir_session();
        session.ui.table_state.select(Some(7));
        session.set_comparison(Some(comparison(&[(
            "a",
            DirEntryStatus::LeftNewer,
        )])));
        assert!(session.dir().unwrap().comparison.is_some());
        assert_eq!(session.ui.table_state.selected(), Some(0));

        // The loading state resets the selection, too.
        session.ui.table_state.select(Some(3));
        session.set_comparison(None);
        assert!(session.dir().unwrap().comparison.is_none());
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn set_comparison_keeping_selection_stays_on_the_entry() {
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[
            ("a", DirEntryStatus::LeftOrphan),
            ("b", DirEntryStatus::LeftNewer),
            ("c", DirEntryStatus::RightOrphan),
        ])));
        session.set_cursor(Some(1));

        // After the transfer the entry is still there, only its status
        // changed, so the selection follows it instead of jumping to row 0.
        session.set_comparison_keeping_selection(comparison(&[
            ("a", DirEntryStatus::LeftOrphan),
            ("b", DirEntryStatus::Equal),
            ("c", DirEntryStatus::RightOrphan),
        ]));
        assert_eq!(session.ui.table_state.selected(), Some(1));
        assert_eq!(session.selected_row().unwrap().entry.name, "b");
    }

    #[test]
    fn set_comparison_keeping_selection_tracks_a_moved_row() {
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[
            ("a", DirEntryStatus::LeftOrphan),
            ("b", DirEntryStatus::LeftNewer),
            ("c", DirEntryStatus::RightOrphan),
        ])));
        session.set_cursor(Some(2));

        // The entry above the selection disappears from the view (here by
        // being filtered out), shifting the selected entry up one row.
        session
            .dir_mut()
            .unwrap()
            .display
            .show_statuses
            .remove(DirEntryStatus::EQUAL);
        session.set_comparison_keeping_selection(comparison(&[
            ("a", DirEntryStatus::Equal),
            ("b", DirEntryStatus::LeftNewer),
            ("c", DirEntryStatus::RightOrphan),
        ]));
        assert_eq!(session.ui.table_state.selected(), Some(1));
        assert_eq!(session.selected_row().unwrap().entry.name, "c");
    }

    #[test]
    fn set_comparison_keeping_selection_falls_back_when_entry_is_gone() {
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[
            ("a", DirEntryStatus::LeftNewer),
            ("b", DirEntryStatus::LeftOrphan),
        ])));
        session.set_cursor(Some(1));
        session.ui.selection_anchor = Some(0);

        // A deleted (or filtered-out) entry leaves nothing to keep: the
        // selection falls back to the first row and the stale drag anchor
        // is dropped.
        session.set_comparison_keeping_selection(comparison(&[
            ("a", DirEntryStatus::LeftNewer),
            ("c", DirEntryStatus::RightOrphan),
        ]));
        assert_eq!(session.ui.table_state.selected(), Some(0));
        assert_eq!(session.ui.selection_anchor, None);
    }

    #[test]
    fn set_comparison_clears_the_operation_notice() {
        let mut session = dir_session();
        session.dir_mut().unwrap().operation_notice =
            Some("sync skipped: 2 newer on target".to_string());

        // Any fresh comparison invalidates the notice of the previous
        // sync run, whichever path replaces the table.
        session.set_comparison(Some(comparison(&[])));
        assert_eq!(session.dir().unwrap().operation_notice, None);

        session.dir_mut().unwrap().operation_notice =
            Some("sync skipped: 2 newer on target".to_string());
        session.set_comparison_keeping_selection(comparison(&[]));
        assert_eq!(session.dir().unwrap().operation_notice, None);
    }

    #[test]
    fn set_comparison_surfaces_warnings_and_sync_dedups_them() {
        let warning = ScanWarning {
            provider: "zip `a.zip`".to_string(),
            entry: "../evil\u{1b}[31m.txt".to_string(),
        };
        let mut with_warning = comparison(&[]);
        with_warning.warnings.push(warning.clone());

        let mut session = dir_session();
        session.set_comparison(Some(with_warning));
        let dir = session.dir().unwrap();
        assert_eq!(dir.warnings, vec![warning.clone()]);
        // Control characters in rejected entry names are escaped.
        let notice = dir.warning_notice().unwrap();
        assert!(
            notice.starts_with("warning: ")
                && notice.contains("zip `a.zip`")
                && notice.contains("../evil\\e[31m.txt")
                && !notice.contains('\u{1b}')
        );

        // A sync run reporting the same warning adds no duplicate.
        session
            .dir_mut()
            .unwrap()
            .add_warnings(vec![warning.clone()]);
        assert_eq!(session.dir().unwrap().warnings.len(), 1);
        session.dir_mut().unwrap().add_warnings(vec![ScanWarning {
            provider: "zip `a.zip`".to_string(),
            entry: "b/../../evil2.txt".to_string(),
        }]);
        assert_eq!(session.dir().unwrap().warnings.len(), 2);
        assert!(
            session
                .dir()
                .unwrap()
                .warning_notice()
                .unwrap()
                .starts_with("warnings (2): ")
        );

        // Reloading clears the warnings with the old result.
        session.set_comparison(None);
        assert!(session.dir().unwrap().warnings.is_empty());
        assert_eq!(session.dir().unwrap().warning_notice(), None);
    }

    #[test]
    fn content_guards_separate_dir_and_text_sessions() {
        let local = LocalEndpoints::new();
        // The `SessionContent` variant is the sole source of truth for the
        // session type: the accessors and `set_comparison` respect it, so
        // no dir-only state exists on a text session (and vice versa).
        let dir = dir_session();
        assert!(dir.dir().is_some());
        assert!(dir.text().is_none());
        assert!(dir.content.is_dir());

        let mut text = SessionView::new_text_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            TextDiff::default(),
            Grammar::plain_text(),
            TextSource::default(),
        );
        assert!(text.text().is_some());
        assert!(text.dir().is_none());
        assert!(text.content.is_text());
        assert!(text.visible_rows().is_empty());

        // `set_comparison` is a no-op on a text session.
        text.set_comparison(Some(comparison(&[(
            "a",
            DirEntryStatus::LeftNewer,
        )])));
        assert!(text.dir().is_none());
    }

    #[test]
    fn sync_confirm_is_not_an_editing_mode() {
        // The confirmation modal owns the keys through its own exclusive
        // input layer, not through a text-entry mode guard, so `is_editing`
        // must stay `false` (mirroring `Transfer`).
        assert!(!SessionMode::SyncConfirm.is_editing());
    }

    #[test]
    fn save_overwrite_is_not_an_editing_mode() {
        // The overwrite prompt owns the keys through its own exclusive
        // input layer; the name buffer it carries is fixed, not editable
        // (changing the name returns to `SaveSession`).
        assert!(
            !SessionMode::SaveOverwrite {
                name: "demo".into()
            }
            .is_editing()
        );
    }

    #[test]
    fn new_session_focus_starts_on_the_left_buffer() {
        // The four rows are cycled with `next` (see the cycle test); the
        // default lands on the left endpoint buffer and only the profile
        // rows are pickers.
        assert_eq!(NewSessionFocus::default(), NewSessionFocus::Left);
        assert!(!NewSessionFocus::Left.is_profile_picker());
        assert!(NewSessionFocus::LeftProfile.is_profile_picker());
        assert!(!NewSessionFocus::Right.is_profile_picker());
        assert!(NewSessionFocus::RightProfile.is_profile_picker());
    }

    #[test]
    fn the_new_session_prompt_starts_closed_with_empty_buffers() {
        let app = AppState::new();
        assert!(app.new_session.is_none());
        let draft = NewSessionDraft::default();
        assert!(draft.left.is_empty());
        assert!(draft.right.is_empty());
        assert_eq!(draft.focus, NewSessionFocus::Left);
        assert!(!draft.resolving);
    }

    #[test]
    fn visible_rows_applies_display_and_name_filters() {
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[
            ("alpha", DirEntryStatus::Equal),
            ("Beta", DirEntryStatus::LeftNewer),
            ("gamma", DirEntryStatus::LeftOrphan),
        ])));
        assert_eq!(session.visible_rows().len(), 3);

        session
            .dir_mut()
            .unwrap()
            .display
            .show_statuses
            .remove(DirEntryStatus::EQUAL);
        assert_eq!(session.visible_rows().len(), 2);

        // The session filter combines with the display filters; `re:^B`
        // keeps the old starts-with semantics (globs are case-sensitive).
        session.ui.name_filter = Some(
            FilterDef {
                pattern: "re:^B".into(),
                ..Default::default()
            }
            .compile()
            .expect("token compiles"),
        );
        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["Beta"]);
    }

    #[test]
    fn visible_rows_applies_include_and_exclude_tokens() {
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[
            ("keep.txt", DirEntryStatus::Equal),
            ("skip.log", DirEntryStatus::Equal),
            ("notes.txt", DirEntryStatus::Equal),
        ])));
        session.ui.name_filter = Some(
            FilterDef {
                pattern: "*.txt !skip.*".into(),
                ..Default::default()
            }
            .compile()
            .expect("tokens compile"),
        );
        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["keep.txt", "notes.txt"]);
    }

    /// A session filter carrying only a content regex (issue #97,
    /// phase 4).
    fn content_filter(regex: &str) -> SessionFilter {
        FilterDef {
            content: Some(regex.to_owned()),
            ..Default::default()
        }
        .compile()
        .expect("content regex compiles")
    }

    #[test]
    fn content_gate_hides_entries_without_a_match() {
        let mut session = dir_session();
        let sub = comparison(&[("hit.txt", DirEntryStatus::Equal)]);
        session.set_comparison(Some(DirComparison {
            entries: vec![
                dir_entry("sub", DirEntryStatus::LeftNewer, Some(sub)),
                file_entry("top.txt", DirEntryStatus::Equal),
                file_entry("miss.txt", DirEntryStatus::Equal),
            ],
            ..Default::default()
        }));
        session.ui.name_filter = Some(content_filter("TODO"));
        session.dir_mut().unwrap().expanded.insert("sub".into());

        // While the scan is pending (`content_matches` is `None`) the
        // content rule is not applied: every row stays visible.
        assert_eq!(session.visible_rows().len(), 4);

        // A finished scan keeps only matched files and the ancestors
        // the scan marked for them.
        let all = session.visible_rows().len();
        session.dir_mut().unwrap().set_content_matches(Some(
            ["sub", "sub/hit.txt"]
                .into_iter()
                .map(String::from)
                .collect(),
        ));
        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["sub", "hit.txt"]);
        // Clearing the matches lifts the gate again.
        session.dir_mut().unwrap().set_content_matches(None);
        assert_eq!(session.visible_rows().len(), all);
    }

    #[test]
    fn content_gate_hides_a_whole_subtree_of_misses() {
        let mut session = dir_session();
        let sub = comparison(&[("miss.txt", DirEntryStatus::Equal)]);
        session.set_comparison(Some(DirComparison {
            entries: vec![dir_entry(
                "sub",
                DirEntryStatus::LeftNewer,
                Some(sub),
            )],
            ..Default::default()
        }));
        session.ui.name_filter = Some(content_filter("TODO"));
        session.dir_mut().unwrap().expanded.insert("sub".into());
        // The scan found nothing in the subtree, so neither the
        // directory nor its children are marked.
        session
            .dir_mut()
            .unwrap()
            .set_content_matches(Some(Default::default()));
        assert!(session.visible_rows().is_empty());
    }

    #[test]
    fn set_comparison_clears_content_matches() {
        // Recompare, reload and swap all run through `set_comparison`,
        // so one clearing point covers them (issue #97, phase 4).
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[(
            "a.txt",
            DirEntryStatus::Equal,
        )])));
        session.dir_mut().unwrap().set_content_matches(Some(
            ["a.txt"].into_iter().map(String::from).collect(),
        ));
        session.set_comparison(Some(comparison(&[])));
        assert!(session.dir().unwrap().content_matches.is_none());
    }

    #[test]
    fn set_content_matches_bumps_the_revision() {
        let mut session = dir_session();
        let revision = session.dir().unwrap().content_revision;
        session
            .dir_mut()
            .unwrap()
            .set_content_matches(Some(Default::default()));
        assert_eq!(session.dir().unwrap().content_revision, revision + 1);
        session.dir_mut().unwrap().set_content_matches(None);
        assert_eq!(session.dir().unwrap().content_revision, revision + 2);
    }

    #[test]
    fn filter_def_tokens_stay_lossless() {
        let def = FilterDef {
            pattern: "*.txt !skip.*".into(),
            rules: vec!["re:^a".into()],
            ..Default::default()
        };
        // Tokens never contain whitespace, so joining and re-splitting is
        // lossless and the panel can seed one field from the whole def.
        assert_eq!(def.tokens(), "*.txt !skip.* re:^a");
        let reseeded = FilterDef {
            pattern: def.tokens(),
            ..Default::default()
        };
        assert!(reseeded.compile().is_some());
        // An empty def is the absence of a filter, not a filter that
        // matches nothing.
        assert!(FilterDef::default().compile().is_none());
    }

    #[test]
    fn file_type_names_round_trip() {
        for file_type in [
            FileTypeFilter::All,
            FileTypeFilter::Files,
            FileTypeFilter::Dirs,
            FileTypeFilter::Symlinks,
        ] {
            assert_eq!(
                file_type_from_name(file_type_name(file_type)),
                file_type
            );
        }
    }

    #[test]
    fn has_extra_criteria_detects_every_non_name_criterion() {
        assert!(!FilterDef::default().has_extra_criteria());
        // Name tokens alone are reported by the status glyphs already.
        let name_only = FilterDef {
            pattern: "*.rs".into(),
            ..Default::default()
        };
        assert!(!name_only.has_extra_criteria());
        let cases = [
            FilterDef {
                file_type: FileTypeFilter::Files,
                ..Default::default()
            },
            FilterDef {
                ignore_system: true,
                ..Default::default()
            },
            FilterDef {
                size_min: Some(1),
                ..Default::default()
            },
            FilterDef {
                size_max: Some(10),
                ..Default::default()
            },
            FilterDef {
                date_after: Some(chrono::Utc::now()),
                ..Default::default()
            },
            FilterDef {
                date_before: Some(chrono::Utc::now()),
                ..Default::default()
            },
            FilterDef {
                content: Some("TODO".into()),
                ..Default::default()
            },
        ];
        for def in cases {
            assert!(def.has_extra_criteria(), "{def:?}");
        }
    }

    #[test]
    fn parse_sizes_accepts_open_and_closed_ranges() {
        assert_eq!(FilterDef::parse_sizes(""), Ok((None, None)));
        assert_eq!(
            FilterDef::parse_sizes("10k..500k"),
            Ok((Some(10 * 1024), Some(500 * 1024)))
        );
        assert_eq!(
            FilterDef::parse_sizes("..500k"),
            Ok((None, Some(500 * 1024)))
        );
        // A single number without `..` is the minimum only; unit suffixes
        // are binary (`K` = 1024).
        assert_eq!(FilterDef::parse_sizes("10"), Ok((Some(10), None)));
        assert_eq!(FilterDef::parse_sizes("1k.."), Ok((Some(1024), None)));
    }

    #[test]
    fn parse_sizes_rejects_invalid_ranges() {
        assert!(FilterDef::parse_sizes("abc").is_err());
        assert!(FilterDef::parse_sizes("5k..10").is_err());
        assert!(FilterDef::parse_sizes("..1k..2k").is_err());
    }

    #[test]
    fn size_text_round_trips_through_parse() {
        let def = FilterDef {
            size_min: Some(1024),
            size_max: Some(500 * 1024),
            ..Default::default()
        };
        assert_eq!(def.size_text(), "1.0K..500.0K");
        assert_eq!(
            FilterDef::parse_sizes(&def.size_text()),
            Ok((Some(1024), Some(500 * 1024)))
        );
        // One-sided and empty bounds round trip as well.
        let open = FilterDef {
            size_min: Some(10),
            ..Default::default()
        };
        assert_eq!(open.size_text(), "10B..");
        assert_eq!(
            FilterDef::parse_sizes(&open.size_text()),
            Ok((Some(10), None))
        );
        assert_eq!(
            FilterDef::parse_sizes(&FilterDef::default().size_text()),
            Ok((None, None))
        );
    }

    #[test]
    fn parse_dates_accepts_dates_and_timestamps() {
        let day = |text: &str| {
            chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
        };
        assert_eq!(FilterDef::parse_dates(""), Ok((None, None)));
        assert_eq!(
            FilterDef::parse_dates("2026-01-02..2026-03-04"),
            Ok((Some(day("2026-01-02")), Some(day("2026-03-04"))))
        );
        // Both ends are optional; a full RFC 3339 timestamp is accepted.
        let (after, before) =
            FilterDef::parse_dates("2026-01-02T08:00:00Z..").unwrap();
        assert!(after.is_some());
        assert_eq!(before, None);
        // A plain date seeds the other helper too.
        let (after, before) = FilterDef::parse_dates("2026-05-06").unwrap();
        assert_eq!(after, Some(day("2026-05-06")));
        assert_eq!(before, None);
    }

    #[test]
    fn parse_dates_rejects_invalid_ranges() {
        assert!(FilterDef::parse_dates("not-a-date").is_err());
        assert!(FilterDef::parse_dates("2026-03-04..2026-01-02").is_err());
    }

    #[test]
    fn date_text_round_trips_through_parse() {
        let midnight = |text: &str| {
            chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
        };
        let def = FilterDef {
            date_after: Some(midnight("2026-01-02")),
            date_before: None,
            ..Default::default()
        };
        assert_eq!(def.date_text(), "2026-01-02..");
        assert_eq!(
            FilterDef::parse_dates(&def.date_text()),
            Ok((Some(midnight("2026-01-02")), None))
        );
        // A bound off midnight keeps its time through an RFC 3339 text.
        let timed = FilterDef {
            date_after: Some(
                DateTime::parse_from_rfc3339("2026-01-02T08:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            ..Default::default()
        };
        assert_eq!(
            FilterDef::parse_dates(&timed.date_text()).unwrap().0,
            timed.date_after
        );
    }

    #[test]
    fn cycle_file_type_wraps_in_display_order() {
        let mut draft = FilterDraft::default();
        assert_eq!(draft.file_type, FileTypeFilter::All);
        draft.cycle_file_type(1);
        assert_eq!(draft.file_type, FileTypeFilter::Files);
        draft.cycle_file_type(1);
        assert_eq!(draft.file_type, FileTypeFilter::Dirs);
        draft.cycle_file_type(1);
        assert_eq!(draft.file_type, FileTypeFilter::Symlinks);
        // The cycle wraps at both ends.
        draft.cycle_file_type(1);
        assert_eq!(draft.file_type, FileTypeFilter::All);
        draft.cycle_file_type(-1);
        assert_eq!(draft.file_type, FileTypeFilter::Symlinks);
    }

    #[test]
    fn system_row_toggles_the_draft_flag() {
        let mut draft = FilterDraft::default();
        assert!(draft.row_shown(FilterRow::System));
        draft.toggle_row(FilterRow::System);
        assert!(!draft.row_shown(FilterRow::System));
        draft.toggle_row(FilterRow::System);
        assert!(draft.row_shown(FilterRow::System));
    }

    #[test]
    fn visible_rows_hide_dot_entries_when_show_hidden_is_off() {
        let mut session = dir_session();
        let sub = comparison(&[("inner.txt", DirEntryStatus::Equal)]);
        session.set_comparison(Some(DirComparison {
            entries: vec![
                dir_entry(".cache", DirEntryStatus::Equal, Some(sub)),
                dir_entry(".dotfile", DirEntryStatus::Equal, None),
                dir_entry("plain.txt", DirEntryStatus::Equal, None),
            ],
            ..Default::default()
        }));
        assert_eq!(session.visible_rows().len(), 3);

        session.dir_mut().unwrap().display.show_hidden = false;
        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["plain.txt"]);

        // A hidden directory hides its whole subtree even when expanded.
        session.dir_mut().unwrap().expanded.insert(".cache".into());
        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["plain.txt"]);
    }

    #[test]
    fn visible_summary_counts_only_visible_rows() {
        let mut session = dir_session();
        let sub = comparison(&[
            ("same.txt", DirEntryStatus::Equal),
            ("newer.txt", DirEntryStatus::LeftNewer),
        ]);
        session.set_comparison(Some(DirComparison {
            entries: vec![
                dir_entry("sub", DirEntryStatus::LeftNewer, Some(sub)),
                DirEntry {
                    name: "loose.txt".into(),
                    status: DirEntryStatus::LeftOrphan,
                    left: None,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
            ],
            ..Default::default()
        }));
        // `sub` is collapsed: the summary counts only the two visible rows.
        assert_eq!(session.visible_rows().len(), 2);
        assert_eq!(
            session.visible_summary().unwrap(),
            StatusSummary {
                total: 2,
                dirs: 1,
                files: 1,
                same: 0,
                different: 1,
                orphans: 1,
            }
        );

        // Expanding `sub` brings its two children into the visible rows,
        // so the summary grows with them.
        session.dir_mut().unwrap().expanded.insert("sub".into());
        assert_eq!(session.visible_rows().len(), 4);
        assert_eq!(
            session.visible_summary().unwrap(),
            StatusSummary {
                total: 4,
                dirs: 1,
                files: 3,
                same: 1,
                different: 2,
                orphans: 1,
            }
        );

        // The status filter excludes whole subtrees: switching off the
        // different group drops `sub` and its two children.
        session
            .dir_mut()
            .unwrap()
            .display
            .show_statuses
            .remove(DirEntryStatus::DIFFERENT);
        assert_eq!(
            session.visible_summary().unwrap(),
            StatusSummary {
                total: 1,
                dirs: 0,
                files: 1,
                same: 0,
                different: 0,
                orphans: 1,
            }
        );
    }

    #[test]
    fn visible_summary_applies_hidden_and_name_filters() {
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[
            (".secret", DirEntryStatus::Equal),
            ("alpha", DirEntryStatus::LeftNewer),
            ("beta.txt", DirEntryStatus::LeftOrphan),
        ])));
        assert_eq!(session.visible_summary().unwrap().total, 3);

        session.dir_mut().unwrap().display.show_hidden = false;
        assert_eq!(session.visible_summary().unwrap().total, 2);

        session.ui.name_filter = Some(
            FilterDef {
                pattern: "alpha".into(),
                ..Default::default()
            }
            .compile()
            .expect("token compiles"),
        );
        assert_eq!(
            session.visible_summary().unwrap(),
            StatusSummary {
                total: 1,
                dirs: 0,
                files: 1,
                same: 0,
                different: 1,
                orphans: 0,
            }
        );
    }

    #[test]
    fn visible_summary_is_none_without_a_loaded_comparison() {
        let session = dir_session();
        assert!(session.visible_summary().is_none());
    }

    #[test]
    fn status_filter_umbrella_is_and_of_its_subs() {
        // A partial umbrella reads as unchecked; only the full bit pair
        // reads as shown.
        let partial = DirEntryStatus::all() - DirEntryStatus::RightNewer;
        assert!(!StatusFilter::Different.is_shown(partial));
        assert!(StatusFilter::LeftNewer.is_shown(partial));
        assert!(!StatusFilter::RightNewer.is_shown(partial));
        assert!(StatusFilter::Equal.is_shown(partial));

        // Toggling the umbrella sets/clears both sub-bits at once.
        let off = StatusFilter::Different.toggle(DirEntryStatus::all());
        assert!(!StatusFilter::LeftNewer.is_shown(off));
        assert!(!StatusFilter::RightNewer.is_shown(off));
        assert_eq!(StatusFilter::Different.toggle(off), DirEntryStatus::all());

        // Toggling a sub-bit flips one bit; the umbrella state falls out
        // of the AND over the children.
        let one_off = StatusFilter::RightNewer.toggle(DirEntryStatus::all());
        assert!(StatusFilter::LeftNewer.is_shown(one_off));
        assert!(
            !StatusFilter::Orphans
                .toggle(DirEntryStatus::all())
                .intersects(DirEntryStatus::ORPHAN)
        );
    }

    #[test]
    fn filter_draft_rows_toggle_the_draft_consistently() {
        let mut draft = FilterDraft::default();
        assert!(draft.row_shown(FilterRow::Hidden));
        for row in FilterRow::DIR_ROWS {
            assert!(draft.row_shown(row), "row {row:?} starts shown");
        }
        for row in FilterRow::TEXT_ROWS {
            assert!(draft.row_shown(row), "row {row:?} starts shown");
        }

        // The hidden row toggles the draft's hidden flag.
        draft.toggle_row(FilterRow::Hidden);
        assert!(!draft.show_hidden);

        // A sub-checkbox clears one bit and drags its umbrella's checked
        // state down with it (derived through `is_shown`).
        draft.toggle_row(FilterRow::Status(StatusFilter::RightOnly));
        assert!(!draft.row_shown(FilterRow::Status(StatusFilter::Orphans)));
        assert!(draft.row_shown(FilterRow::Status(StatusFilter::LeftOnly)));

        // Toggling the umbrella back on sets both sub-checkboxes.
        draft.toggle_row(FilterRow::Status(StatusFilter::Orphans));
        assert!(draft.row_shown(FilterRow::Status(StatusFilter::Orphans)));
        assert!(draft.row_shown(FilterRow::Status(StatusFilter::RightOnly)));

        // A chunk row toggles exactly its own chunk group.
        draft.toggle_row(FilterRow::Chunk(ChunkFilter::Equal));
        assert!(!draft.row_shown(FilterRow::Chunk(ChunkFilter::Equal)));
        assert!(draft.row_shown(FilterRow::Chunk(ChunkFilter::Different)));

        // The cursor wraps at both ends of the folder row list.
        draft.move_cursor(-1, FilterRow::DIR_ROWS.len());
        assert_eq!(draft.selected, FilterRow::DIR_ROWS.len() - 1);
        draft.move_cursor(1, FilterRow::DIR_ROWS.len());
        assert_eq!(draft.selected, 0);
        // … and at both ends of the shorter text row list.
        draft.move_cursor(-1, FilterRow::TEXT_ROWS.len());
        assert_eq!(draft.selected, FilterRow::TEXT_ROWS.len() - 1);
    }

    #[test]
    fn visible_rows_flatten_expanded_directories() {
        let mut session = dir_session();
        let sub = comparison(&[("child.txt", DirEntryStatus::Equal)]);
        session.set_comparison(Some(DirComparison {
            entries: vec![dir_entry(
                "sub",
                DirEntryStatus::LeftNewer,
                Some(sub),
            )],
            ..Default::default()
        }));

        // Collapsed: only the directory row is visible.
        assert_eq!(session.row_count(), 1);
        let rows = session.visible_rows();
        assert!(rows[0].is_dir);
        assert!(!rows[0].expanded);

        // Expanding reveals the children one level deeper, with the
        // directory row reporting its expanded state.
        session.dir_mut().unwrap().expanded.insert("sub".into());
        let rows = session.visible_rows();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].expanded);
        assert_eq!(rows[0].tree_prefix, "");
        assert_eq!(rows[1].entry.name, "child.txt");
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].rel_path, "sub/child.txt");
        assert!(!rows[1].is_dir);
        // The only child is the last visible sibling.
        assert_eq!(rows[1].tree_prefix, "\u{2514}\u{2500} ");
    }

    #[test]
    fn tree_prefixes_match_the_cli_indicators() {
        let mut session = dir_session();
        session.set_comparison(Some(DirComparison {
            entries: nested_tree(),
            ..Default::default()
        }));
        session.dir_mut().unwrap().expanded.insert("a".into());
        session.dir_mut().unwrap().expanded.insert("a/a1".into());

        let rows = session.visible_rows();
        let got: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.entry.name.as_str(), r.tree_prefix.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                // The top-most level is flush left, without any indicator.
                ("a", ""),
                // Not the last child of `a`.
                ("a1", "\u{251c}\u{2500} "),
                // Last child of `a1`; `a1` is not last, so the `│`
                // continuation carries over.
                ("deep.txt", "\u{2502}  \u{2514}\u{2500} "),
                // Last child of `a`.
                ("b.txt", "\u{2514}\u{2500} "),
                // Last top-level entry: again no indicator.
                ("top2.txt", ""),
            ]
        );
    }

    #[test]
    fn expand_and_collapse_all_toggle_every_subtree_recursively() {
        let mut session = dir_session();
        session.set_comparison(Some(DirComparison {
            entries: nested_tree(),
            ..Default::default()
        }));
        assert_eq!(session.visible_rows().len(), 2);

        session.expand_all_dirs();
        let dir = session.dir().unwrap();
        assert!(dir.expanded.contains("a"));
        assert!(dir.expanded.contains("a/a1"));
        let rows = session.visible_rows();
        assert_eq!(rows.len(), 5);
        // Every directory row reports itself as expanded.
        assert!(rows.iter().all(|r| !r.is_dir || r.expanded));

        // Expanding again is a no-op: the revision stays put.
        let revision = session.dir().unwrap().tree_revision;
        session.expand_all_dirs();
        assert_eq!(session.dir().unwrap().tree_revision, revision);

        session.collapse_all_dirs();
        assert!(session.dir().unwrap().expanded.is_empty());
        assert_eq!(session.visible_rows().len(), 2);
        assert!(session.dir().unwrap().tree_revision > revision);
    }

    #[test]
    fn filters_apply_at_every_depth() {
        let mut session = dir_session();
        let sub = comparison(&[
            ("keep.txt", DirEntryStatus::LeftNewer),
            ("drop.txt", DirEntryStatus::Equal),
        ]);
        session.set_comparison(Some(DirComparison {
            entries: vec![dir_entry(
                "sub",
                DirEntryStatus::LeftNewer,
                Some(sub),
            )],
            ..Default::default()
        }));
        session.dir_mut().unwrap().expanded.insert("sub".into());
        session
            .dir_mut()
            .unwrap()
            .display
            .show_statuses
            .remove(DirEntryStatus::EQUAL);

        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["sub", "keep.txt"]);

        // A directory hidden by the session filter hides its whole subtree.
        session.ui.name_filter = Some(
            FilterDef {
                pattern: "*keep*".into(),
                ..Default::default()
            }
            .compile()
            .expect("token compiles"),
        );
        assert!(session.visible_rows().is_empty());
    }

    #[test]
    fn row_index_of_finds_the_row_for_a_path() {
        let mut session = dir_session();
        let sub = comparison(&[("child.txt", DirEntryStatus::Equal)]);
        session.set_comparison(Some(DirComparison {
            entries: vec![dir_entry(
                "sub",
                DirEntryStatus::LeftNewer,
                Some(sub),
            )],
            ..Default::default()
        }));
        assert_eq!(session.row_index_of("sub"), Some(0));
        // The child only has a row while the directory is expanded.
        assert_eq!(session.row_index_of("sub/child.txt"), None);
        session.dir_mut().unwrap().expanded.insert("sub".into());
        assert_eq!(session.row_index_of("sub/child.txt"), Some(1));
        assert_eq!(session.row_index_of("missing"), None);
    }

    #[test]
    fn row_count_tracks_visible_rows() {
        let mut session = dir_session();
        assert_eq!(session.row_count(), 0);
        session.set_comparison(Some(comparison(&[
            ("a", DirEntryStatus::Equal),
            ("b", DirEntryStatus::LeftNewer),
        ])));
        assert_eq!(session.row_count(), 2);
        session
            .dir_mut()
            .unwrap()
            .display
            .show_statuses
            .remove(DirEntryStatus::EQUAL);
        assert_eq!(session.row_count(), 1);
    }

    #[test]
    fn tab_title_uses_file_names() {
        let local = LocalEndpoints::new();
        let session = SessionView::new_dir_compare(
            local.endpoint("/a/b"),
            local.endpoint("/x/y"),
            false,
        );
        assert_eq!(session.tab_title(), "b vs y");
    }

    #[test]
    fn tab_title_shortens_when_names_are_equal() {
        let local = LocalEndpoints::new();
        let session = SessionView::new_dir_compare(
            local.endpoint("/a/b"),
            local.endpoint("/x/b"),
            false,
        );
        assert_eq!(session.tab_title(), "b");
    }

    #[test]
    fn add_session_activates_the_new_tab() {
        let mut app = AppState::new();
        app.add_session(dir_session());
        app.add_session(dir_session());
        assert_eq!(app.active_index(), 1);
        assert_eq!(app.sessions.len(), 2);
    }

    #[test]
    fn switch_tab_wraps_at_both_ends() {
        let mut app = AppState::new();
        for _ in 0..3 {
            app.add_session(dir_session());
        }
        assert_eq!(app.active_index(), 2);
        app.switch_tab(1);
        assert_eq!(app.active_index(), 0);
        app.switch_tab(-1);
        assert_eq!(app.active_index(), 2);
    }

    #[test]
    fn close_active_clamps_then_empties() {
        let mut app = AppState::new();
        let ids: Vec<usize> = (0..3)
            .map(|_| {
                let session = dir_session();
                let id = session.core.id;
                app.add_session(session);
                id
            })
            .collect();

        // The last tab is active; closing it activates the previous one.
        app.close_active();
        assert_eq!(app.active_index(), 1);
        assert_eq!(app.active().map(|s| s.core.id), Some(ids[1]));
        app.close_active();
        app.close_active();
        assert!(app.sessions.is_empty());
        assert!(app.active().is_none());

        // Closing with no sessions left is a no-op.
        app.close_active();
    }

    #[test]
    fn session_lookup_by_id_survives_tab_switch() {
        let mut app = AppState::new();
        app.add_session(dir_session());
        let id = app.active().unwrap().core.id;
        app.add_session(dir_session());
        app.switch_tab(-1);
        assert_eq!(app.active().map(|s| s.core.id), Some(id));
        assert!(app.session(id).is_some());
        assert!(app.session_mut(id).is_some());
        assert!(app.session(id + 1000).is_none());
    }

    #[test]
    fn find_row_matching_wraps_and_ignores_case() {
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[
            ("Alpha", DirEntryStatus::Equal),
            ("beta.txt", DirEntryStatus::LeftNewer),
            ("gamma", DirEntryStatus::Equal),
        ])));

        // Case-insensitive substring match, starting strictly after the
        // given row.
        assert_eq!(session.find_row_matching("BETA", 0), Some(1));
        // Wraps around at the end back to the first match.
        assert_eq!(session.find_row_matching("alpha", 1), Some(0));
        // No match and the empty query yield `None`.
        assert_eq!(session.find_row_matching("delta", 0), None);
        assert_eq!(session.find_row_matching("", 0), None);
    }

    #[test]
    fn find_row_matching_searches_both_sides_of_a_text_diff() {
        let local = LocalEndpoints::new();
        let diff = compare_texts(
            "fn one()\nfn two()\n",
            "fn one()\nlet THREE = 3;\n",
            &TextCompareSettings::new(),
        );
        let session = SessionView::new_text_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            diff,
            Grammar::plain_text(),
            TextSource {
                left: "fn one()\nfn two()\n".into(),
                right: "fn one()\nlet THREE = 3;\n".into(),
                rules: TextRules::default(),
            },
        );

        // A match only on the right side is found, and only on the left.
        assert_eq!(session.find_row_matching("three", 0), Some(1));
        assert_eq!(session.find_row_matching("two", 0), Some(1));
        // From the matching row itself, the wrap-around still finds it (it
        // is the last candidate of the search).
        assert_eq!(session.find_row_matching("two", 1), Some(1));
        assert_eq!(session.find_row_matching("nine", 0), None);
    }

    #[test]
    fn set_text_diff_and_recompare_bump_the_revision() {
        let local = LocalEndpoints::new();
        let left = "alpha\nbeta\n";
        let right = "alpha\nBETA\n";
        let mut session = SessionView::new_text_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            compare_texts(left, right, &TextCompareSettings::new()),
            Grammar::plain_text(),
            TextSource {
                left: left.into(),
                right: right.into(),
                rules: TextRules::default(),
            },
        );

        // A fresh session starts at the initial revision.
        let text = session.text_mut().unwrap();
        assert_eq!(text.revision, 0);
        // A replacement and the loading clear both bump it.
        text.set_text_diff(None);
        assert_eq!(text.revision, 1);
        text.set_text_diff(Some(compare_texts(
            left,
            right,
            &TextCompareSettings::new(),
        )));
        assert_eq!(text.revision, 2);
        // Re-running the diff from the retained contents goes through
        // the same funnel.
        text.recompare_with_rules();
        assert_eq!(text.revision, 3);
    }

    fn entry_with_sides(
        name: &str,
        status: DirEntryStatus,
        left: bool,
        right: bool,
    ) -> DirEntry {
        let info = |side: &str| EntryInfo {
            name: name.to_string(),
            path: format!("/{side}/{name}"),
            ..Default::default()
        };
        DirEntry {
            name: name.to_string(),
            status,
            left: left.then(|| info("left")),
            right: right.then(|| info("right")),
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    fn target(
        has_left: bool,
        has_right: bool,
        same_side: bool,
    ) -> TransferTarget {
        TransferTarget {
            name: "a.txt".into(),
            rel_path: "a.txt".into(),
            is_dir: false,
            has_left,
            has_right,
            same_side,
            name_conflict: false,
            is_equal: false,
            note: None,
        }
    }

    #[test]
    fn name_conflict_targets_only_delete_their_own_side() {
        // A real clash splits into two one-sided rows: the file half on
        // the left, the directory half on the right.
        let mut file_half = target(true, false, false);
        file_half.name_conflict = true;
        let mut dir_half = target(false, true, false);
        dir_half.name_conflict = true;
        // Copy and move are impossible across the clash in both
        // directions.
        for op in [TransferOp::Copy, TransferOp::Move] {
            assert!(file_half.items(op, TransferChoice::Left).is_empty());
            assert!(dir_half.items(op, TransferChoice::Right).is_empty());
        }
        // A delete removes the half on the side that holds it; the other
        // side and `both` need the missing counterpart.
        let items = file_half.items(TransferOp::Delete, TransferChoice::Left);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, TransferAction::DeleteLeft);
        for choice in [TransferChoice::Right, TransferChoice::Both] {
            assert!(file_half.items(TransferOp::Delete, choice).is_empty());
        }
        let items = dir_half.items(TransferOp::Delete, TransferChoice::Right);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].action, TransferAction::DeleteRight);
        for choice in [TransferChoice::Left, TransferChoice::Both] {
            assert!(dir_half.items(TransferOp::Delete, choice).is_empty());
        }
    }

    #[test]
    fn equal_targets_block_copy_and_move_but_stay_deletable() {
        let mut equal = target(true, true, false);
        equal.is_equal = true;
        // There is nothing to reconcile, so copy and move are inert.
        for op in [TransferOp::Copy, TransferOp::Move] {
            for choice in [TransferChoice::Left, TransferChoice::Right] {
                assert!(equal.items(op, choice).is_empty(), "{op:?}");
            }
        }
        // A delete only removes what exists, so it stays offered for an
        // equal entry.
        for (choice, action) in [
            (TransferChoice::Left, TransferAction::DeleteLeft),
            (TransferChoice::Right, TransferAction::DeleteRight),
        ] {
            let items = equal.items(TransferOp::Delete, choice);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].action, action);
        }
        assert_eq!(
            equal.items(TransferOp::Delete, TransferChoice::Both).len(),
            2
        );
    }

    #[test]
    fn transferable_sides_skip_targets_without_reconciliation() {
        let equal = || {
            let mut t = target(true, true, false);
            t.is_equal = true;
            t
        };
        // An all-equal selection offers neither side to copy or move...
        assert_eq!(
            transferable_sides(TransferOp::Copy, &[equal()]),
            (false, false)
        );
        assert_eq!(
            transferable_sides(TransferOp::Move, &[equal()]),
            (false, false)
        );
        // ...while a delete stays offered on both sides.
        assert_eq!(
            transferable_sides(TransferOp::Delete, &[equal()]),
            (true, true)
        );
        // In a mixed drag range the equal half contributes nothing: only
        // the left-only entry lights the left side for a copy.
        let mixed = vec![equal(), target(true, false, false)];
        assert_eq!(
            transferable_sides(TransferOp::Copy, &mixed),
            (true, false)
        );
    }

    #[test]
    fn transfer_menu_state_denies_everything_by_default() {
        let state = TransferMenuState::default();
        for op in [TransferOp::Copy, TransferOp::Delete, TransferOp::Move] {
            for choice in [
                TransferChoice::Left,
                TransferChoice::Right,
                TransferChoice::Both,
            ] {
                assert!(!state.is_enabled(op, choice), "{op:?} {choice:?}");
            }
        }
        // A selection without targets denies just as completely.
        assert_eq!(
            TransferMenuState::from_targets(&[]),
            TransferMenuState::default()
        );
    }

    #[test]
    fn transfer_menu_state_enables_the_choices_the_selection_can_run() {
        use TransferChoice as C;
        use TransferOp as O;

        // A left-only orphan can be copied, moved, and deleted toward the
        // right; nothing reads from the missing right side.
        let left_only =
            TransferMenuState::from_targets(&[target(true, false, false)]);
        for op in [O::Copy, O::Move, O::Delete] {
            assert!(left_only.is_enabled(op, C::Left), "{op:?}");
            assert!(!left_only.is_enabled(op, C::Right), "{op:?}");
            assert!(!left_only.is_enabled(op, C::Both), "{op:?}");
        }
        // A differing entry on both sides lights both copy directions and
        // all three deletes.
        let differing =
            TransferMenuState::from_targets(&[target(true, true, false)]);
        assert!(differing.is_enabled(O::Copy, C::Left));
        assert!(differing.is_enabled(O::Copy, C::Right));
        assert!(differing.is_enabled(O::Delete, C::Both));
        // An equal entry offers no copy or move direction, but the deletes
        // stay enabled, `both` included — also on a shared root, where the
        // preview collapses to the single delete the executor runs.
        let mut equal = target(true, true, false);
        equal.is_equal = true;
        let state = TransferMenuState::from_targets(&[equal]);
        for op in [O::Copy, O::Move] {
            for choice in [C::Left, C::Right] {
                assert!(!state.is_enabled(op, choice), "{op:?} {choice:?}");
            }
        }
        for choice in [C::Left, C::Right, C::Both] {
            assert!(state.is_enabled(O::Delete, choice), "{choice:?}");
        }
        let mut shared = target(true, true, true);
        shared.is_equal = true;
        let shared = TransferMenuState::from_targets(&[shared]);
        assert!(shared.is_enabled(O::Delete, C::Both));
        assert!(!shared.is_enabled(O::Copy, C::Left));
        // Each half of a name clash stays deletable on its own side, while
        // copy and move are blocked across the clash.
        let mut file_half = target(true, false, false);
        file_half.name_conflict = true;
        let mut dir_half = target(false, true, false);
        dir_half.name_conflict = true;
        let clash = TransferMenuState::from_targets(&[file_half, dir_half]);
        assert!(clash.is_enabled(O::Delete, C::Left));
        assert!(clash.is_enabled(O::Delete, C::Right));
        assert!(!clash.is_enabled(O::Delete, C::Both));
        assert!(!clash.is_enabled(O::Copy, C::Left));
        assert!(!clash.is_enabled(O::Move, C::Right));
        // `abort` is not a menu command and is never enabled.
        assert!(!clash.is_enabled(O::Copy, C::Abort));
        assert!(!differing.is_enabled(O::Copy, C::Abort));
    }

    #[test]
    fn choices_always_list_all_four_options() {
        let expected = [
            TransferChoice::Left,
            TransferChoice::Right,
            TransferChoice::Both,
            TransferChoice::Abort,
        ];
        assert_eq!(TransferOp::Copy.choices(), expected);
        assert_eq!(TransferOp::Delete.choices(), expected);
        assert_eq!(TransferOp::Move.choices(), expected);
    }

    #[test]
    fn is_enabled_follows_the_sides_holding_the_entry() {
        use TransferChoice as C;
        use TransferOp::{Copy, Delete, Move};

        // `l` activates with a left side, `r` with a right side, `b` with
        // both, and `abort` always.
        assert!(C::Left.is_enabled(Copy, true, false));
        assert!(!C::Left.is_enabled(Copy, false, true));
        assert!(C::Right.is_enabled(Copy, false, true));
        assert!(!C::Right.is_enabled(Copy, true, false));
        assert!(C::Both.is_enabled(Delete, true, true));
        assert!(!C::Both.is_enabled(Delete, true, false));
        assert!(!C::Both.is_enabled(Delete, false, true));
        assert!(C::Abort.is_enabled(Copy, false, false));

        // Copying or moving in both directions is a no-op, so `b` never
        // activates for them, even with both sides present.
        assert!(!C::Both.is_enabled(Copy, true, true));
        assert!(!C::Both.is_enabled(Move, true, true));
    }

    #[test]
    fn items_map_each_choice_to_the_matching_actions() {
        let target = target(true, true, false);

        let actions = |op, choice| {
            target
                .items(op, choice)
                .iter()
                .map(|item| item.action)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            actions(TransferOp::Copy, TransferChoice::Left),
            vec![TransferAction::CopyRight]
        );
        assert_eq!(
            actions(TransferOp::Copy, TransferChoice::Right),
            vec![TransferAction::CopyLeft]
        );
        assert_eq!(
            actions(TransferOp::Move, TransferChoice::Left),
            vec![TransferAction::MoveRight]
        );
        assert_eq!(
            actions(TransferOp::Move, TransferChoice::Right),
            vec![TransferAction::MoveLeft]
        );
        assert_eq!(
            actions(TransferOp::Delete, TransferChoice::Left),
            vec![TransferAction::DeleteLeft]
        );
        assert_eq!(
            actions(TransferOp::Delete, TransferChoice::Right),
            vec![TransferAction::DeleteRight]
        );
        assert_eq!(
            actions(TransferOp::Delete, TransferChoice::Both),
            vec![TransferAction::DeleteLeft, TransferAction::DeleteRight]
        );
        assert!(actions(TransferOp::Delete, TransferChoice::Abort).is_empty());

        // Every item carries the target's identity.
        let item = &target.items(TransferOp::Copy, TransferChoice::Left)[0];
        assert_eq!(item.name, "a.txt");
        assert_eq!(item.rel_path, "a.txt");
        assert!(!item.is_dir);
    }

    #[test]
    fn delete_both_on_a_shared_root_deletes_only_once() {
        // On a shared root the two sides are the same entry; a second
        // delete would fail on the file the first one removed.
        let target = target(true, true, true);
        assert_eq!(
            target.items(TransferOp::Delete, TransferChoice::Both),
            vec![TransferItem::new(
                TransferAction::DeleteLeft,
                "a.txt".into(),
                false,
                "a.txt".into(),
            )]
        );
    }

    #[test]
    fn items_are_empty_for_choices_the_target_does_not_offer() {
        // A stale accelerator must never transfer something the dialog
        // never offered.
        let left_only = target(true, false, false);
        assert!(
            left_only
                .items(TransferOp::Copy, TransferChoice::Right)
                .is_empty()
        );
        assert!(
            left_only
                .items(TransferOp::Move, TransferChoice::Right)
                .is_empty()
        );
        assert!(
            left_only
                .items(TransferOp::Move, TransferChoice::Both)
                .is_empty()
        );
        assert!(
            left_only
                .items(TransferOp::Delete, TransferChoice::Both)
                .is_empty()
        );

        let right_only = target(false, true, false);
        assert!(
            right_only
                .items(TransferOp::Copy, TransferChoice::Left)
                .is_empty()
        );
        assert!(
            right_only
                .items(TransferOp::Move, TransferChoice::Left)
                .is_empty()
        );
        assert!(
            right_only
                .items(TransferOp::Delete, TransferChoice::Both)
                .is_empty()
        );

        let neither = target(false, false, false);
        assert!(
            neither
                .items(TransferOp::Copy, TransferChoice::Left)
                .is_empty()
        );
        assert!(
            neither
                .items(TransferOp::Delete, TransferChoice::Right)
                .is_empty()
        );
    }

    #[test]
    fn preview_aggregates_items_over_all_targets() {
        let targets =
            vec![target(true, true, false), target(true, false, false)];
        let items = TransferChoice::Left.preview(TransferOp::Copy, &targets);
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|item| item.action == TransferAction::CopyRight)
        );
        // A choice no target supports, and `abort`, preview to nothing.
        assert!(
            TransferChoice::Right
                .preview(TransferOp::Move, &[target(true, false, false)])
                .is_empty()
        );
        assert!(
            TransferChoice::Abort
                .preview(TransferOp::Copy, &targets)
                .is_empty()
        );
    }

    #[test]
    fn transfer_target_resolves_the_selected_dir_entry() {
        let mut session = dir_session();
        session.set_comparison(Some(DirComparison {
            entries: vec![
                entry_with_sides(
                    "only-left",
                    DirEntryStatus::LeftOrphan,
                    true,
                    false,
                ),
                entry_with_sides(
                    "both",
                    DirEntryStatus::LeftNewer,
                    true,
                    true,
                ),
            ],
            ..Default::default()
        }));

        session.ui.table_state.select(Some(0));
        let target = session.transfer_target().unwrap();
        assert_eq!(target.name, "only-left");
        assert!(target.has_left);
        assert!(!target.has_right);
        assert!(!target.same_side);
        assert_eq!(target.note, None);

        session.ui.table_state.select(Some(1));
        let target = session.transfer_target().unwrap();
        assert_eq!(target.name, "both");
        assert!(target.has_left && target.has_right);

        // Nothing selected, or a selection past the end, yields no target.
        session.ui.table_state.select(None);
        assert!(session.transfer_target().is_none());
        session.ui.table_state.select(Some(2));
        assert!(session.transfer_target().is_none());
    }

    #[test]
    fn transfer_target_requires_the_entry_to_exist_on_a_side() {
        // The shared `comparison()` helper builds entries without any side
        // metadata, so there is nothing to transfer.
        let mut session = dir_session();
        session.set_comparison(Some(comparison(&[(
            "a",
            DirEntryStatus::LeftNewer,
        )])));
        assert!(session.transfer_target().is_none());
    }

    #[test]
    fn transfer_target_detects_a_shared_root() {
        let local = LocalEndpoints::new();
        let mut session = SessionView::new_dir_compare(
            local.endpoint("/same"),
            local.endpoint("/same"),
            false,
        );
        session.set_comparison(Some(DirComparison {
            entries: vec![entry_with_sides(
                "a",
                DirEntryStatus::LeftNewer,
                true,
                true,
            )],
            ..Default::default()
        }));
        session.ui.table_state.select(Some(0));
        assert!(session.transfer_target().unwrap().same_side);
    }

    #[test]
    fn set_cursor_clears_the_selection_anchor() {
        let mut session = dir_session();
        session.ui.table_state.select(Some(2));
        session.ui.selection_anchor = Some(0);
        assert_eq!(session.selection_range(), Some((0, 2)));

        session.set_cursor(Some(5));
        assert_eq!(session.ui.table_state.selected(), Some(5));
        assert_eq!(session.ui.selection_anchor, None);
        assert_eq!(session.selection_range(), None);
    }

    #[test]
    fn selection_range_spans_anchor_and_cursor() {
        let mut session = dir_session();
        // Without an anchor the range is `None`, even with a selection.
        session.ui.table_state.select(Some(3));
        assert_eq!(session.selection_range(), None);

        // The range is inclusive and order-independent.
        session.ui.selection_anchor = Some(5);
        assert_eq!(session.selection_range(), Some((3, 5)));
        session.ui.table_state.select(Some(1));
        assert_eq!(session.selection_range(), Some((1, 5)));
    }

    #[test]
    fn resets_clear_the_selection_anchor() {
        let mut session = dir_session();
        session.ui.table_state.select(Some(2));
        session.ui.selection_anchor = Some(0);
        session.set_comparison(Some(comparison(&[(
            "a",
            DirEntryStatus::LeftNewer,
        )])));
        assert_eq!(session.ui.selection_anchor, None);
    }

    #[test]
    fn transfer_targets_cover_the_drag_range() {
        let mut session = dir_session();
        session.set_comparison(Some(DirComparison {
            entries: vec![
                entry_with_sides("a", DirEntryStatus::LeftOrphan, true, false),
                // An entry on neither side (the `comparison()` shape) is
                // skipped by the range expansion.
                DirEntry {
                    name: "ghost".into(),
                    status: DirEntryStatus::LeftNewer,
                    left: None,
                    right: None,
                    center: None,
                    sub_entries: None,
                    name_conflict: false,
                },
                entry_with_sides("c", DirEntryStatus::LeftNewer, true, true),
            ],
            ..Default::default()
        }));

        // Without an anchor the range is just the selected row.
        session.ui.table_state.select(Some(0));
        let names: Vec<String> = session
            .transfer_targets()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["a"]);

        // With an anchor, every row in the range that exists on a side
        // becomes a target; the side-less row is skipped.
        session.ui.selection_anchor = Some(0);
        session.ui.table_state.select(Some(2));
        let names: Vec<String> = session
            .transfer_targets()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["a", "c"]);
    }

    #[test]
    fn transfer_targets_clamp_to_the_visible_rows() {
        let mut session = dir_session();
        session.set_comparison(Some(DirComparison {
            entries: vec![entry_with_sides(
                "a",
                DirEntryStatus::LeftNewer,
                true,
                true,
            )],
            ..Default::default()
        }));
        // A stale anchor/cursor beyond the last row (e.g. after filtering)
        // must not panic and still yields the reachable rows.
        session.ui.selection_anchor = Some(0);
        session.ui.table_state.select(Some(9));
        let names: Vec<String> = session
            .transfer_targets()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, vec!["a"]);

        // A selection entirely past the end yields no targets.
        session.ui.selection_anchor = None;
        session.ui.table_state.select(Some(9));
        assert!(session.transfer_targets().is_empty());
    }

    #[test]
    fn set_active_tab_ignores_out_of_range_indices() {
        let mut app = AppState::new();
        app.add_session(dir_session());
        app.add_session(dir_session());
        assert_eq!(app.active_index(), 1);

        app.set_active_tab(0);
        assert_eq!(app.active_index(), 0);

        app.set_active_tab(2);
        assert_eq!(app.active_index(), 0);
    }

    #[test]
    fn text_session_resolves_no_transfer_targets() {
        let local = LocalEndpoints::new();
        // The folder-view transfers act on a selected entry; a text session
        // compares two whole files, so it never offers a target - not even
        // when the two sides share a file name.
        let text = SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/a.txt"),
            TextDiff::default(),
            Grammar::plain_text(),
            TextSource::default(),
        );
        assert!(text.transfer_target().is_none());
        assert!(text.transfer_targets().is_empty());

        let mismatched = SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/b.txt"),
            TextDiff::default(),
            Grammar::plain_text(),
            TextSource::default(),
        );
        assert!(mismatched.transfer_target().is_none());
        assert!(mismatched.transfer_targets().is_empty());
    }

    fn text_session() -> SessionView {
        let local = LocalEndpoints::new();
        let left = "alpha\nbeta\ngamma\ndelta\n";
        let right = "alpha\nBETA\ngamma\n\n";
        SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/a.txt"),
            compare_texts(left, right, &TextCompareSettings::new()),
            Grammar::plain_text(),
            TextSource {
                left: left.into(),
                right: right.into(),
                rules: TextRules::default(),
            },
        )
    }

    #[test]
    fn text_selection_covers_the_cursor_row_without_an_anchor() {
        let mut session = text_session();
        // No row selected yet: there is nothing to act on.
        assert!(session.text_selection().is_none());

        session.set_cursor(Some(2));
        let selection = session.text_selection().unwrap();
        assert_eq!(selection.rows, (2, 2));
        assert_eq!(selection.row_count(), 1);
        assert!(!selection.is_multi_row());
    }

    #[test]
    fn text_selection_spans_anchor_and_cursor() {
        let mut session = text_session();
        session.ui.table_state.select(Some(3));
        session.ui.selection_anchor = Some(1);
        let selection = session.text_selection().unwrap();
        assert_eq!(selection.rows, (1, 3));
        assert_eq!(selection.row_count(), 3);
        assert!(selection.is_multi_row());

        // Keyboard navigation drops the anchor, collapsing the selection
        // back to the single cursor row.
        session.set_cursor(Some(3));
        assert_eq!(session.text_selection().unwrap().rows, (3, 3));
    }

    #[test]
    fn text_selection_side_defaults_right_and_is_selectable() {
        let mut session = text_session();
        session.set_cursor(Some(0));
        assert_eq!(session.text_selection().unwrap().side, TextSide::Right);

        session.set_text_content_side(TextSide::Left);
        assert_eq!(session.text_selection().unwrap().side, TextSide::Left);
    }

    #[test]
    fn dir_session_has_no_text_selection() {
        let mut session = dir_session();
        session.set_cursor(Some(0));
        assert!(session.text_selection().is_none());
        // Setting the content side is a silent no-op on a dir session.
        session.set_text_content_side(TextSide::Left);
    }

    /// Statuses of the merged rows of `session`'s text view.
    fn row_statuses(session: &SessionView) -> Vec<MergedRowStatus> {
        session
            .text()
            .unwrap()
            .merged_rows
            .iter()
            .map(|row| row.status)
            .collect()
    }

    #[test]
    fn chunk_status_maps_every_merged_row_status() {
        assert_eq!(
            ChunkStatus::from(MergedRowStatus::Same),
            ChunkStatus::EQUAL
        );
        assert_eq!(
            ChunkStatus::from(MergedRowStatus::Changed),
            ChunkStatus::DIFFERENT
        );
        assert_eq!(
            ChunkStatus::from(MergedRowStatus::Deleted),
            ChunkStatus::LEFT_ONLY
        );
        assert_eq!(
            ChunkStatus::from(MergedRowStatus::Inserted),
            ChunkStatus::RIGHT_ONLY
        );
    }

    #[test]
    fn chunk_filter_toggles_exactly_one_bit() {
        let mut mask = ChunkStatus::ALL;
        for filter in ChunkFilter::ALL {
            let off = filter.toggle(mask);
            assert!(!filter.is_shown(off));
            // Every other group keeps its state.
            for other in ChunkFilter::ALL {
                if other != filter {
                    assert_eq!(other.is_shown(off), other.is_shown(mask));
                }
            }
            assert_eq!(filter.toggle(off), mask);
            mask = off;
        }
        // Toggling every group off leaves nothing shown.
        assert_eq!(mask, ChunkStatus::empty());
    }

    #[test]
    fn display_list_maps_only_the_rows_the_mask_shows() {
        let mut session = text_session();
        let statuses = row_statuses(&session);
        // An unfiltered view is the identity map.
        let all = statuses.len();
        assert_eq!(session.row_count(), all);
        for i in 0..all {
            assert_eq!(session.text().unwrap().model_row(i), Some(i));
            assert_eq!(session.text().unwrap().display_row_of(i), Some(i));
        }

        session
            .text_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Equal);
        let text = session.text().unwrap();
        let expected: Vec<usize> = statuses
            .iter()
            .enumerate()
            .filter(|(_, status)| {
                ChunkStatus::from(**status) != ChunkStatus::EQUAL
            })
            .map(|(model, _)| model)
            .collect();
        assert_eq!(text.display_rows, expected);
        assert_eq!(session.row_count(), expected.len());
        // The reverse map agrees with the forward one and reports the
        // hidden rows as having no display index.
        for (display, model) in expected.iter().enumerate() {
            assert_eq!(text.display_row_of(*model), Some(display));
        }
        for model in 0..statuses.len() {
            if !expected.contains(&model) {
                assert_eq!(text.display_row_of(model), None);
            }
        }
    }

    #[test]
    fn hiding_a_chunk_leaves_the_model_untouched() {
        let mut session = text_session();
        let statuses = row_statuses(&session);
        session
            .text_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Equal);
        session
            .text_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Different);
        let text = session.text().unwrap();
        // Filtering is display-only: every row stays in the model, so
        // transfers and the report keep seeing the full diff.
        assert_eq!(text.merged_rows.len(), statuses.len());
        assert_eq!(text.revision, 0);
        session.text_mut().unwrap().show_all_chunk_filters();
        let text = session.text().unwrap();
        assert_eq!(text.show_chunks, ChunkStatus::ALL);
        assert_eq!(text.display_row_count(), statuses.len());
    }

    #[test]
    fn set_text_diff_rebuilds_the_display_list() {
        let mut session = text_session();
        session.text_mut().unwrap().show_all_chunk_filters();
        session
            .text_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Equal);
        let hidden = session.row_count();
        assert!(hidden < row_statuses(&session).len());

        // A fresh diff keeps the mask and re-derives the list from the new
        // rows.
        session.text_mut().unwrap().set_text_diff(None);
        assert_eq!(session.row_count(), 0);
        session
            .text_mut()
            .unwrap()
            .set_text_diff(Some(compare_texts(
                "alpha\nbeta\n",
                "alpha\nBETA\n",
                &TextCompareSettings::new(),
            )));
        let text = session.text().unwrap();
        assert_eq!(text.show_chunks, ChunkStatus::ALL - ChunkStatus::EQUAL);
        // Only the changed row survives the mask here.
        assert_eq!(session.row_count(), 1);
        assert_eq!(
            text.model_row(0).map(|m| text.merged_rows[m].status),
            Some(MergedRowStatus::Changed)
        );
    }

    #[test]
    fn search_skips_rows_hidden_by_the_chunk_mask() {
        let mut session = text_session();
        // "alpha" is an identical row, so it disappears with the group.
        assert!(session.find_row_matching("alpha", 0).is_some());
        session
            .text_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Equal);
        assert_eq!(session.find_row_matching("alpha", 0), None);
        // A row of a shown group is still found, addressed by its display
        // index.
        let hit = session.find_row_matching("beta", 0).unwrap();
        let text = session.text().unwrap();
        let model = text.model_row(hit).unwrap();
        assert_ne!(text.merged_rows[model].status, MergedRowStatus::Same);
    }

    #[test]
    fn text_selection_translates_the_cursor_to_model_rows() {
        let mut session = text_session();
        session.set_cursor(Some(0));
        assert_eq!(session.text_selection().unwrap().rows, (0, 0));

        session
            .text_mut()
            .unwrap()
            .toggle_chunk_filter(ChunkFilter::Equal);
        // Display row 0 is no longer model row 0 once the identical rows
        // are hidden.
        let cursor = session.ui.table_state.selected().unwrap();
        let model = session.text().unwrap().model_row(cursor).unwrap();
        let selection = session.text_selection().unwrap();
        assert!(model > 0);
        assert_eq!(selection.rows, (model, model));
    }

    #[test]
    fn toggling_a_chunk_filter_keeps_the_cursor_on_a_visible_row() {
        let mut session = text_session();
        let statuses = row_statuses(&session);
        // Park the cursor on the first identical row.
        let equal = statuses
            .iter()
            .position(|s| *s == MergedRowStatus::Same)
            .unwrap();
        session.set_cursor(Some(equal));

        session.toggle_chunk_filter(ChunkFilter::Equal);
        let text = session.text().unwrap();
        let cursor = session.ui.table_state.selected().unwrap();
        assert!(cursor < text.display_row_count());
        let model = text.model_row(cursor).unwrap();
        assert!(model > equal);
        assert_ne!(text.merged_rows[model].status, MergedRowStatus::Same);

        // Showing everything again keeps a valid cursor and the full list.
        session.show_all_chunk_filters();
        assert!(
            session.ui.table_state.selected().unwrap() < session.row_count()
        );
        assert_eq!(session.row_count(), statuses.len());
    }

    #[test]
    fn chunk_filters_are_no_ops_on_a_dir_session() {
        let mut session = dir_session();
        session.set_cursor(Some(0));
        session.toggle_chunk_filter(ChunkFilter::Equal);
        session.show_all_chunk_filters();
        assert_eq!(session.ui.table_state.selected(), Some(0));
    }

    #[test]
    fn pending_tasks_drive_the_busy_accessors() {
        let mut app = AppState::new();
        assert!(!app.is_busy());
        assert_eq!(app.busy_label(), None);

        app.pending_tasks.push("Comparing");
        app.pending_tasks.push("Syncing");
        assert!(app.is_busy());
        // The most recently started task owns the indicator.
        assert_eq!(app.busy_label(), Some("Syncing"));

        app.pending_tasks.remove(1);
        assert_eq!(app.busy_label(), Some("Comparing"));
        app.pending_tasks.clear();
        assert!(!app.is_busy());
        assert_eq!(app.busy_label(), None);
    }

    // -- Profile editor secret rows (issue #179). --

    fn secret_names(draft: &ProfileEditorDraft) -> Vec<&str> {
        draft.secrets.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn new_drafts_seed_the_suggested_secret_rows() {
        use cocomo_lib::ProviderType;
        assert_eq!(
            secret_names(&ProfileEditorDraft::new(ProviderType::Ftp)),
            ["password"]
        );
        assert_eq!(
            secret_names(&ProfileEditorDraft::new(ProviderType::WebDav)),
            ["password"]
        );
        assert_eq!(
            secret_names(&ProfileEditorDraft::new(ProviderType::Sftp)),
            ["password", "key_file"]
        );
        for kind in [ProviderType::Local, ProviderType::S3, ProviderType::Zip]
        {
            assert!(
                ProfileEditorDraft::new(kind).secrets.is_empty(),
                "{kind} must not seed secret rows"
            );
        }
    }

    #[test]
    fn from_profile_carries_stored_secrets_and_tops_up() {
        let mut profile =
            cocomo_lib::Profile::new("dev", cocomo_lib::ProviderType::Sftp);
        profile.secrets.set("token".to_string(), "t0".to_string());
        profile
            .secrets
            .set("password".to_string(), "pw".to_string());
        let draft = ProfileEditorDraft::from_profile(profile);
        let mut names = secret_names(&draft);
        names.sort_unstable();
        // Both stored rows carry through and the missing suggestion is
        // seeded on top.
        assert_eq!(names, ["key_file", "password", "token"]);
        let password =
            draft.secrets.iter().find(|s| s.name == "password").unwrap();
        assert_eq!(password.value, "pw");
        let token = draft.secrets.iter().find(|s| s.name == "token").unwrap();
        assert_eq!(token.value, "t0");
    }

    #[test]
    fn from_profile_keeps_stored_secrets_without_a_secreting_kind() {
        let mut profile =
            cocomo_lib::Profile::new("box", cocomo_lib::ProviderType::S3);
        profile.secrets.set("token".to_string(), "t0".to_string());
        let draft = ProfileEditorDraft::from_profile(profile);
        // The editor seeds nothing for S3 but keeps the stored row,
        // and saving writes it back out, so nothing is dropped.
        assert_eq!(secret_names(&draft), ["token"]);
        let profile = draft.to_profile();
        assert_eq!(profile.secrets.get("token").unwrap(), "t0");
    }

    #[test]
    fn add_secret_reuses_freed_names_then_blanks() {
        use cocomo_lib::ProviderType;
        let mut draft = ProfileEditorDraft::new(ProviderType::Sftp);
        // Drop the seeded `password` row; adding re-suggests it.
        draft.focus = ProfileEditorFocus::SecretValue(0);
        assert!(draft.remove_secret());
        assert_eq!(secret_names(&draft), ["key_file"]);
        assert!(draft.add_secret());
        assert_eq!(secret_names(&draft), ["key_file", "password"]);
        assert_eq!(draft.focus, ProfileEditorFocus::SecretValue(1));
        // Once every suggested name is used, new rows are blank and
        // their name row gets the focus for typing.
        assert!(draft.add_secret());
        assert_eq!(secret_names(&draft), ["key_file", "password", ""]);
        assert_eq!(draft.focus, ProfileEditorFocus::SecretName(2));
        // A provider without secrets refuses the row.
        let mut local = ProfileEditorDraft::new(ProviderType::Local);
        assert!(!local.add_secret());
        assert!(local.secrets.is_empty());
    }

    #[test]
    fn remove_secret_moves_the_focus_and_refuses_other_rows() {
        let mut draft =
            ProfileEditorDraft::new(cocomo_lib::ProviderType::Sftp);
        // Removing the last row parks the focus on the provider row.
        draft.focus = ProfileEditorFocus::SecretName(1);
        assert!(draft.remove_secret());
        assert_eq!(secret_names(&draft), ["password"]);
        assert_eq!(draft.focus, ProfileEditorFocus::SecretValue(0));
        assert!(draft.remove_secret());
        assert!(draft.secrets.is_empty());
        assert_eq!(draft.focus, ProfileEditorFocus::Provider);
        // Rows that are not secret rows are refused.
        assert!(!draft.remove_secret());
        draft.focus = ProfileEditorFocus::Id;
        assert!(!draft.remove_secret());
    }

    #[test]
    fn the_focus_cycles_over_the_secret_rows() {
        let mut draft =
            ProfileEditorDraft::new(cocomo_lib::ProviderType::Sftp);
        let rows = draft.row_count();
        assert_eq!(rows, 2 + draft.fields.len() + 4);
        // One full `Tab` tour visits the rows in their rendered order
        // and lands back on the id.
        let mut seen = Vec::new();
        for _ in 0..rows {
            draft.move_focus(1);
            seen.push(draft.focus);
        }
        let mut expected = vec![ProfileEditorFocus::Provider];
        expected
            .extend((0..draft.fields.len()).map(ProfileEditorFocus::Field));
        expected.extend([
            ProfileEditorFocus::SecretName(0),
            ProfileEditorFocus::SecretValue(0),
            ProfileEditorFocus::SecretName(1),
            ProfileEditorFocus::SecretValue(1),
            ProfileEditorFocus::Id,
        ]);
        assert_eq!(seen, expected);
    }

    #[test]
    fn the_secret_rows_own_their_text_buffers() {
        let mut draft = ProfileEditorDraft::new(cocomo_lib::ProviderType::Ftp);
        draft.focus = ProfileEditorFocus::SecretValue(0);
        let (value, cursor) = draft.focused_text_mut().unwrap();
        value.push_str("pw");
        *cursor = 2;
        draft.focus = ProfileEditorFocus::SecretName(0);
        let (value, cursor) = draft.focused_text_mut().unwrap();
        assert_eq!(*cursor, 0);
        value.push('x');
        assert_eq!(draft.secrets[0].name, "passwordx");
        assert_eq!(draft.secrets[0].value, "pw");
    }

    #[test]
    fn cycling_the_provider_seeds_secret_rows_and_keeps_entered_ones() {
        use cocomo_lib::ProviderType;
        // KINDS is [Ftp, Sftp, S3, WebDav, Zip], so one step from S3
        // lands on the secreting WebDav.
        let mut draft = ProfileEditorDraft::new(ProviderType::S3);
        assert!(draft.secrets.is_empty());
        draft.provider_type = draft.provider_cycled(1);
        draft.rebuild_fields();
        assert_eq!(draft.provider_type, ProviderType::WebDav);
        assert_eq!(secret_names(&draft), ["password"]);
        // Cycling on to a kind without secrets keeps the entered row
        // so its value survives an unedited save.
        draft.secrets[0].value = "pw".into();
        draft.provider_type = draft.provider_cycled(1);
        draft.rebuild_fields();
        assert_eq!(draft.provider_type, ProviderType::Zip);
        assert_eq!(draft.secrets[0].value, "pw");
    }

    #[test]
    fn validate_secrets_accepts_named_or_blank_rows() {
        let draft = ProfileEditorDraft::new(cocomo_lib::ProviderType::Sftp);
        // Suggested rows without a value yet are blank, not broken.
        assert_eq!(draft.validate_secrets(), None);
    }

    #[test]
    fn validate_secrets_rejects_an_unnamed_value() {
        let mut draft = ProfileEditorDraft::new(cocomo_lib::ProviderType::Ftp);
        assert!(draft.add_secret());
        draft.secrets[1].value = "s3cr3t".into();
        let problem = draft.validate_secrets().unwrap();
        assert_eq!(problem, "Secret #2 has a value but no name.");
        assert!(
            !problem.contains("s3cr3t"),
            "the message must not echo the value: {problem}"
        );
    }

    #[test]
    fn validate_secrets_rejects_a_duplicate_name() {
        let mut draft = ProfileEditorDraft::new(cocomo_lib::ProviderType::Ftp);
        draft.secrets[0].value = "a".into();
        assert!(draft.add_secret());
        draft.secrets[1].name = "password".into();
        draft.secrets[1].value = "b".into();
        let problem = draft.validate_secrets().unwrap();
        assert_eq!(problem, "Duplicate secret name `password`.");
        // A blank second row is skipped, not a duplicate.
        draft.secrets[1].name = "  ".into();
        draft.secrets[1].value = String::new();
        assert_eq!(draft.validate_secrets(), None);
    }

    #[test]
    fn to_profile_writes_the_named_secret_rows() {
        let mut draft =
            ProfileEditorDraft::new(cocomo_lib::ProviderType::Sftp);
        draft.id = "dev".into();
        draft.secrets[0].value = "pw".into();
        draft.secrets[1].name = "identity".into();
        draft.secrets[1].value = "KEYDATA".into();
        assert!(draft.add_secret());
        draft.secrets[2].name = "token".into();
        draft.secrets[2].value = "tok".into();
        let profile = draft.to_profile();
        assert_eq!(profile.secrets.get("password").unwrap(), "pw");
        assert_eq!(profile.secrets.get("identity").unwrap(), "KEYDATA");
        assert_eq!(profile.secrets.get("token").unwrap(), "tok");
        assert_eq!(profile.secrets.len(), 3);
        // A removed row is not written, so saving drops its secret.
        draft.secrets.remove(0);
        let profile = draft.to_profile();
        assert!(!profile.secrets.contains_key("password"));
        assert_eq!(profile.secrets.len(), 2);
    }

    #[test]
    fn the_secret_draft_debug_never_shows_the_value() {
        let mut draft = ProfileEditorDraft::new(cocomo_lib::ProviderType::Ftp);
        draft.secrets[0].value = "s3cr3t".into();
        let text = format!("{draft:?}");
        assert!(
            !text.contains("s3cr3t"),
            "Debug must not echo secret values:\n{text}"
        );
        assert!(text.contains("password"), "the name should show:\n{text}");
    }

    /// Draft with two stored profile ids and the given picker focused.
    fn draft_with_profiles(focus: NewSessionFocus) -> NewSessionDraft {
        NewSessionDraft {
            available_profiles: vec!["alpha".into(), "beta".into()],
            focus,
            ..Default::default()
        }
    }

    #[test]
    fn tab_cycles_the_four_new_session_rows_in_order() {
        // Each endpoint buffer is followed by its profile picker.
        let mut focus = NewSessionFocus::Left;
        for _ in 0..4 {
            focus = focus.next();
        }
        assert_eq!(focus, NewSessionFocus::Left, "Tab must wrap");
        assert_eq!(NewSessionFocus::Left.next(), NewSessionFocus::LeftProfile);
        assert_eq!(
            NewSessionFocus::LeftProfile.next(),
            NewSessionFocus::Right
        );
        assert_eq!(
            NewSessionFocus::Right.next(),
            NewSessionFocus::RightProfile
        );
        assert_eq!(
            NewSessionFocus::RightProfile.next(),
            NewSessionFocus::Left
        );
    }

    #[test]
    fn the_profile_picker_cycles_auto_and_the_stored_ids() {
        let mut draft = draft_with_profiles(NewSessionFocus::LeftProfile);
        // Forward: Auto -> alpha -> beta -> Auto, wrapping.
        draft.cycle_profile(true);
        assert_eq!(draft.left_profile.as_deref(), Some("alpha"));
        draft.cycle_profile(true);
        assert_eq!(draft.left_profile.as_deref(), Some("beta"));
        draft.cycle_profile(true);
        assert_eq!(draft.left_profile, None, "must wrap back to Auto");
        // Backward from Auto lands on the last id.
        draft.cycle_profile(false);
        assert_eq!(draft.left_profile.as_deref(), Some("beta"));
        // The right side is independent of the left.
        assert_eq!(draft.right_profile, None);
    }

    #[test]
    fn the_right_profile_picker_cycles_separately() {
        let mut draft = draft_with_profiles(NewSessionFocus::RightProfile);
        draft.cycle_profile(true);
        assert_eq!(draft.right_profile.as_deref(), Some("alpha"));
        assert_eq!(draft.left_profile, None);
    }

    #[test]
    fn cycling_without_stored_profiles_keeps_auto() {
        // An unreadable store leaves only `Auto` to cycle.
        let mut draft = NewSessionDraft {
            focus: NewSessionFocus::LeftProfile,
            ..Default::default()
        };
        draft.cycle_profile(true);
        assert_eq!(draft.left_profile, None);
        draft.cycle_profile(false);
        assert_eq!(draft.left_profile, None);
    }

    #[test]
    fn cycling_on_a_text_row_does_nothing() {
        let mut draft = draft_with_profiles(NewSessionFocus::Left);
        draft.cycle_profile(true);
        assert_eq!(draft.left_profile, None);
        draft.focus = NewSessionFocus::Right;
        draft.cycle_profile(true);
        assert_eq!(draft.right_profile, None);
    }

    #[test]
    fn a_stale_selection_cycles_from_auto() {
        // A profile deleted after the prompt opened is not a choice
        // anymore: cycling forward from it lands on the first stored id.
        let mut draft = NewSessionDraft {
            available_profiles: vec!["alpha".into()],
            left_profile: Some("gone".into()),
            focus: NewSessionFocus::LeftProfile,
            ..Default::default()
        };
        draft.cycle_profile(true);
        assert_eq!(draft.left_profile.as_deref(), Some("alpha"));
    }
}
