// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Load status, notices, errors, and cancellation for folder comparisons.

use cocomo_lib::CancellationToken;
use gpui::SharedString;

/// Loading and status-bar state of one folder comparison session.
pub(crate) struct LoadState {
    /// Whether a comparison or transfer is currently in progress.
    pub(super) loading: bool,
    /// Label for the in-flight operation, shown while `loading`.
    pub(super) busy_label: Option<SharedString>,
    /// Outcome of the last completed transfer, shown until the next
    /// navigation or operation.
    pub(super) notice: Option<SharedString>,
    /// Error message, if any.
    pub(super) error: Option<String>,
    /// Monotonic counter that invalidates results of stopped or
    /// superseded comparison loads.
    pub(super) load_revision: u64,
    /// Cancellation token of the in-flight comparison, if any.
    pub(super) cancel_token: Option<CancellationToken>,
}

impl LoadState {
    /// Create an idle load state.
    pub(super) fn new() -> Self {
        Self {
            loading: false,
            busy_label: None,
            notice: None,
            error: None,
            load_revision: 0,
            cancel_token: None,
        }
    }

    /// Return the label for the in-flight operation, if any.
    pub(super) fn busy_label(&self) -> Option<&str> {
        self.busy_label.as_deref()
    }

    /// Return the outcome of the last completed transfer, if any.
    pub(super) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Whether a comparison is currently in progress.
    pub(super) fn is_loading(&self) -> bool {
        self.loading
    }

    /// Return the error message, if any.
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Show `message` in the status bar until the next operation.
    pub(super) fn set_notice(&mut self, message: impl Into<SharedString>) {
        self.notice = Some(message.into());
    }

    /// Abort the in-flight comparison and invalidate its results. Returns
    /// whether a load was actually running.
    pub(super) fn stop(&mut self) -> bool {
        if !self.loading {
            return false;
        }
        self.load_revision += 1;
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
        }
        self.loading = false;
        self.busy_label = None;
        true
    }
}
