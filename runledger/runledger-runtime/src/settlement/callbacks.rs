//! Callback and best-effort abort history reconciled against enclosing stop clocks.

#[cfg(test)]
mod tests;

use super::RuntimeTaskRecord;
use crate::{
    RuntimeCallbackFailure,
    shutdown::{EnclosingStopClock, InterruptionTime, ShutdownSignal},
};
use std::{collections::VecDeque, num::NonZeroU64};
use tokio::time::Instant;

pub(crate) const MAX_RECENT_PRIOR_RECORDS: usize = 64;
/// Maximum UTF-8 bytes retained per pre-stop callback panic message in the
/// 64-entry reconciliation ring (at most 64 KiB across the entire ring).
pub(crate) const MAX_PRIOR_PANIC_MESSAGE_BYTES: usize = 1024;

/// Pre-forwarding callback and best-effort-abort interruption accounting after
/// reconciling any enclosing process stop clock.
///
/// ```no_run
/// use runledger_runtime::{RuntimeCallbackHistory, RuntimeShutdownReport};
///
/// fn has_uncertain_eviction(report: &RuntimeShutdownReport) -> bool {
///     matches!(
///         report.callback_history(),
///         RuntimeCallbackHistory::UncertainBoundary { .. }
///     )
/// }
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeCallbackHistory {
    /// Zero interruptions occurred before shutdown; `truncated_during_stop`
    /// records any stop-time interruptions evicted from the 64-entry ring before
    /// an enclosing stop clock arrived.
    None {
        /// Exact count of stop-time interruptions evicted from the ring.
        truncated_during_stop: u64,
    },
    /// Exact nonzero historical count and latest pre-stop timestamp;
    /// `truncated_during_stop` records any stop-time interruptions evicted from
    /// the ring before an enclosing stop clock arrived.
    Exact {
        /// Exact count of interruptions strictly before shutdown began.
        prior_count: NonZeroU64,
        /// Monotonic timestamp of the most recent pre-stop interruption.
        latest_prior_at: Instant,
        /// Exact count of stop-time interruptions evicted from the ring.
        truncated_during_stop: u64,
    },
    /// Three or more evicted entries spanned an enclosing stop timestamp before
    /// that clock arrived, so the exact split between historical and stop-time
    /// evictions (and the latest pre-stop timestamp) cannot be recovered.
    UncertainBoundary {
        /// Proven inclusive lower bound on historical interruptions (`>= 1`).
        min_prior_count: NonZeroU64,
        /// Proven inclusive upper bound on historical interruptions (`> min_prior_count`).
        max_prior_count: NonZeroU64,
        /// Proven inclusive lower bound on evicted stop-time interruptions (`>= 1`).
        min_truncated_during_stop: NonZeroU64,
        /// Proven inclusive upper bound on evicted stop-time interruptions (`> min_truncated_during_stop`).
        max_truncated_during_stop: NonZeroU64,
    },
    /// The native stop request had not arrived for one or more interruptions,
    /// but clock sampling failed. An enclosing stop can precede those events.
    /// Both cleanup policies deny a permit.
    ///
    /// Migration: exhaustive matches on `RuntimeCallbackHistory` must also
    /// handle `Unsampled` when the owning clock could not be read.
    #[non_exhaustive]
    Unsampled {
        /// Total interruptions observed before the native request without a timestamp.
        unsampled_before_native_stop: NonZeroU64,
        /// Inclusive lower bound on interruptions before the reconciled stop.
        min_prior_count: u64,
        /// Inclusive upper bound on interruptions before the reconciled stop.
        max_prior_count: u64,
        /// Inclusive lower bound on evicted, timestamped stop-time interruptions.
        min_truncated_during_stop: u64,
        /// Inclusive upper bound on evicted, timestamped stop-time interruptions.
        max_truncated_during_stop: u64,
    },
}

impl Default for RuntimeCallbackHistory {
    fn default() -> Self {
        Self::None {
            truncated_during_stop: 0,
        }
    }
}

impl RuntimeCallbackHistory {
    #[must_use]
    pub(crate) const fn min_prior_count(self) -> u64 {
        match self {
            Self::None { .. } => 0,
            Self::Unsampled {
                min_prior_count, ..
            } => min_prior_count,
            Self::Exact { prior_count, .. } => prior_count.get(),
            Self::UncertainBoundary {
                min_prior_count, ..
            } => min_prior_count.get(),
        }
    }

    #[must_use]
    pub(crate) const fn exact_latest_prior_at(self) -> Option<Instant> {
        match self {
            Self::Exact {
                latest_prior_at, ..
            } => Some(latest_prior_at),
            Self::None { .. } | Self::UncertainBoundary { .. } | Self::Unsampled { .. } => None,
        }
    }

    #[must_use]
    pub(crate) const fn min_evicted_during_stop(self) -> Option<NonZeroU64> {
        match self {
            Self::None {
                truncated_during_stop,
            }
            | Self::Exact {
                truncated_during_stop,
                ..
            } => NonZeroU64::new(truncated_during_stop),
            Self::UncertainBoundary {
                min_truncated_during_stop,
                ..
            } => Some(min_truncated_during_stop),
            Self::Unsampled {
                min_truncated_during_stop,
                ..
            } => NonZeroU64::new(min_truncated_during_stop),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PriorInterruptions {
    count: NonZeroU64,
    latest_at: Instant,
}

#[derive(Default)]
pub(crate) struct DescendantObservations {
    pub(crate) records: Vec<RuntimeTaskRecord>,
    pub(crate) callback_failures: Vec<RuntimeCallbackFailure>,
    pub(super) unsampled_callbacks: Vec<RuntimeCallbackFailure>,
    pub(super) unsampled_aborts: Vec<RuntimeTaskRecord>,
    pub(crate) history: RuntimeCallbackHistory,
    pub(crate) truncated_callback_panic_bytes: u64,
    // Only the still-historical, bounded rings can change classification.
    pending: Option<Box<(EnclosingStopClock, PriorHistory)>>,
}

impl DescendantObservations {
    pub(crate) fn finalize(&mut self) {
        if let Some(pending) = self.pending.take() {
            let (clock, mut prior) = *pending;
            prior.reconcile(clock.started_at(), self);
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        records: Vec<RuntimeTaskRecord>,
        callback_failures: Vec<RuntimeCallbackFailure>,
        history: RuntimeCallbackHistory,
    ) -> Self {
        Self {
            records,
            callback_failures,
            history,
            ..Self::default()
        }
    }
}

#[derive(Clone)]
struct PriorCallback {
    failure: RuntimeCallbackFailure,
    truncated_message_bytes: u64,
}

impl PriorCallback {
    fn new(failure: RuntimeCallbackFailure) -> Self {
        match failure {
            RuntimeCallbackFailure::Panicked {
                callback,
                mut message,
            } => {
                if message.len() > MAX_PRIOR_PANIC_MESSAGE_BYTES {
                    let kept = message.floor_char_boundary(MAX_PRIOR_PANIC_MESSAGE_BYTES);
                    let truncated_message_bytes = (message.len() - kept) as u64;
                    let mut bounded = String::with_capacity(kept);
                    bounded.push_str(&message[..kept]);
                    drop(message);
                    Self {
                        failure: RuntimeCallbackFailure::Panicked {
                            callback,
                            message: bounded,
                        },
                        truncated_message_bytes,
                    }
                } else {
                    message.shrink_to_fit();
                    Self {
                        failure: RuntimeCallbackFailure::Panicked { callback, message },
                        truncated_message_bytes: 0,
                    }
                }
            }
            other => Self {
                failure: other,
                truncated_message_bytes: 0,
            },
        }
    }

    #[cfg(test)]
    fn message_capacity(&self) -> usize {
        match &self.failure {
            RuntimeCallbackFailure::Panicked { message, .. } => message.capacity(),
            RuntimeCallbackFailure::TimedOut { .. }
            | RuntimeCallbackFailure::LeaseMaintenance { .. } => 0,
        }
    }
}

#[derive(Clone, Copy)]
struct EvictedWindow {
    count: NonZeroU64,
    earliest_at: Instant,
    latest_at: Instant,
}

enum RingAccounting {
    Exact {
        prior: Option<PriorInterruptions>,
        truncated_during_stop: u64,
    },
    UncertainBoundary {
        min_prior: NonZeroU64,
        max_prior: NonZeroU64,
        min_truncated_during_stop: NonZeroU64,
        max_truncated_during_stop: NonZeroU64,
    },
}

impl RingAccounting {
    fn prior_bounds(&self) -> (u64, u64) {
        match self {
            Self::Exact { prior, .. } => {
                let count = prior.map_or(0, |prior| prior.count.get());
                (count, count)
            }
            Self::UncertainBoundary {
                min_prior,
                max_prior,
                ..
            } => (min_prior.get(), max_prior.get()),
        }
    }

    fn truncated_bounds(&self) -> (u64, u64) {
        match self {
            Self::Exact {
                truncated_during_stop,
                ..
            } => (*truncated_during_stop, *truncated_during_stop),
            Self::UncertainBoundary {
                min_truncated_during_stop,
                max_truncated_during_stop,
                ..
            } => (
                min_truncated_during_stop.get(),
                max_truncated_during_stop.get(),
            ),
        }
    }

    fn combine(
        self,
        other: Self,
        unsampled: u64,
        enclosing_stop: Option<Instant>,
    ) -> RuntimeCallbackHistory {
        let (min_p1, max_p1) = self.prior_bounds();
        let (min_p2, max_p2) = other.prior_bounds();
        let (min_t1, max_t1) = self.truncated_bounds();
        let (min_t2, max_t2) = other.truncated_bounds();
        if let Some(count) = NonZeroU64::new(unsampled) {
            // Only native request ordering survives a failed clock sample.
            let proven_prior = if enclosing_stop.is_none() {
                unsampled
            } else {
                0
            };
            return RuntimeCallbackHistory::Unsampled {
                unsampled_before_native_stop: count,
                min_prior_count: min_p1.saturating_add(min_p2).saturating_add(proven_prior),
                max_prior_count: max_p1.saturating_add(max_p2).saturating_add(unsampled),
                min_truncated_during_stop: min_t1.saturating_add(min_t2),
                max_truncated_during_stop: max_t1.saturating_add(max_t2),
            };
        }
        if let (
            Self::Exact {
                prior: first,
                truncated_during_stop: first_trunc,
            },
            Self::Exact {
                prior: second,
                truncated_during_stop: second_trunc,
            },
        ) = (&self, &other)
        {
            let truncated_during_stop = first_trunc.saturating_add(*second_trunc);
            return match merge_prior(*first, *second) {
                None => RuntimeCallbackHistory::None {
                    truncated_during_stop,
                },
                Some(prior) => RuntimeCallbackHistory::Exact {
                    prior_count: prior.count,
                    latest_prior_at: prior.latest_at,
                    truncated_during_stop,
                },
            };
        }
        RuntimeCallbackHistory::UncertainBoundary {
            min_prior_count: NonZeroU64::new(min_p1.saturating_add(min_p2))
                .expect("uncertain boundary retains >= 1 prior interruption"),
            max_prior_count: NonZeroU64::new(max_p1.saturating_add(max_p2))
                .expect("uncertain boundary retains >= 2 upper-bound prior interruptions"),
            min_truncated_during_stop: NonZeroU64::new(min_t1.saturating_add(min_t2))
                .expect("uncertain boundary retains >= 1 truncated stop interruption"),
            max_truncated_during_stop: NonZeroU64::new(max_t1.saturating_add(max_t2))
                .expect("uncertain boundary retains >= 2 upper-bound truncated stop interruptions"),
        }
    }
}

#[derive(Clone)]
struct PriorRing<T> {
    evicted: Option<EvictedWindow>,
    unsampled_count: u64,
    retained: VecDeque<(Option<Instant>, T)>,
}

impl<T> Default for PriorRing<T> {
    fn default() -> Self {
        Self {
            evicted: None,
            unsampled_count: 0,
            retained: VecDeque::new(),
        }
    }
}

struct ReconciledRing<T> {
    promoted: Vec<T>,
    unsampled: Vec<T>,
    accounting: RingAccounting,
}

impl<T> PriorRing<T> {
    // Every collector samples the supervisor's captured runtime clock while
    // holding the registry mutex, including terminal harvests on other threads.
    fn push(&mut self, now: Option<Instant>, item: T) {
        if now.is_none() {
            self.unsampled_count = self.unsampled_count.saturating_add(1);
        }
        if self.retained.len() == MAX_RECENT_PRIOR_RECORDS
            && let Some((Some(evicted_at), _)) = self.retained.pop_front()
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
            .saturating_add(self.unsampled_count)
            .saturating_add(self.retained.iter().filter(|(at, _)| at.is_some()).count() as u64)
    }

    fn reconcile(&mut self, enclosing_stop_started: Option<Instant>) -> ReconciledRing<T> {
        let mut promoted = Vec::new();
        let mut unsampled = Vec::new();
        for (at, item) in std::mem::take(&mut self.retained) {
            match at {
                Some(at) if enclosing_stop_started.is_some_and(|stop| at >= stop) => {
                    promoted.push(item)
                }
                Some(at) => self.retained.push_back((Some(at), item)),
                None => unsampled.push(item),
            }
        }
        let retained_prior_count = self.retained.len() as u64;
        let retained_prior_latest = self.retained.back().and_then(|(at, _)| *at);

        let accounting = match self.evicted {
            None => RingAccounting::Exact {
                prior: NonZeroU64::new(retained_prior_count).map(|count| PriorInterruptions {
                    count,
                    latest_at: retained_prior_latest.expect("nonzero prior count has timestamp"),
                }),
                truncated_during_stop: 0,
            },
            Some(window)
                if enclosing_stop_started.is_none_or(|started| window.latest_at < started) =>
            {
                RingAccounting::Exact {
                    prior: Some(PriorInterruptions {
                        count: window.count.saturating_add(retained_prior_count),
                        latest_at: retained_prior_latest.unwrap_or(window.latest_at),
                    }),
                    truncated_during_stop: 0,
                }
            }
            Some(window)
                if enclosing_stop_started.is_some_and(|started| window.earliest_at >= started) =>
            {
                RingAccounting::Exact {
                    prior: None,
                    truncated_during_stop: window.count.get(),
                }
            }
            // Exactly two evicted records (`earliest_at < started <= latest_at`)
            // leave one historical record at `earliest_at` and one stop-time record.
            Some(window) if window.count.get() == 2 => RingAccounting::Exact {
                prior: Some(PriorInterruptions {
                    count: NonZeroU64::MIN,
                    latest_at: window.earliest_at,
                }),
                truncated_during_stop: 1,
            },
            Some(window) => {
                let upper =
                    NonZeroU64::new(window.count.get() - 1).expect("mixed window has >= 3 entries");
                RingAccounting::UncertainBoundary {
                    min_prior: NonZeroU64::MIN,
                    max_prior: upper,
                    min_truncated_during_stop: NonZeroU64::MIN,
                    max_truncated_during_stop: upper,
                }
            }
        };

        ReconciledRing {
            promoted,
            unsampled,
            accounting,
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
    prior: PriorHistory,
}

#[derive(Clone, Default)]
struct PriorHistory {
    callbacks: PriorRing<PriorCallback>,
    aborts: PriorRing<RuntimeTaskRecord>,
}

impl CallbackHistory {
    pub(super) fn record_callback(
        &mut self,
        time: InterruptionTime,
        failure: RuntimeCallbackFailure,
    ) {
        match time {
            InterruptionTime::BeforeStop { sampled_at } => self
                .prior
                .callbacks
                .push(sampled_at, PriorCallback::new(failure)),
            InterruptionTime::DuringStop => self.during_stop.push(failure),
        }
    }

    pub(super) fn record_prior_abort(&mut self, now: Option<Instant>, record: RuntimeTaskRecord) {
        self.prior.aborts.push(now, record);
    }

    #[cfg(test)]
    pub(super) fn unreconciled_snapshot(&self) -> (Vec<RuntimeCallbackFailure>, u64) {
        (
            self.during_stop.clone(),
            self.prior
                .callbacks
                .total_count()
                .saturating_add(self.prior.aborts.total_count()),
        )
    }

    #[cfg(test)]
    pub(super) fn retained_panic_capacity(&self) -> usize {
        self.prior
            .callbacks
            .retained
            .iter()
            .map(|(_, entry)| entry.message_capacity())
            .sum()
    }

    pub(super) fn snapshot(
        &self,
        shutdown: Option<&ShutdownSignal>,
        records: &[RuntimeTaskRecord],
    ) -> DescendantObservations {
        let mut observed = DescendantObservations {
            records: records.to_vec(),
            callback_failures: self.during_stop.clone(),
            ..DescendantObservations::default()
        };
        if let Some(shutdown) = shutdown {
            let clock = shutdown.enclosing_clock();
            let mut prior = self.prior.clone();
            prior.reconcile(clock.started_at(), &mut observed);
            if observed.history.min_prior_count() > 0 {
                observed.pending = Some(Box::new((clock, prior)));
            }
        }
        observed
    }
}

impl PriorHistory {
    // Each tighter cutoff promotes an additional suffix. Keep the eviction
    // windows intact so their bounds can be recomputed at the new cutoff.
    fn reconcile(&mut self, started: Option<Instant>, observed: &mut DescendantObservations) {
        let callbacks = self.callbacks.reconcile(started);
        let aborts = self.aborts.reconcile(started);
        let unsampled = self
            .callbacks
            .unsampled_count
            .saturating_add(self.aborts.unsampled_count);
        observed.history = callbacks
            .accounting
            .combine(aborts.accounting, unsampled, started);
        observed.unsampled_aborts.extend(aborts.unsampled);
        let mut retain_failure = |entry: PriorCallback| {
            observed.truncated_callback_panic_bytes = observed
                .truncated_callback_panic_bytes
                .saturating_add(entry.truncated_message_bytes);
            entry.failure
        };
        observed
            .unsampled_callbacks
            .extend(callbacks.unsampled.into_iter().map(&mut retain_failure));
        observed.records.splice(..0, aborts.promoted);
        observed
            .callback_failures
            .splice(..0, callbacks.promoted.into_iter().map(retain_failure));
    }
}
