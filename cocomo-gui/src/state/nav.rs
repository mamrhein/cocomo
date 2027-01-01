// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Navigation state: session roots, entered steps, and back/forward
//! history.

use cocomo_lib::{DirEntry, Endpoint};
use gpui::SharedString;

use crate::color::Side;

/// One entered directory of the paired navigation, with the per-side
/// relative path segments.
///
/// A side's `path` is relative to the current comparison root and the two
/// sides may address the same entry through different paths, so each step
/// records both segments. The label is the entry name shown in the
/// breadcrumb.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavStep {
    /// Entry name, used as the breadcrumb label.
    pub label: SharedString,
    /// Left-side relative path segment.
    pub left: String,
    /// Right-side relative path segment.
    pub right: String,
}

/// The compared endpoints at a given navigation depth.
///
/// Pure helper over the session roots and the entered steps, so endpoint
/// recomputation is testable without triggering a comparison load.
pub(super) fn endpoints_at_depth(
    root_left: &Endpoint,
    root_right: &Endpoint,
    steps: &[NavStep],
) -> (Endpoint, Endpoint) {
    let mut left = root_left.clone();
    let mut right = root_right.clone();
    for step in steps {
        left = left.join(&step.left);
        right = right.join(&step.right);
    }
    (left, right)
}

/// Build the navigation step recorded for entering `entry`.
pub(super) fn nav_step_for(entry: &DirEntry) -> NavStep {
    NavStep {
        label: entry.name.as_str().into(),
        left: entry
            .left
            .as_ref()
            .map_or(entry.name.as_str(), |l| l.path.as_str())
            .to_string(),
        right: entry
            .right
            .as_ref()
            .map_or(entry.name.as_str(), |r| r.path.as_str())
            .to_string(),
    }
}

/// A restorable navigation position in the session's back/forward
/// history: the compared base-folder pair and the directories entered
/// below it.
#[derive(Clone, Debug)]
struct HistoryEntry {
    root_left: Endpoint,
    root_right: Endpoint,
    nav_steps: Vec<NavStep>,
}

/// The history entry recorded for a freshly opened session root pair.
fn initial_history(left: &Endpoint, right: &Endpoint) -> Vec<HistoryEntry> {
    vec![HistoryEntry {
        root_left: left.clone(),
        root_right: right.clone(),
        nav_steps: Vec::new(),
    }]
}

/// Navigation state of one folder comparison: session roots, entered
/// directories, and back/forward history.
pub(crate) struct NavHistory {
    /// Session root of the left side; the breadcrumb starts here.
    pub(super) root_left: Endpoint,
    /// Session root of the right side.
    pub(super) root_right: Endpoint,
    /// Directories entered since the session roots, oldest first.
    pub(super) nav_steps: Vec<NavStep>,
    /// Back/forward history of compared base-folder pairs, oldest first.
    history: Vec<HistoryEntry>,
    /// Position of the current state within `history`.
    pub(super) history_pos: usize,
}

impl NavHistory {
    /// Create a navigation history rooted at the given session endpoints.
    pub(super) fn new(root_left: Endpoint, root_right: Endpoint) -> Self {
        let history = initial_history(&root_left, &root_right);
        Self {
            root_left,
            root_right,
            nav_steps: Vec::new(),
            history,
            history_pos: 0,
        }
    }

    /// Return the directories entered since the session roots.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by state tests"))]
    pub(super) fn nav_steps(&self) -> &[NavStep] {
        &self.nav_steps
    }

    /// Return the left session root (the breadcrumb's first crumb).
    #[cfg_attr(not(test), expect(dead_code, reason = "used by state tests"))]
    pub(super) fn root_left(&self) -> &Endpoint {
        &self.root_left
    }

    /// Return the right session root.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by state tests"))]
    pub(super) fn root_right(&self) -> &Endpoint {
        &self.root_right
    }

    /// Endpoints of the current navigation depth.
    pub(super) fn endpoints_at_current_depth(&self) -> (Endpoint, Endpoint) {
        endpoints_at_depth(&self.root_left, &self.root_right, &self.nav_steps)
    }

    /// Record the current root pair and navigation steps as a new
    /// history entry, dropping any forward entries.
    pub(super) fn record_history(&mut self) {
        self.history.truncate(self.history_pos + 1);
        self.history.push(HistoryEntry {
            root_left: self.root_left.clone(),
            root_right: self.root_right.clone(),
            nav_steps: self.nav_steps.clone(),
        });
        self.history_pos = self.history.len() - 1;
    }

    /// Whether the pair can step back to a previously compared state.
    pub(super) fn can_go_back(&self) -> bool {
        self.history_pos > 0
    }

    /// Whether the pair can step forward after going back.
    pub(super) fn can_go_forward(&self) -> bool {
        self.history_pos + 1 < self.history.len()
    }

    /// Move the history cursor back one entry. Returns whether it moved.
    pub(super) fn step_back(&mut self) -> bool {
        if !self.can_go_back() {
            return false;
        }
        self.history_pos -= 1;
        true
    }

    /// Move the history cursor forward one entry. Returns whether it moved.
    pub(super) fn step_forward(&mut self) -> bool {
        if !self.can_go_forward() {
            return false;
        }
        self.history_pos += 1;
        true
    }

    /// Restore the roots and steps at the history cursor, returning the
    /// resulting endpoints.
    pub(super) fn restore_current(&mut self) -> (Endpoint, Endpoint) {
        let entry = self.history[self.history_pos].clone();
        self.root_left = entry.root_left;
        self.root_right = entry.root_right;
        self.nav_steps = entry.nav_steps;
        self.endpoints_at_current_depth()
    }

    /// Exchange the sides' roots and step segments without triggering a
    /// reload.
    pub(super) fn swap_sides(&mut self) {
        std::mem::swap(&mut self.root_left, &mut self.root_right);
        for step in &mut self.nav_steps {
            std::mem::swap(&mut step.left, &mut step.right);
        }
    }

    /// The compared path of `side` at every recorded history position,
    /// oldest first, for the path bar's history dropdown.
    pub(super) fn side_path_history(&self, side: Side) -> Vec<String> {
        self.history
            .iter()
            .map(|h| {
                let (left, right) = endpoints_at_depth(
                    &h.root_left,
                    &h.root_right,
                    &h.nav_steps,
                );
                match side {
                    Side::Left => left.display(),
                    Side::Right => right.display(),
                }
            })
            .collect()
    }
}
