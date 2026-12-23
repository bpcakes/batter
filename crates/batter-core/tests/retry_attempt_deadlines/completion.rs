#[path = "../../../../test-support/dispatch.rs"]
mod test_dispatch;

use super::{options, policy};
use batter_core::{
    operation::{Interruption, OperationOwner},
    retry::{self, ReplaySafety, RetryDecision, RetryError, RetryExecutionError},
};
use std::{
    future::Future,
    pin::pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::time::Instant;
use tracing_subscriber::layer::SubscriberExt;

const CAP: Duration = Duration::from_secs(1);
const BACKOFF: Duration = Duration::from_millis(10);

fn elapse_in_poll(time: Duration) {
    // Awaiting advance would yield to the deadline timer before the attempt returns.
    let start = Instant::now();
    let mut tick = pin!(tokio::time::advance(time));
    let _ = tick.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert_eq!(start.elapsed(), time);
}

#[tokio::test(start_paused = true)]
async fn error_at_cap_keeps_the_previous_error_without_classifying_or_retrying() {
    let owner = OperationOwner::new(4 * CAP).unwrap();
    let mut classified = Vec::new();
    let result = retry::execute_with_options(
        owner.context(),
        "read.late-error",
        ReplaySafety::Idempotent,
        &policy(3, BACKOFF),
        options(CAP),
        |attempt| async move {
            match attempt.number {
                1 => Err("first"),
                2 => {
                    tokio::time::sleep(CAP / 2).await;
                    elapse_in_poll(CAP / 2);
                    assert_eq!(Instant::now(), attempt.context.deadline());
                    Err("late")
                }
                _ => Ok(()),
            }
        },
        |error| {
            classified.push(*error);
            RetryDecision::Retry
        },
    )
    .await;

    assert_eq!(classified, ["first"]);
    assert!(matches!(
        result,
        Err(RetryExecutionError::AttemptDeadlineExceeded {
            attempts: 2,
            last_error: Some("first"),
        })
    ));
    owner.context().check().unwrap();
}

#[tokio::test(start_paused = true)]
async fn legacy_success_must_finish_before_the_total_deadline() {
    for work in [CAP - Duration::from_nanos(1), CAP, 2 * CAP] {
        let owner = OperationOwner::new(CAP).unwrap();
        let result = retry::execute(
            owner.context(),
            "read.total",
            ReplaySafety::Never,
            &policy(1, BACKOFF),
            |_| async {
                elapse_in_poll(work);
                Ok::<_, ()>(42)
            },
            |_| panic!("unexpected classification"),
        )
        .await;
        if work < CAP {
            assert_eq!(result.unwrap(), 42);
        } else {
            assert!(
                matches!(
                    result,
                    Err(RetryError::Interrupted {
                        reason: Interruption::DeadlineExceeded,
                        attempts: 1,
                        last_error: None,
                    })
                ),
                "work took {work:?}, got {result:?}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn total_expiry_retains_the_returned_error_and_cancellation_still_wins() {
    for (total, reason) in [
        (CAP, Interruption::Cancelled),
        (CAP, Interruption::DeadlineExceeded),
        (4 * CAP, Interruption::Cancelled),
    ] {
        let owner = OperationOwner::new(total).unwrap();
        let result = retry::execute_with_options(
            owner.context(),
            "read.tied",
            ReplaySafety::Idempotent,
            &policy(2, BACKOFF),
            options(CAP),
            |_| async {
                elapse_in_poll(CAP);
                if reason == Interruption::Cancelled {
                    owner.cancel();
                }
                Err::<(), _>("late")
            },
            |_| panic!("a late error must not be classified"),
        )
        .await;
        assert!(matches!(
            result,
            Err(RetryExecutionError::Interrupted {
                reason: observed,
                attempts: 1,
                last_error: Some("late"),
            }) if observed == reason
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn later_attempt_total_expiry_retains_late_error_or_previous_error() {
    for (second, expected_error) in [(Ok(()), "first"), (Err("late"), "late")] {
        let owner = OperationOwner::new(CAP + BACKOFF).unwrap();
        let total_deadline = owner.context().deadline();
        let mut classified = Vec::new();
        let result = retry::execute_with_options(
            owner.context(),
            "read.later-total",
            ReplaySafety::Idempotent,
            &policy(3, BACKOFF),
            options(CAP),
            |attempt| async move {
                if attempt.number == 1 {
                    return Err("first");
                }
                assert_eq!(attempt.context.deadline(), total_deadline);
                elapse_in_poll(CAP);
                second
            },
            |error| {
                classified.push(*error);
                RetryDecision::Retry
            },
        )
        .await;
        assert_eq!(classified, ["first"]);
        assert!(matches!(
            result,
            Err(RetryExecutionError::Interrupted {
                reason: Interruption::DeadlineExceeded,
                attempts: 2,
                last_error: Some(retained),
            }) if retained == expected_error
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn late_completion_crossing_both_deadlines_uses_effective_deadline() {
    for total in [CAP, 2 * CAP] {
        for late_error in [false, true] {
            #[cfg(feature = "metrics")]
            let capture = super::capture::Capture::unbounded();
            #[cfg(feature = "metrics")]
            let _recorder =
                batter_core::telemetry::metrics::facade::set_default_local_recorder(&capture);

            let owner = OperationOwner::new(total).unwrap();
            let result = retry::execute_with_options(
                owner.context(),
                "read.late-success",
                ReplaySafety::Idempotent,
                &policy(2, BACKOFF),
                options(CAP),
                |_| async {
                    elapse_in_poll(3 * CAP);
                    if late_error { Err("late") } else { Ok(42) }
                },
                |_| panic!("unexpected classification"),
            )
            .await;
            let expected = match result {
                Err(RetryExecutionError::Interrupted {
                    reason: Interruption::DeadlineExceeded,
                    attempts: 1,
                    last_error,
                }) if total == CAP => {
                    assert_eq!(last_error, late_error.then_some("late"));
                    "deadline_exceeded"
                }
                Err(RetryExecutionError::AttemptDeadlineExceeded {
                    attempts: 1,
                    last_error: None,
                }) if total > CAP => "attempt_deadline_exceeded",
                _ => panic!("unexpected result with total budget {total:?}: {result:?}"),
            };
            #[cfg(feature = "metrics")]
            {
                use batter_core::telemetry::metrics::{RETRY_ATTEMPTS, RETRY_EXECUTIONS};
                assert_eq!(capture.samples(RETRY_ATTEMPTS).len(), 1);
                assert_eq!(
                    capture.count(RETRY_ATTEMPTS, &[("outcome", "deadline_exceeded")]),
                    1.0
                );
                assert_eq!(capture.samples(RETRY_EXECUTIONS).len(), 1);
                assert_eq!(
                    capture.count(RETRY_EXECUTIONS, &[("result", expected)]),
                    1.0
                );
            }
            let _ = expected;
        }
    }
}

#[derive(Clone, Default)]
struct ClosedSpans(Arc<Mutex<Vec<&'static str>>>);

impl<S> tracing_subscriber::Layer<S> for ClosedSpans
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if let Some(span) = ctx.span(&id) {
            self.0.lock().unwrap().push(span.name());
        }
    }
}

#[derive(Debug)]
struct SpanError {
    _span: tracing::Span,
}

#[test]
fn discarded_late_error_drops_nested_spans_under_attempt_dispatcher() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let _entered = runtime.enter();

    let closed = ClosedSpans::default();
    let first = test_dispatch::new(tracing_subscriber::registry().with(closed.clone()));
    let later = test_dispatch::new(tracing_subscriber::registry());
    let owner = OperationOwner::new(4 * CAP).unwrap();
    let retry_policy = policy(2, BACKOFF);
    let mut execution = Box::pin(retry::execute_with_options(
        owner.context(),
        "read.late-span",
        ReplaySafety::Idempotent,
        &retry_policy,
        options(CAP),
        |_| {
            let mut yielded = false;
            let mut span = None;
            std::future::poll_fn(move |_| {
                if !yielded {
                    yielded = true;
                    let parent = tracing::info_span!("late.parent");
                    span = Some(tracing::info_span!(parent: &parent, "late.child"));
                    return Poll::Pending;
                }
                elapse_in_poll(CAP);
                Poll::Ready(Err::<(), _>(SpanError {
                    _span: span.take().unwrap(),
                }))
            })
        },
        |_| panic!("unexpected classification"),
    ));

    tracing::dispatcher::with_default(&first, || {
        assert!(
            execution
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    });
    let outcome = tracing::dispatcher::with_default(&later, || {
        execution
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    });

    assert!(matches!(
        outcome,
        Poll::Ready(Err(RetryExecutionError::AttemptDeadlineExceeded {
            attempts: 1,
            last_error: None,
        }))
    ));
    assert_eq!(
        *closed.0.lock().unwrap(),
        ["late.child", "late.parent", "batter.operation"]
    );
}

#[derive(Debug)]
struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        panic!("discarded late outcome panicked during destruction");
    }
}

#[tokio::test(start_paused = true)]
async fn discarded_late_outcome_drop_panic_records_panicked_attempt_and_execution() {
    for late_error in [false, true] {
        #[cfg(feature = "metrics")]
        let capture = super::capture::Capture::unbounded();
        #[cfg(feature = "metrics")]
        let _recorder =
            batter_core::telemetry::metrics::facade::set_default_local_recorder(&capture);

        let task = tokio::spawn(async move {
            let owner = OperationOwner::new(4 * CAP).unwrap();
            retry::execute_with_options(
                owner.context(),
                "read.late-drop-panic",
                ReplaySafety::Idempotent,
                &policy(2, BACKOFF),
                options(CAP),
                move |_| async move {
                    elapse_in_poll(CAP);
                    if late_error {
                        Err(PanicOnDrop)
                    } else {
                        Ok(PanicOnDrop)
                    }
                },
                |_| panic!("unexpected classification"),
            )
            .await
        });

        assert!(task.await.unwrap_err().is_panic());
        #[cfg(feature = "metrics")]
        {
            use batter_core::telemetry::metrics::{RETRY_ATTEMPTS, RETRY_EXECUTIONS};
            assert_eq!(capture.samples(RETRY_ATTEMPTS).len(), 1);
            assert_eq!(
                capture.count(RETRY_ATTEMPTS, &[("outcome", "panicked")]),
                1.0
            );
            assert_eq!(capture.samples(RETRY_EXECUTIONS).len(), 1);
            assert_eq!(
                capture.count(RETRY_EXECUTIONS, &[("result", "panicked")]),
                1.0
            );
        }
    }
}
