//! Callback and best-effort abort history reconciled against enclosing stop clocks.

use super::RuntimeTaskRecord;
use crate::RuntimeCallbackFailure;
use std::{collections::VecDeque, num::NonZeroU64};
use tokio::time::Instant;

pub(crate) const MAX_RECENT_PRIOR_RECORDS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PriorInterruptions {
    pub(crate) count: NonZeroU64,
    pub(crate) latest_at: Instant,
}

#[derive(Default)]
pub(crate) struct CallbackObservations {
    pub(crate) callback_failures: Vec<RuntimeCallbackFailure>,
    pub(crate) prior: Option<PriorInterruptions>,
    pub(crate) truncated_stop_interruptions: u64,
}

#[derive(Clone, Copy)]
struct EvictedWindow {
    count: NonZeroU64,
    earliest_at: Instant,
    latest_at: Instant,
}

struct PriorRing<T> {
    evicted: Option<EvictedWindow>,
    retained: VecDeque<(Instant, T)>,
}

impl<T> Default for PriorRing<T> {
    fn default() -> Self {
        Self {
            evicted: None,
            retained: VecDeque::new(),
        }
    }
}

struct ReconciledRing<T> {
    promoted: Vec<T>,
    prior: Option<PriorInterruptions>,
    truncated_stop_interruptions: u64,
}

impl<T: Clone> PriorRing<T> {
    // Timestamps are sampled under `TaskRegistry`'s mutex so insertion order is
    // monotonic in `Instant`.
    fn push(&mut self, now: Instant, item: T) {
        if self.retained.len() == MAX_RECENT_PRIOR_RECORDS
            && let Some((evicted_at, _)) = self.retained.pop_front()
        {
            self.evicted = Some(match self.evicted {
                None => EvictedWindow {
                    count: NonZeroU64::MIN,
                    earliest_at: evicted_at,
                    latest_at: evicted_at,
                },
                Some(window) => EvictedWindow {
                    count: window.count.saturating_add(1),
                    earliest_at: window.earliest_at,
                    latest_at: window.latest_at.max(evicted_at),
                },
            });
        }
        self.retained.push_back((now, item));
    }

    #[cfg(test)]
    fn total_count(&self) -> u64 {
        self.evicted
            .map_or(0, |window| window.count.get())
            .saturating_add(self.retained.len() as u64)
    }

    fn reconcile(&self, enclosing_stop_started: Option<Instant>) -> ReconciledRing<T> {
        let Some(started) = enclosing_stop_started else {
            let count = self
                .evicted
                .map_or(0, |window| window.count.get())
                .saturating_add(self.retained.len() as u64);
            let prior = NonZeroU64::new(count).map(|count| PriorInterruptions {
                count,
                latest_at: self
                    .retained
                    .back()
                    .map(|(at, _)| *at)
                    .or_else(|| self.evicted.map(|window| window.latest_at))
                    .expect("nonzero prior ring retains a timestamp"),
            });
            return ReconciledRing {
                promoted: Vec::new(),
                prior,
                truncated_stop_interruptions: 0,
            };
        };

        let mut retained_prior_latest = None;
        let mut retained_prior_count = 0_u64;
        let mut promoted = Vec::new();
        for (at, item) in &self.retained {
            if *at < started {
                retained_prior_count = retained_prior_count.saturating_add(1);
                retained_prior_latest = Some(*at);
            } else {
                promoted.push(item.clone());
            }
        }

        let (prior, truncated_stop_interruptions) = match self.evicted {
            None => (
                NonZeroU64::new(retained_prior_count).map(|count| PriorInterruptions {
                    count,
                    latest_at: retained_prior_latest.expect("nonzero prior count has timestamp"),
                }),
                0,
            ),
            Some(window) if window.latest_at < started => {
                let count = window.count.saturating_add(retained_prior_count);
                let latest_at = retained_prior_latest.unwrap_or(window.latest_at);
                (Some(PriorInterruptions { count, latest_at }), 0)
            }
            Some(window) if window.earliest_at >= started => (None, window.count.get()),
            Some(window) => (
                Some(PriorInterruptions {
                    count: NonZeroU64::MIN,
                    latest_at: window.earliest_at,
                }),
                window.count.get().saturating_sub(1),
            ),
        };

        ReconciledRing {
            promoted,
            prior,
            truncated_stop_interruptions,
        }
    }
}

fn merge_prior(
    first: Option<PriorInterruptions>,
    second: Option<PriorInterruptions>,
) -> Option<PriorInterruptions> {
    match (first, second) {
        (None, other) | (other, None) => other,
        (Some(a), Some(b)) => Some(PriorInterruptions {
            count: a.count.saturating_add(b.count.get()),
            latest_at: a.latest_at.max(b.latest_at),
        }),
    }
}

#[derive(Default)]
pub(super) struct CallbackHistory {
    during_stop: Vec<RuntimeCallbackFailure>,
    prior_callbacks: PriorRing<RuntimeCallbackFailure>,
    prior_aborts: PriorRing<RuntimeTaskRecord>,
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
            self.prior_callbacks.push(now, failure);
        }
    }

    pub(super) fn record_prior_abort(&mut self, now: Instant, record: RuntimeTaskRecord) {
        self.prior_aborts.push(now, record);
    }

    #[cfg(test)]
    pub(super) fn unreconciled_snapshot(&self) -> (Vec<RuntimeCallbackFailure>, u64) {
        (
            self.during_stop.clone(),
            self.prior_callbacks
                .total_count()
                .saturating_add(self.prior_aborts.total_count()),
        )
    }

    pub(super) fn reconcile(
        &self,
        enclosing_stop_started: Option<Instant>,
        existing_descendants: &[RuntimeTaskRecord],
    ) -> (Vec<RuntimeTaskRecord>, CallbackObservations) {
        let callbacks = self.prior_callbacks.reconcile(enclosing_stop_started);
        let aborts = self.prior_aborts.reconcile(enclosing_stop_started);

        let mut callback_failures = callbacks.promoted;
        callback_failures.extend(self.during_stop.iter().cloned());

        let mut descendants = aborts.promoted;
        descendants.extend_from_slice(existing_descendants);

        (
            descendants,
            CallbackObservations {
                callback_failures,
                prior: merge_prior(callbacks.prior, aborts.prior),
                truncated_stop_interruptions: callbacks
                    .truncated_stop_interruptions
                    .saturating_add(aborts.truncated_stop_interruptions),
            },
        )
    }
}
