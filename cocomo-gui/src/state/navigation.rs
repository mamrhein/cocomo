// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Folder navigation, side swapping, base-folder re-rooting, and history
//! coordination.

use cocomo_lib::{Endpoint, NodeFileSystem, resolve_final_target};
use gpui::Context;

use super::{
    AppState,
    nav::{NavStep, nav_step_for},
    session::{MergeRowStatus, entry_endpoints},
};
use crate::{
    color::Side,
    log::{self, LogLevel},
};

/// Resolve one endpoint that addresses a symbolic link to its final
/// target.
///
/// Returns the endpoint located at the final target and whether that
/// node is a directory, or `None` when the endpoint addresses something
/// other than a link or its chain never settles on a final target
/// (broken link, cycle, or a chain longer than the resolution budget).
async fn resolve_link_endpoint(
    endpoint: &Endpoint,
) -> Option<(Endpoint, bool)> {
    let fs = endpoint.fs();
    let id = fs.resolve_path(endpoint.path()).await.ok()?;
    let node = fs.get_node(id).ok()?;
    if !node.kind().is_symlink() {
        return None;
    }
    let target_id = resolve_final_target(fs, id).await?;
    let target = fs.get_node(target_id).ok()?;
    let is_dir = target.metadata().is_dir;
    Some((endpoint.with_path(target.path().to_path_buf()), is_dir))
}

/// Resolve an endpoint pair for opening a new comparison view on it.
///
/// When both sides address links they are replaced by their final
/// targets — also when both resolve to the same node — so the new view
/// shows the nodes a copy operation would produce. If either side is
/// not a link or cannot be resolved, the pair is returned unchanged
/// (and `both_dirs` is `false`), so callers always have a usable pair.
pub(crate) async fn resolve_open_pair(
    left: Endpoint,
    right: Endpoint,
) -> (Endpoint, Endpoint, bool) {
    let Some((left_target, left_dir)) = resolve_link_endpoint(&left).await
    else {
        return (left, right, false);
    };
    let Some((right_target, right_dir)) = resolve_link_endpoint(&right).await
    else {
        return (left, right, false);
    };
    (left_target, right_target, left_dir && right_dir)
}

/// Which side(s) a "set as base folder" command re-roots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseSide {
    /// Re-root the left side only.
    Left,
    /// Re-root the right side only.
    Right,
    /// Re-root both sides at the selected entry.
    Both,
}

impl AppState {
    /// Navigate into a subdirectory if the selected entry is a directory.
    ///
    /// A pair of links enters the subtree of the finally targeted nodes
    /// rather than of the links themselves (see [`resolve_open_pair`]);
    /// the resolution runs on the tokio runtime and the step is applied
    /// when it finishes, unless the pair has moved on in the meantime.
    pub fn navigate_into_subdir(&mut self, cx: &mut Context<Self>) {
        let entry = match self.selected_entry() {
            Some(e) => e,
            None => return,
        };

        // Only navigate into directories.
        if !(entry.left.as_ref().is_some_and(|l| l.is_dir)
            || entry.right.as_ref().is_some_and(|r| r.is_dir))
        {
            return;
        }

        // Determine sub-endpoints for both sides. An entry's `path` is
        // relative to the current comparison root, so it must be joined onto
        // the endpoint path rather than used as the endpoint path directly
        // (which would drop the root and resolve to a non-existent location).
        let step = nav_step_for(entry);
        let left_sub = self.session.left.join(&step.left);
        let right_sub = self.session.right.join(&step.right);

        let both_links = entry.left.as_ref().is_some_and(|l| l.is_symlink)
            && entry.right.as_ref().is_some_and(|r| r.is_symlink);
        if !both_links {
            self.enter_subdir(step, left_sub, right_sub, None, cx);
            return;
        }

        let depth = self.nav.nav_steps.len();
        let base_left = self.session.left.clone();
        let base_right = self.session.right.clone();
        let weak = cx.entity().downgrade();
        let join_handle = crate::runtime::spawn_on_tokio({
            // Clone into the resolution future; the originals stay for
            // the fallback pair below.
            let (resolve_left, resolve_right) =
                (left_sub.clone(), right_sub.clone());
            async move {
                anyhow::Ok(
                    resolve_open_pair(resolve_left, resolve_right).await,
                )
            }
        });
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let resolved = join_handle.await.ok().and_then(|r| r.ok());
                async_app.update(|cx| {
                    let Some(state) = weak.upgrade() else { return };
                    state.update(cx, |state, cx| {
                        // A navigation that happened while the links
                        // were being resolved owns the pair; drop this
                        // stale step instead of stacking it onto it.
                        if state.nav.nav_steps.len() != depth
                            || state.session.left != base_left
                            || state.session.right != base_right
                        {
                            return;
                        }
                        state.enter_subdir(
                            step, left_sub, right_sub, resolved, cx,
                        );
                    });
                });
            }
        })
        .detach();
    }

    /// Apply an entered directory step and reload the comparison.
    ///
    /// `resolved` carries the final targets of a pair of links (see
    /// [`resolve_open_pair`], whose third element reports whether both
    /// are directories); entered endpoints are the resolved targets
    /// when they are, and the link paths otherwise — a link that could
    /// not be resolved still navigates through the link, which the
    /// providers follow when listing it.
    fn enter_subdir(
        &mut self,
        step: NavStep,
        left_sub: Endpoint,
        right_sub: Endpoint,
        resolved: Option<(Endpoint, Endpoint, bool)>,
        cx: &mut Context<Self>,
    ) {
        let (left, right) = match resolved {
            Some((left, right, true)) => (left, right),
            _ => (left_sub, right_sub),
        };
        self.nav.nav_steps.push(step);
        self.session.left = left;
        self.session.right = right;
        self.load.notice = None;
        self.view.expanded.clear();
        self.nav.record_history();
        self.load_comparison(cx);
    }

    /// Navigate to parent directories.
    ///
    /// Inside the session this pops one breadcrumb step; at the session
    /// root it moves both sides one level up and re-roots the session,
    /// mirroring how a compare tool follows the user out of the pair.
    pub fn navigate_up(&mut self, cx: &mut Context<Self>) {
        if self.nav.nav_steps.pop().is_some() {
            let (left, right) = self.nav.endpoints_at_current_depth();
            self.session.left = left;
            self.session.right = right;
        } else if let (Some(lp), Some(rp)) =
            (self.session.left.parent(), self.session.right.parent())
        {
            self.session.left = lp;
            self.session.right = rp;
            self.nav.root_left = self.session.left.clone();
            self.nav.root_right = self.session.right.clone();
        } else {
            return;
        }
        self.load.notice = None;
        self.view.expanded.clear();
        self.nav.record_history();
        self.load_comparison(cx);
    }

    /// Navigate the pair to breadcrumb `depth` (0 is the session root).
    ///
    /// Clicks on the breadcrumb's current (last) crumb are ignored; the
    /// pair is already there.
    #[expect(dead_code, reason = "part of the navigation facade API")]
    pub fn navigate_to_depth(&mut self, depth: usize, cx: &mut Context<Self>) {
        if depth >= self.nav.nav_steps.len() {
            return;
        }
        self.nav.nav_steps.truncate(depth);
        let (left, right) = self.nav.endpoints_at_current_depth();
        self.session.left = left;
        self.session.right = right;
        self.load.notice = None;
        self.view.expanded.clear();
        self.nav.record_history();
        self.load_comparison(cx);
    }

    /// Swap the two sides of the comparison, keeping the navigation
    /// position: the entered steps stay, with their side segments
    /// exchanged.
    ///
    /// The displayed comparison is mirrored in place (side metadata,
    /// status directions, count keys, and merge statuses), so no reload
    /// is needed; recomputing the display order re-applies the current
    /// sort and filters to the mirrored statuses. An in-flight
    /// comparison computes the old orientation, so it is aborted rather
    /// than kept running.
    pub fn swap_sides(&mut self, cx: &mut Context<Self>) {
        if self.load.loading {
            self.stop(cx);
        }
        self.swap_sides_in_place();
        if let Some(comparison) = &mut self.session.comparison {
            comparison.swap_sides();
        }
        for status in self.session.merge_status.values_mut() {
            *status = match *status {
                MergeRowStatus::TakeLeft => MergeRowStatus::TakeRight,
                MergeRowStatus::TakeRight => MergeRowStatus::TakeLeft,
                other => other,
            };
        }
        self.load.notice = None;
        self.nav.record_history();
        log::push(
            LogLevel::Info,
            format!(
                "Sides swapped: {} ↔ {}",
                self.session.left.display(),
                self.session.right.display()
            ),
            cx,
        );
        // The cursor follows the same entry by name across the
        // recomputation, as for filter and expansion changes.
        self.view
            .recompute_keeping_selection(self.session.comparison.as_ref());
        cx.notify();
    }

    /// Exchange the sides' endpoints, roots, and step segments without
    /// triggering a reload.
    pub(super) fn swap_sides_in_place(&mut self) {
        std::mem::swap(&mut self.session.left, &mut self.session.right);
        self.nav.swap_sides();
    }

    // Back/forward session history
    // -----------------------------------------------------------------------

    /// Whether the pair can step back to a previously compared state.
    pub fn can_go_back(&self) -> bool {
        self.nav.can_go_back()
    }

    /// Whether the pair can step forward after going back.
    pub fn can_go_forward(&self) -> bool {
        self.nav.can_go_forward()
    }

    /// Step back to the previously compared base-folder pair.
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if !self.nav.step_back() {
            return;
        }
        self.restore_history(cx);
    }

    /// Step forward to the next compared base-folder pair.
    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        if !self.nav.step_forward() {
            return;
        }
        self.restore_history(cx);
    }

    /// Restore the roots and steps at the history cursor and re-compare.
    pub(super) fn restore_history(&mut self, cx: &mut Context<Self>) {
        let (left, right) = self.nav.restore_current();
        self.session.left = left;
        self.session.right = right;
        self.load.notice = None;
        self.view.expanded.clear();
        self.load_comparison(cx);
    }

    // Base folder re-rooting
    // -----------------------------------------------------------------------

    /// Whether the selected entry can serve as the base folder for
    /// `side`: the side must have the entry and it must be a directory.
    pub fn can_set_base_folder(&self, side: BaseSide) -> bool {
        let Some(entry) = self.selected_entry() else {
            return false;
        };
        let side_info = match side {
            BaseSide::Left => entry.left.as_ref(),
            BaseSide::Right => entry.right.as_ref(),
            BaseSide::Both => {
                return entry.left.as_ref().is_some_and(|l| l.is_dir)
                    && entry.right.as_ref().is_some_and(|r| r.is_dir);
            }
        };
        side_info.is_some_and(|i| i.is_dir)
    }

    /// Re-root the session at the selected entry for `side`, so the
    /// entry becomes the new base folder of the comparison. Navigation
    /// steps below the old roots are dropped; the re-rooted pair is
    /// recorded in the history so back/forward can undo it.
    pub fn set_base_folder(&mut self, side: BaseSide, cx: &mut Context<Self>) {
        if !self.can_set_base_folder(side) {
            return;
        }
        let Some(entry) = self.selected_entry() else {
            return;
        };
        let (left, right) =
            entry_endpoints(entry, &self.session.left, &self.session.right);
        match side {
            BaseSide::Left => self.nav.root_left = left,
            BaseSide::Right => self.nav.root_right = right,
            BaseSide::Both => {
                self.nav.root_left = left;
                self.nav.root_right = right;
            }
        }
        self.nav.nav_steps.clear();
        self.session.left = self.nav.root_left.clone();
        self.session.right = self.nav.root_right.clone();
        self.load.notice = None;
        self.view.expanded.clear();
        log::push(
            LogLevel::Info,
            format!(
                "Base folder set: {}",
                match side {
                    BaseSide::Left => self.nav.root_left.display(),
                    BaseSide::Right => self.nav.root_right.display(),
                    BaseSide::Both => {
                        format!(
                            "{} ↔ {}",
                            self.nav.root_left.display(),
                            self.nav.root_right.display()
                        )
                    }
                }
            ),
            cx,
        );
        self.nav.record_history();
        self.load_comparison(cx);
    }

    /// The compared path of `side` at every recorded history position,
    /// oldest first, for the path bar's history dropdown.
    pub fn side_path_history(&self, side: Side) -> Vec<String> {
        self.nav.side_path_history(side)
    }

    /// Point `side` at `path`, keeping the other side, and re-compare.
    ///
    /// This is the "compare now" of the per-pane path bar: editing one
    /// side rebuilds the compared pair endpoint and reloads.
    pub fn set_side_path(
        &mut self,
        side: Side,
        path: &str,
        cx: &mut Context<Self>,
    ) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        match side {
            Side::Left => {
                self.session.left = self.session.left.with_path(path)
            }
            Side::Right => {
                self.session.right = self.session.right.with_path(path)
            }
        }
        self.nav.root_left = self.session.left.clone();
        self.nav.root_right = self.session.right.clone();
        self.nav.nav_steps.clear();
        self.load.notice = None;
        self.view.expanded.clear();
        self.nav.record_history();
        self.load_comparison(cx);
    }
}
