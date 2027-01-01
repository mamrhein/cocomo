// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Comparison loading, content pass, merge scan, reload, and notices.

use std::{collections::HashMap, sync::Arc, time::Instant};

use cocomo_lib::{
    CancellationToken, CompareConfig, DirComparison, Endpoint, ScanWarning,
    compare_content_pair_node, compare_directories_node,
    compare_directories_pair_node, sanitize_name,
};
use gpui::Context;

use super::{
    AppState,
    session::{collect_changes, derive_merge_status},
};
use crate::log::{self, LogLevel};

/// Format one scan warning for logs and status notices, escaping control
/// characters in the provider label and rejected entry name.
fn format_scan_warning(warning: &ScanWarning) -> String {
    format!(
        "provider `{}` skipped rejected entry `{}`",
        sanitize_name(&warning.provider),
        sanitize_name(&warning.entry),
    )
}

impl AppState {
    // Mutating operations (called via entity.update())
    // -----------------------------------------------------------------------

    /// Load the comparison asynchronously.
    ///
    /// The load runs in two passes when content comparison is enabled:
    /// a fast metadata scan whose result is displayed immediately, then
    /// a background content pass that refines equal-size file pairs by
    /// hashing. Results of a stopped or superseded load are dropped via
    /// the revision guard, so the previously displayed comparison stays
    /// visible until fresh results arrive.
    pub fn load_comparison(&mut self, cx: &mut Context<Self>) {
        if self.load.loading {
            return;
        }
        // A side without a path (a session started from a single CLI
        // path) has nothing to compare against; the view stays empty
        // until both path bars carry a path.
        if self.session.left.path().as_os_str().is_empty()
            || self.session.right.path().as_os_str().is_empty()
        {
            return;
        }

        self.load.loading = true;
        self.load.busy_label = Some("scanning…".into());
        self.load.error = None;
        self.session.merge_status.clear();
        self.load.load_revision += 1;
        let revision = self.load.load_revision;
        let token = CancellationToken::new();
        self.load.cancel_token = Some(token.clone());
        cx.notify();

        let left = self.session.left.clone();
        let right = self.session.right.clone();
        let left_display = left.display();
        let right_display = right.display();
        let compare_files = self.session.settings.compare_files;
        let cache = self.session.content_cache.clone();
        let weak = cx.entity().downgrade();

        log::push(
            LogLevel::Info,
            format!("Load comparison: {left_display} ↔ {right_display}"),
            cx,
        );

        // The metadata pass always runs metadata-only; content hashing
        // is the second pass below. Spawned on the tokio runtime because
        // the providers use tokio::fs internally and require a tokio
        // reactor. Both sides on the same provider instance compare
        // through the single-filesystem path; a mixed pair compares
        // across providers.
        let scan_token = token.clone();
        let follow_links = self.resolved_follow_links();
        let preserve_links = self.resolved_copy_options().preserve_links;
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let config = CompareConfig {
                follow_links,
                preserve_links,
                ..CompareConfig::meta_data_only()
            };
            let comparison = if left.same_provider(&right) {
                compare_directories_node(
                    left.fs(),
                    left.path(),
                    right.path(),
                    &config,
                    Some(&cache),
                    Some(&scan_token),
                )
                .await
            } else {
                compare_directories_pair_node(
                    left.fs(),
                    right.fs(),
                    left.path(),
                    right.path(),
                    &config,
                    Some(&cache),
                    Some(&scan_token),
                )
                .await
            };
            comparison.map_err(|e| anyhow::anyhow!("{e}"))
        });

        // Await the JoinHandle inside a gpui Task. Awaiting a JoinHandle
        // does not require a tokio reactor — it just polls the task running
        // on tokio's executor.
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    let Some(state) = weak.upgrade() else { return };
                    state.update(cx, |state, cx| {
                        // Drop results of a load that was stopped or
                        // superseded; the stop path already logged.
                        if revision != state.load.load_revision {
                            return;
                        }
                        match result {
                            Ok(comparison) => {
                                let count = comparison.entries.len();
                                let warnings = comparison.warnings.clone();
                                state.session.comparison = Some(comparison);
                                state.view.recompute_display_order(
                                    state.session.comparison.as_ref(),
                                );
                                state.view.selected_index = 0;
                                state.start_merge_scan(cx);
                                state.surface_comparison_warnings(
                                    &warnings, cx,
                                );
                                log::push(
                                    LogLevel::Info,
                                    format!(
                                        "Comparison completed: {count} \
                                         entries"
                                    ),
                                    cx,
                                );
                                if compare_files {
                                    // The content pass takes over the
                                    // cancellation token and the loading
                                    // flag.
                                    state.start_content_pass(revision, cx);
                                } else {
                                    state.load.cancel_token = None;
                                    state.load.loading = false;
                                    state.load.busy_label = None;
                                    cx.notify();
                                }
                            }
                            Err(e) => {
                                state.load.cancel_token = None;
                                state.load.loading = false;
                                state.load.busy_label = None;
                                state.load.error =
                                    Some(format!("Comparison failed: {e}"));
                                log::push(
                                    LogLevel::Error,
                                    format!("Comparison failed: {e}"),
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                    });
                });
            }
        })
        .detach();
    }

    /// Scan the ancestor against both sides and derive per-path merge
    /// statuses.
    ///
    /// Runs only in merge mode with an ancestor endpoint; the ancestor
    /// follows the left side's navigation so the three trees stay aligned
    /// after entering a subfolder. Results land in `merge_status` when
    /// both scans finish for the current load revision.
    fn start_merge_scan(&mut self, cx: &mut Context<Self>) {
        if !self.is_merge_mode() {
            return;
        }
        let Some(center_root) = self.session.center.clone() else {
            return;
        };
        let mut center = center_root;
        for step in &self.nav.nav_steps {
            center = center.join(&step.left);
        }
        let left = self.session.left.clone();
        let right = self.session.right.clone();
        let revision = self.load.load_revision;
        let weak = cx.entity().downgrade();

        let follow_links = self.resolved_follow_links();
        let preserve_links = self.resolved_copy_options().preserve_links;
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let config = CompareConfig {
                follow_links,
                preserve_links,
                ..CompareConfig::meta_data_only()
            };
            async fn scan_pair(
                config: &CompareConfig,
                a: Endpoint,
                b: Endpoint,
            ) -> std::result::Result<DirComparison, anyhow::Error>
            {
                if a.same_provider(&b) {
                    compare_directories_node(
                        a.fs(),
                        a.path(),
                        b.path(),
                        config,
                        None,
                        None,
                    )
                    .await
                } else {
                    compare_directories_pair_node(
                        a.fs(),
                        b.fs(),
                        a.path(),
                        b.path(),
                        config,
                        None,
                        None,
                    )
                    .await
                }
                .map_err(|e| anyhow::anyhow!("{e}"))
            }
            let left_scan = scan_pair(&config, center.clone(), left).await?;
            let right_scan = scan_pair(&config, center, right).await?;
            Ok::<_, anyhow::Error>((left_scan, right_scan))
        });

        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    let Some(entity) = weak.upgrade() else { return };
                    entity.update(cx, |state, cx| {
                        // A newer load owns the row model; drop this
                        // scan's results.
                        if revision != state.load.load_revision {
                            return;
                        }
                        match result {
                            Ok((left_scan, right_scan)) => {
                                let mut left_changes = HashMap::new();
                                let mut right_changes = HashMap::new();
                                collect_changes(&left_scan, &mut left_changes);
                                collect_changes(
                                    &right_scan,
                                    &mut right_changes,
                                );
                                let mut main_changes = HashMap::new();
                                if let Some(main) = &state.session.comparison {
                                    collect_changes(main, &mut main_changes);
                                }
                                state.session.merge_status =
                                    derive_merge_status(
                                        &left_changes,
                                        &right_changes,
                                        &mut |path| {
                                            main_changes.contains_key(path)
                                        },
                                    );
                                let conflicts = state.merge_conflict_count();
                                log::push(
                                    LogLevel::Info,
                                    format!(
                                        "Merge scan completed: {conflicts} \
                                         conflict(s)"
                                    ),
                                    cx,
                                );
                                cx.notify();
                            }
                            Err(e) => {
                                state.load.error =
                                    Some(format!("Merge scan failed: {e}"));
                                log::push(
                                    LogLevel::Error,
                                    format!("Merge scan failed: {e}"),
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                    });
                });
            }
        })
        .detach();
    }

    /// Surface non-fatal provider warnings from a comparison.
    ///
    /// Each warning is logged at [`LogLevel::Warning`] and the status bar
    /// shows a summary notice; the error field stays untouched so warnings
    /// never read as a failed comparison.
    pub(super) fn surface_comparison_warnings(
        &mut self,
        warnings: &[ScanWarning],
        cx: &mut Context<Self>,
    ) {
        if warnings.is_empty() {
            return;
        }
        for warning in warnings {
            log::push(
                LogLevel::Warning,
                format!(
                    "Comparison warning: {}",
                    format_scan_warning(warning)
                ),
                cx,
            );
        }
        let first = format_scan_warning(&warnings[0]);
        let notice = if warnings.len() == 1 {
            format!("Warning: {first}")
        } else {
            format!("{} comparison warnings: {first}", warnings.len())
        };
        self.load.notice = Some(notice.into());
    }

    /// Refine the displayed comparison with content hashes in the background.
    /// background.
    ///
    /// Runs [`compare_content_pair_node`] on the tokio runtime over the
    /// currently displayed comparison, reporting `comparing content
    /// N/M` progress into [`Self::busy_label`] until the pass finishes.
    /// The refined comparison replaces the displayed one with the row
    /// selection following the same entry by name.
    pub(super) fn start_content_pass(
        &mut self,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        let (Some(comparison), Some(token)) = (
            self.session.comparison.clone(),
            self.load.cancel_token.clone(),
        ) else {
            self.load.cancel_token = None;
            self.load.loading = false;
            self.load.busy_label = None;
            cx.notify();
            return;
        };
        // Keep `loading` set: the status bar shows the progress label
        // and transfers wait for the pass to finish.
        self.load.busy_label = Some("comparing content…".into());
        cx.notify();

        log::push(LogLevel::Info, "Background content comparison started", cx);
        let started = Instant::now();

        let left = self.session.left.clone();
        let right = self.session.right.clone();
        let cache = self.session.content_cache.clone();
        // The same link policy the metadata pass above was run with:
        // a link is only resolved when the comparison follows links and
        // does not preserve them.
        let resolve_links = self.resolved_follow_links()
            || !self.resolved_copy_options().preserve_links;
        let weak = cx.entity().downgrade();

        // Progress flows back on an unbounded channel; the sending side
        // throttles so a large tree does not flood the main thread.
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<(usize, usize)>();
        let last_emit = Arc::new(std::sync::Mutex::new(Instant::now()));

        let content_token = token.clone();
        let join_handle = crate::runtime::spawn_on_tokio(async move {
            let on_progress = move |done: usize, total: usize| {
                let emit = done == total || {
                    let mut last = last_emit.lock().unwrap();
                    if last.elapsed().as_millis() >= 100 {
                        *last = Instant::now();
                        true
                    } else {
                        false
                    }
                };
                if emit {
                    let _ = tx.send((done, total));
                }
            };
            // The pair function handles a shared provider instance
            // exactly like the single-fs wrapper, so one call covers
            // both endpoint shapes.
            let result = compare_content_pair_node(
                left.fs(),
                right.fs(),
                left.path(),
                right.path(),
                // The content pass must mirror the link policy of the
                // comparison it refines.
                resolve_links,
                comparison,
                Some(&cache),
                Some(&content_token),
                &on_progress,
            )
            .await;
            result.map_err(|e| anyhow::anyhow!("{e}"))
        });

        // Drain progress events until the task finishes and the channel
        // closes. Awaiting `recv` needs no tokio reactor; it is a plain
        // waker future.
        let progress_weak = weak.clone();
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                while let Some((done, total)) = rx.recv().await {
                    async_app.update(|cx| {
                        let Some(state) = progress_weak.upgrade() else {
                            return;
                        };
                        state.update(cx, |state, cx| {
                            // Ignore late events after stop or reload.
                            if revision != state.load.load_revision
                                || !state.load.loading
                            {
                                return;
                            }
                            state.load.busy_label = Some(
                                format!("comparing content {done}/{total}")
                                    .into(),
                            );
                            cx.notify();
                        });
                    });
                }
            }
        })
        .detach();

        let content_weak = weak.clone();
        cx.spawn(move |_, cx: &mut gpui::AsyncApp| {
            let async_app = cx.clone();
            async move {
                let result = match join_handle.await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("task panicked: {e}")),
                };
                async_app.update(|cx| {
                    let Some(state) = content_weak.upgrade() else {
                        return;
                    };
                    state.update(cx, |state, cx| {
                        // A stopped or superseded pass leaves the
                        // displayed comparison as it is.
                        if revision != state.load.load_revision {
                            return;
                        }
                        state.load.loading = false;
                        state.load.busy_label = None;
                        state.load.cancel_token = None;
                        match result {
                            Ok(comparison) => {
                                // Selection follows the same entry by
                                // name across the in-place refinement.
                                let selected_name = state
                                    .selected_entry()
                                    .map(|e| e.name.clone());
                                state.session.comparison = Some(comparison);
                                state.view.recompute_display_order(
                                    state.session.comparison.as_ref(),
                                );
                                state.view.select_name(
                                    state.session.comparison.as_ref(),
                                    selected_name.as_deref(),
                                );
                                log::push(
                                    LogLevel::Info,
                                    format!(
                                        "Background content comparison \
                                         completed in {:.1} s",
                                        started.elapsed().as_secs_f64()
                                    ),
                                    cx,
                                );
                            }
                            Err(e) => {
                                state.load.notice = Some(
                                    format!(
                                        "Content comparison failed, showing \
                                         metadata only: {e}"
                                    )
                                    .into(),
                                );
                                log::push(
                                    LogLevel::Error,
                                    format!("Content comparison failed: {e}"),
                                    cx,
                                );
                            }
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    /// Abort the in-flight comparison, keeping the currently displayed
    /// results visible.
    ///
    /// The cancellation token stops the scan or content pass on the
    /// tokio side; the revision guard drops whatever result the task
    /// still delivers.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.load.stop() {
            return;
        }
        log::push(LogLevel::Info, "Comparison aborted", cx);
        cx.notify();
    }

    /// Reload the current comparison.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load.notice = None;
        self.load_comparison(cx);
    }

    /// Show `message` in the status bar until the next operation.
    pub fn set_notice(&mut self, message: String, cx: &mut Context<Self>) {
        self.load.set_notice(message);
        cx.notify();
    }

    /// Inject a comparison result without running the async load.
    #[cfg(test)]
    pub(crate) fn set_comparison_for_test(
        &mut self,
        comparison: DirComparison,
    ) {
        self.session.comparison = Some(comparison);
        self.view
            .recompute_display_order(self.session.comparison.as_ref());
        self.view.selected_index = 0;
    }

    /// Whether the auto-load has been triggered.
    #[expect(dead_code, reason = "part of the AppState loading API")]
    pub fn auto_loaded(&self) -> bool {
        self.session.comparison.is_some()
            || self.load.loading
            || self.load.error.is_some()
    }

    /// Mark auto-load as triggered and start loading if not already done.
    pub fn trigger_auto_load(&mut self, cx: &mut Context<Self>) {
        if !self.load.loading
            && self.session.comparison.is_none()
            && self.load.error.is_none()
        {
            self.load_comparison(cx);
        }
    }
}
