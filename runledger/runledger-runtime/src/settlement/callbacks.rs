//! Callback and best-effort abort history reconciled against enclosing stop clocks.

use super::RuntimeTaskRecord;
use crate::RuntimeCallbackFailure;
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
            Self::None { .. } | Self::UncertainBoundary { .. } => None,
        }
    }

    #[must_use]
    pub(crate) const fn has_truncated_during_stop(self) -> bool {
        match self {
            Self::None {
                truncated_during_stop,
            }
            | Self::Exact {
                truncated_during_stop,
                ..
            } => truncated_during_stop > 0,
            Self::UncertainBoundary { .. } => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PriorInterruptions {
    count: NonZeroU64,
    latest_at: Instant,
}

#[derive(Default)]
pub(crate) struct CallbackObservations {
    pub(crate) callback_failures: Vec<RuntimeCallbackFailure>,
    pub(crate) history: RuntimeCallbackHistory,
    pub(crate) truncated_callback_panic_bytes: u64,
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

    fn combine(self, other: Self) -> RuntimeCallbackHistory {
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
        let (min_p1, max_p1) = self.prior_bounds();
        let (min_p2, max_p2) = other.prior_bounds();
        let (min_t1, max_t1) = self.truncated_bounds();
        let (min_t2, max_t2) = other.truncated_bounds();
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
    accounting: RingAccounting,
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
                accounting: RingAccounting::Exact {
                    prior,
                    truncated_during_stop: 0,
                },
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

        let accounting = match self.evicted {
            None => RingAccounting::Exact {
                prior: NonZeroU64::new(retained_prior_count).map(|count| PriorInterruptions {
                    count,
                    latest_at: retained_prior_latest.expect("nonzero prior count has timestamp"),
                }),
                truncated_during_stop: 0,
            },
            Some(window) if window.latest_at < started => RingAccounting::Exact {
                prior: Some(PriorInterruptions {
                    count: window.count.saturating_add(retained_prior_count),
                    latest_at: retained_prior_latest.unwrap_or(window.latest_at),
                }),
                truncated_during_stop: 0,
            },
            Some(window) if window.earliest_at >= started => RingAccounting::Exact {
                prior: None,
                truncated_during_stop: window.count.get(),
            },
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
    prior_callbacks: PriorRing<PriorCallback>,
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
            self.prior_callbacks.push(now, PriorCallback::new(failure));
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

    #[cfg(test)]
    pub(super) fn retained_panic_capacity(&self) -> usize {
        self.prior_callbacks
            .retained
            .iter()
            .map(|(_, entry)| entry.message_capacity())
            .sum()
    }

    pub(super) fn reconcile(
        &self,
        enclosing_stop_started: Option<Instant>,
        existing_descendants: &[RuntimeTaskRecord],
    ) -> (Vec<RuntimeTaskRecord>, CallbackObservations) {
        let callbacks = self.prior_callbacks.reconcile(enclosing_stop_started);
        let aborts = self.prior_aborts.reconcile(enclosing_stop_started);

        let mut truncated_callback_panic_bytes = 0_u64;
        let mut callback_failures = Vec::with_capacity(
            callbacks
                .promoted
                .len()
                .saturating_add(self.during_stop.len()),
        );
        for entry in callbacks.promoted {
            truncated_callback_panic_bytes =
                truncated_callback_panic_bytes.saturating_add(entry.truncated_message_bytes);
            callback_failures.push(entry.failure);
        }
        callback_failures.extend(self.during_stop.iter().cloned());

        let mut descendants = aborts.promoted;
        descendants.extend_from_slice(existing_descendants);

        (
            descendants,
            CallbackObservations {
                callback_failures,
                history: callbacks.accounting.combine(aborts.accounting),
                truncated_callback_panic_bytes,
            },
        )
    }
}
