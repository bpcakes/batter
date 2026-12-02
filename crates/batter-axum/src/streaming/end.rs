//! How an owned body ends: its outcome, the error that tells the transport,
//! and the wakeups a pending body waits on.

use crate::unwind::{Unwound, destroy, discard_superseded};
use batter_core::operation::Interruption;
use std::{
    fmt,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::Pin,
    task::{Context, Poll},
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

pub(super) enum WaitingFor {
    Source,
    AfterEmpty,
}

enum EmptyRetry {
    First,
    Retried,
    Paced(Pin<Box<Sleep>>),
}

/// The wakeups a pending body needs, allocated on its first pending poll.
/// Both hold the waker of the task that polled last.
pub(super) struct Wake {
    pub(super) idle_deadline: Instant,
    empty_retry: EmptyRetry,
    runtime: tokio::runtime::Id,
    timer: Pin<Box<Sleep>>,
    cancelled: Pin<Box<dyn Future<Output = ()> + Send>>,
    /// The bound the timer expires at.
    timeout: BodyEnd,
}

impl Wake {
    pub(super) fn bind_current_runtime(&mut self) {
        let Ok(current) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.runtime != current.id() {
            self.timer = Box::pin(tokio::time::sleep_until(self.timer.deadline()));
            if let EmptyRetry::Paced(timer) = &mut self.empty_retry {
                *timer = Box::pin(tokio::time::sleep_until(timer.deadline()));
            }
            self.runtime = current.id();
        }
    }

    pub(super) fn interruption(&mut self, cx: &mut Context<'_>) -> Option<BodyEnd> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            Some(BodyEnd::Cancelled)
        } else if self.timer.as_mut().poll(cx).is_ready() {
            Some(self.timeout)
        } else {
            None
        }
    }

    pub(super) fn retry_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BodyEnd>> {
        if let EmptyRetry::Paced(timer) = &mut self.empty_retry
            && timer.as_mut().poll(cx).is_pending()
        {
            return match self.interruption(cx) {
                Some(end) => Poll::Ready(Err(end)),
                None => Poll::Pending,
            };
        }
        Poll::Ready(Ok(()))
    }

    pub(super) fn schedule(&mut self, cx: &mut Context<'_>, waiting_for: WaitingFor) {
        if matches!(waiting_for, WaitingFor::Source) {
            return;
        }
        let deadline = self
            .timer
            .deadline()
            .min(Instant::now() + std::time::Duration::from_millis(1));
        match &mut self.empty_retry {
            EmptyRetry::First => {
                self.empty_retry = EmptyRetry::Retried;
                cx.waker().wake_by_ref();
                return;
            }
            EmptyRetry::Retried => {
                self.empty_retry = EmptyRetry::Paced(Box::pin(tokio::time::sleep_until(deadline)));
            }
            EmptyRetry::Paced(timer) => timer.as_mut().reset(deadline),
        }
        if let EmptyRetry::Paced(timer) = &mut self.empty_retry
            && timer.as_mut().poll(cx).is_ready()
        {
            cx.waker().wake_by_ref();
        }
    }

    pub(super) fn new(
        idle: Instant,
        total: Instant,
        cancelled: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            idle_deadline: idle,
            empty_retry: EmptyRetry::First,
            runtime: tokio::runtime::Handle::current().id(),
            timer: Box::pin(tokio::time::sleep_until(idle.min(total))),
            cancelled: Box::pin(cancelled),
            timeout: if idle < total {
                BodyEnd::IdleTimeout
            } else {
                BodyEnd::DeadlineExceeded
            },
        }
    }
}

/// Consume the ending in one operation under the hand-over dispatcher. Only
/// a successful teardown returns the kept value. A destructor that panics
/// leaves its payload here while the remaining values are destroyed.
pub(super) fn destroy_values<S, R: IntoIterator, K>(
    source: S,
    rejected: R,
    kept: K,
    wait: Option<Wake>,
    on_unwind: impl FnOnce(Unwound) -> K,
) -> K {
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
}

pub(super) fn propagate<K>(payload: Unwound) -> K {
    resume_unwind(payload)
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
            destroy_values((), values, (), None, propagate);
        }))
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"second value"));
        assert!(destroyed.load(Ordering::SeqCst));
    }

    #[test]
    fn abandonment_discards_a_secondary_failure_after_releasing_the_remaining_values() {
        let released = std::sync::Arc::new(AtomicBool::new(false));
        destroy_values(
            Original::First,
            [Original::Last(released.clone())],
            (),
            None,
            discard_superseded,
        );
        assert!(released.load(Ordering::SeqCst));
    }
}
