//! How an owned body ends: its outcome, the error that tells the transport,
//! and the wakeups a pending body waits on.

use batter_core::operation::Interruption;
use std::{
    fmt,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::Pin,
};
use tokio::time::{Instant, Sleep};

/// How an owned body ended, as its completion event names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BodyEnd {
    Completed,
    Failed,
    DeadlineExceeded,
    IdleTimeout,
    Cancelled,
    Panicked,
    Dropped,
}

impl BodyEnd {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::IdleTimeout => "idle_timeout",
            Self::Cancelled => "cancelled",
            Self::Panicked => "panicked",
            Self::Dropped => "dropped",
        }
    }

    pub(super) const fn interrupted(reason: Interruption) -> Self {
        match reason {
            Interruption::DeadlineExceeded => Self::DeadlineExceeded,
            Interruption::Cancelled => Self::Cancelled,
        }
    }
}

/// The error a library-ended body yields, so the transport truncates the
/// message. It carries only the body's outcome.
#[derive(Debug)]
pub(super) struct BodyInterrupted(pub(super) BodyEnd);

impl fmt::Display for BodyInterrupted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "response body ended: {}", self.0.label())
    }
}

impl std::error::Error for BodyInterrupted {}

/// The wakeups a pending body needs, allocated on its first pending poll.
/// Both hold the waker of the task that polled last.
pub(super) struct Wake {
    pub(super) timer: Pin<Box<Sleep>>,
    pub(super) cancelled: Pin<Box<dyn Future<Output = ()> + Send>>,
    /// The bound the timer expires at.
    pub(super) timeout: BodyEnd,
}

impl Wake {
    pub(super) fn new(
        idle: Instant,
        total: Instant,
        cancelled: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            timer: Box::pin(tokio::time::sleep_until(idle.min(total))),
            cancelled: Box::pin(cancelled),
            timeout: if idle < total {
                BodyEnd::IdleTimeout
            } else {
                BodyEnd::DeadlineExceeded
            },
        }
    }

    /// The armed bound's outcome once its instant has passed, so a source
    /// that becomes ready only after its wait expired does not extend it.
    pub(super) fn due(&self) -> Option<BodyEnd> {
        (self.timer.deadline() <= Instant::now()).then_some(self.timeout)
    }
}

/// Consume the ending in one operation under the hand-over dispatcher. Only
/// a successful teardown returns the kept value. A destructor that panics
/// leaves its payload here while the remaining values are destroyed.
pub(super) fn destroy_values<S, R: IntoIterator, K>(
    under: &tracing::Dispatch,
    source: S,
    rejected: R,
    kept: K,
    wait: Option<Wake>,
    on_unwind: impl FnOnce(Unwound) -> K,
) -> K {
    tracing::dispatcher::with_default(under, || {
        let mut unwound = None;
        destroy(source, &mut unwound);
        for value in rejected {
            destroy(value, &mut unwound);
        }
        if let Some(first) = unwound {
            let failure = match catch_unwind(AssertUnwindSafe(|| drop(kept))) {
                Ok(()) => first,
                Err(later) => {
                    discard_superseded(first);
                    later
                }
            };
            drop(wait);
            return on_unwind(failure);
        }
        drop(wait);
        kept
    })
}

pub(super) type Unwound = Box<dyn std::any::Any + Send>;

pub(super) fn propagate<K>(payload: Unwound) -> K {
    resume_unwind(payload)
}

/// Keep the latest unwind. Dispose of the earlier payload with its panic
/// caught too. If that disposal creates another opaque payload, releasing it
/// could recurse indefinitely or unwind into still-owned values. As in core
/// startup cleanup, retain that allocation without invoking its destructor.
fn destroy<T>(value: T, unwound: &mut Option<Unwound>) {
    if let Err(later) = catch_unwind(AssertUnwindSafe(|| drop(value)))
        && let Some(earlier) = unwound.replace(later)
    {
        discard_superseded(earlier);
    }
}

pub(super) fn discard_superseded(earlier: Unwound) {
    if let Err(disposal) = catch_unwind(AssertUnwindSafe(|| drop(earlier)))
        && !disposal.is::<String>()
        && !disposal.is::<&'static str>()
    {
        std::mem::forget(disposal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Bytes, http::HeaderValue};
    use std::{
        panic::panic_any,
        sync::atomic::{AtomicBool, Ordering},
    };

    struct Superseded;
    struct Replacement;
    impl Drop for Superseded {
        fn drop(&mut self) {
            panic_any(Replacement);
        }
    }
    impl Drop for Replacement {
        fn drop(&mut self) {
            panic!("replacement payload released");
        }
    }

    enum Original {
        First,
        Second,
        Last(std::sync::Arc<AtomicBool>),
    }
    impl AsRef<[u8]> for Original {
        fn as_ref(&self) -> &[u8] {
            b"value"
        }
    }
    impl Drop for Original {
        fn drop(&mut self) {
            match self {
                Self::First => panic_any(Superseded),
                Self::Second => panic!("second value"),
                Self::Last(destroyed) => {
                    destroyed.store(!std::thread::panicking(), Ordering::SeqCst)
                }
            }
        }
    }

    #[test]
    fn panicking_payload_disposal_keeps_remaining_trailer_destruction_outside_the_unwind() {
        let destroyed = std::sync::Arc::new(AtomicBool::new(false));
        let values = [
            Original::First,
            Original::Second,
            Original::Last(destroyed.clone()),
        ]
        .map(|owner| HeaderValue::from_maybe_shared(Bytes::from_owner(owner)).unwrap());
        let panic = catch_unwind(AssertUnwindSafe(|| {
            destroy_values(&tracing::Dispatch::none(), (), values, (), None, propagate);
        }))
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"second value"));
        assert!(destroyed.load(Ordering::SeqCst));
    }

    #[test]
    fn abandonment_discards_a_secondary_failure_after_releasing_the_remaining_values() {
        let released = std::sync::Arc::new(AtomicBool::new(false));
        destroy_values(
            &tracing::Dispatch::none(),
            Original::First,
            [Original::Last(released.clone())],
            (),
            None,
            discard_superseded,
        );
        assert!(released.load(Ordering::SeqCst));
    }
}
