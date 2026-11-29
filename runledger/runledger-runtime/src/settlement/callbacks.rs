//! Callback and best-effort abort history reconciled against enclosing stop clocks.

use super::RuntimeTaskRecord;
use crate::RuntimeCallbackFailure;
use std::collections::VecDeque;
use tokio::time::Instant;

const MAX_RECENT_PRIOR_RECORDS: usize = 64;

// Entries are appended in monotonic `Instant::now()` order, so the newest
// interruption is always retained even if the bounded ring wraps; any overlap
// with an enclosing stop (`at >= started`) therefore unconditionally produces
// at least one stop-time failure and denies historical-only classification.
#[derive(Default)]
pub(super) struct CallbackHistory {
    during_stop: Vec<RuntimeCallbackFailure>,
    prior_count: u64,
    recent_prior_callbacks: VecDeque<(Instant, RuntimeCallbackFailure)>,
    recent_prior_aborts: VecDeque<(Instant, RuntimeTaskRecord)>,
}

pub(super) struct ReconciledCallbacks {
    pub(super) descendants: Vec<RuntimeTaskRecord>,
    pub(super) callback_failures: Vec<RuntimeCallbackFailure>,
    pub(super) prior_callback_interruptions: u64,
}

impl CallbackHistory {
    pub(super) fn record_callback(
        &mut self,
        stopping: bool,
        now: Instant,
        failure: RuntimeCallbackFailure,
    ) {
        if stopping {
            self.during_stop.push(failure);
        } else {
            self.prior_count = self.prior_count.saturating_add(1);
            if self.recent_prior_callbacks.len() == MAX_RECENT_PRIOR_RECORDS {
                self.recent_prior_callbacks.pop_front();
            }
            self.recent_prior_callbacks.push_back((now, failure));
        }
    }

    pub(super) fn record_prior_abort(&mut self, now: Instant, record: RuntimeTaskRecord) {
        self.prior_count = self.prior_count.saturating_add(1);
        if self.recent_prior_aborts.len() == MAX_RECENT_PRIOR_RECORDS {
            self.recent_prior_aborts.pop_front();
        }
        self.recent_prior_aborts.push_back((now, record));
    }

    #[cfg(test)]
    pub(super) fn unreconciled_snapshot(&self) -> (Vec<RuntimeCallbackFailure>, u64) {
        (self.during_stop.clone(), self.prior_count)
    }

    pub(super) fn reconcile(
        &self,
        enclosing_stop_started: Option<Instant>,
        existing_descendants: &[RuntimeTaskRecord],
    ) -> ReconciledCallbacks {
        let Some(started) = enclosing_stop_started else {
            return ReconciledCallbacks {
                descendants: existing_descendants.to_vec(),
                callback_failures: self.during_stop.clone(),
                prior_callback_interruptions: self.prior_count,
            };
        };

        let mut callback_failures: Vec<RuntimeCallbackFailure> = self
            .recent_prior_callbacks
            .iter()
            .filter(|(at, _)| *at >= started)
            .map(|(_, failure)| failure.clone())
            .collect();
        let promoted_callbacks = callback_failures.len() as u64;
        callback_failures.extend(self.during_stop.iter().cloned());

        let mut descendants: Vec<RuntimeTaskRecord> = self
            .recent_prior_aborts
            .iter()
            .filter(|(at, _)| *at >= started)
            .map(|(_, record)| record.clone())
            .collect();
        let promoted_aborts = descendants.len() as u64;
        descendants.extend_from_slice(existing_descendants);

        ReconciledCallbacks {
            descendants,
            callback_failures,
            prior_callback_interruptions: self
                .prior_count
                .saturating_sub(promoted_callbacks.saturating_add(promoted_aborts)),
        }
    }
}
