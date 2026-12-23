use super::{options, policy};
use batter_core::{
    operation::{Interruption, OperationOwner},
    retry::{self, ReplaySafety, RetryDecision, RetryError, RetryExecutionError},
};
use std::{
    pin::pin,
    task::{Context, Waker},
    time::Duration,
};
use tokio::time::Instant;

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
    for reason in [Interruption::Cancelled, Interruption::DeadlineExceeded] {
        let owner = OperationOwner::new(CAP).unwrap();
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

#[cfg(feature = "metrics")]
#[tokio::test(start_paused = true)]
async fn late_completion_records_the_effective_deadline_once() {
    use super::capture::Capture;
    use batter_core::telemetry::metrics::{RETRY_ATTEMPTS, RETRY_EXECUTIONS, facade};

    for total in [CAP, 2 * CAP] {
        let capture = Capture::unbounded();
        let _recorder = facade::set_default_local_recorder(&capture);
        let owner = OperationOwner::new(total).unwrap();
        let result = retry::execute_with_options(
            owner.context(),
            "read.late-success",
            ReplaySafety::Idempotent,
            &policy(2, BACKOFF),
            options(CAP),
            |_| async {
                elapse_in_poll(3 * CAP);
                Ok::<_, ()>(42)
            },
            |_| panic!("unexpected classification"),
        )
        .await;
        let expected = match result {
            Err(RetryExecutionError::Interrupted {
                reason: Interruption::DeadlineExceeded,
                ..
            }) if total == CAP => "deadline_exceeded",
            Err(RetryExecutionError::AttemptDeadlineExceeded { .. }) if total > CAP => {
                "attempt_deadline_exceeded"
            }
            _ => panic!("unexpected result with total budget {total:?}: {result:?}"),
        };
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
}
