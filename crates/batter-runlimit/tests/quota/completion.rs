#[allow(dead_code, reason = "shared support; this crate uses part of it")]
#[path = "../../../../test-support/capture.rs"]
mod capture;

use super::*;
use batter_core::operation::OperationOwner;
use capture::Capture;
use std::{
    future::{Future, poll_fn},
    pin::pin,
    task::{Context, Poll, Waker},
};
use tokio::time::Instant;
use tracing::instrument::WithSubscriber;

const BUDGET: Duration = Duration::from_millis(10);

#[derive(Clone, Copy)]
enum Action {
    KeepRunning,
    CancelOwner,
}

#[derive(Clone, Copy)]
enum Success {
    Ordinary,
    Acknowledged,
}

fn elapse_in_poll(time: Duration) {
    // Awaiting advance would yield to the deadline timer before the work returns.
    let start = Instant::now();
    let mut tick = pin!(tokio::time::advance(time));
    let _ = tick.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert_eq!(start.elapsed(), time);
}

fn assert_work_outcome(
    work: Result<u32, OperationError<u32>>,
    elapsed: Duration,
    action: Action,
    outcome: Result<u32, u32>,
    success: Success,
) -> &'static str {
    let confirmed = matches!(success, Success::Acknowledged) && outcome.is_ok();
    if !confirmed && matches!(action, Action::CancelOwner) {
        assert!(
            matches!(
                work,
                Err(OperationError::Interrupted(Interruption::Cancelled))
            ),
            "unexpected work outcome: {work:?}"
        );
        return "cancelled";
    }
    if !confirmed && elapsed >= BUDGET {
        assert!(
            matches!(
                work,
                Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
            ),
            "unexpected work outcome: {work:?}"
        );
        return "deadline_exceeded";
    }
    match outcome {
        Ok(value) => {
            assert!(
                matches!(work, Ok(got) if got == value),
                "unexpected work outcome: {work:?}"
            );
            "succeeded"
        }
        Err(error) => {
            assert!(
                matches!(work, Err(OperationError::Failed(got)) if got == error),
                "unexpected work outcome: {work:?}"
            );
            "failed"
        }
    }
}

async fn run_case(elapsed: Duration, action: Action, outcome: Result<u32, u32>, success: Success) {
    let capture = Capture::new();
    let quota = Quota::new(memory());
    let policy = policy("owner", 1);
    let checks = [Check::new(subject(1).bind(&policy))];
    let owner = OperationOwner::new(BUDGET).unwrap();
    let calls = AtomicUsize::new(0);

    let batch = Checks::new(&checks).unwrap();
    let batch = match success {
        Success::Ordinary => batch,
        Success::Acknowledged => batch.with_acknowledged_success(),
    };
    let result = quota
        .run(owner.context(), batch, |scope| {
            calls.fetch_add(1, Ordering::SeqCst);
            let owner = &owner;
            async move {
                assert!(scope.check().is_ok());
                elapse_in_poll(elapsed);
                if matches!(action, Action::CancelOwner) {
                    owner.cancel();
                }
                assert_eq!(
                    scope.check().is_err(),
                    matches!(action, Action::CancelOwner) || elapsed >= BUDGET
                );
                outcome
            }
        })
        .with_subscriber(capture.dispatch.clone())
        .await;

    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let fresh = OperationOwner::new(BUDGET).unwrap();
    let second = quota
        .run(fresh.context(), Checks::new(&checks).unwrap(), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Ok::<_, u32>(0) }
        })
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(second, RunResult::Rejected { index: 0, .. }));

    let RunResult::Admitted {
        admission: Admission::Allowed { .. },
        work,
    } = result
    else {
        panic!("expected admitted result with spent grant");
    };

    let expected_outcome = assert_work_outcome(work, elapsed, action, outcome, success);
    assert_work_event(&capture, expected_outcome);
}

fn assert_work_event(capture: &Capture, expected_outcome: &str) {
    let text = capture.text();
    let work_events: Vec<_> = text
        .lines()
        .filter(|line| line.contains("operation boundary finished") && line.contains("quota.work"))
        .collect();
    assert_eq!(work_events.len(), 1, "{text}");
    assert!(
        work_events[0].contains(&format!("outcome=\"{expected_outcome}\"")),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn ordinary_admitted_work_must_finish_before_the_deadline() {
    for elapsed in [
        Duration::from_millis(9),
        Duration::from_millis(10),
        Duration::from_millis(11),
    ] {
        for outcome in [Ok(42), Err(17)] {
            run_case(elapsed, Action::KeepRunning, outcome, Success::Ordinary).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn same_poll_cancellation_overrides_ordinary_ready_work_and_deadline_expiry() {
    for elapsed in [Duration::from_millis(1), Duration::from_millis(10)] {
        for outcome in [Ok(42), Err(17)] {
            run_case(elapsed, Action::CancelOwner, outcome, Success::Ordinary).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn expired_context_before_admission_never_starts_work_or_spends_quota() {
    let quota = Quota::new(memory());
    let policy = policy("owner", 1);
    let checks = [Check::new(subject(1).bind(&policy))];
    let owner = OperationOwner::new(BUDGET).unwrap();
    elapse_in_poll(BUDGET);

    let skipped = quota
        .run(owner.context(), Checks::new(&checks).unwrap(), |_| {
            panic!("expired context must not invoke work factory");
            #[expect(unreachable_code, reason = "names the future return type")]
            async {
                Ok::<_, Infallible>(1)
            }
        })
        .await;
    assert!(matches!(
        skipped,
        RunResult::Interrupted {
            reason: Interruption::DeadlineExceeded,
            check: InterruptedCheck::NotStarted,
        }
    ));

    let fresh = OperationOwner::new(BUDGET).unwrap();
    let admitted = quota
        .run(fresh.context(), Checks::new(&checks).unwrap(), |_| async {
            Ok::<_, Infallible>(2)
        })
        .await;
    assert!(matches!(admitted, RunResult::Admitted { work: Ok(2), .. }));
}

#[tokio::test(start_paused = true)]
async fn discarded_late_work_result_drops_before_quota_operation_finishes() {
    struct DropRecorder(Arc<AtomicUsize>);
    impl Drop for DropRecorder {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    for late_error in [false, true] {
        let quota = Quota::new(memory());
        let policy = policy("owner", 1);
        let checks = [Check::new(subject(1).bind(&policy))];
        let owner = OperationOwner::new(BUDGET).unwrap();
        let drops = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&drops);

        let result = quota
            .run(owner.context(), Checks::new(&checks).unwrap(), |_| async {
                elapse_in_poll(BUDGET);
                let guard = DropRecorder(recorded);
                if late_error { Err(guard) } else { Ok(guard) }
            })
            .await;

        assert!(matches!(
            result,
            RunResult::Admitted {
                work: Err(OperationError::Interrupted(Interruption::DeadlineExceeded)),
                ..
            }
        ));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn acknowledged_success_survives_interruption_but_failed_work_does_not() {
    for (elapsed, action) in [
        (BUDGET, Action::KeepRunning),
        (Duration::ZERO, Action::CancelOwner),
        (BUDGET, Action::CancelOwner),
    ] {
        for outcome in [Ok(42), Err(7)] {
            run_case(elapsed, action, outcome, Success::Acknowledged).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn acknowledged_work_can_cross_the_deadline_only_in_a_ready_poll() {
    for pending_time in [BUDGET / 2, BUDGET] {
        let capture = Capture::new();
        let quota = Quota::new(memory());
        let policy = policy("owner", 1);
        let checks = [Check::new(subject(1).bind(&policy))];
        let owner = OperationOwner::new(BUDGET).unwrap();
        let polls = AtomicUsize::new(0);
        let mut run = pin!(
            quota
                .run(
                    owner.context(),
                    Checks::new(&checks).unwrap().with_acknowledged_success(),
                    |_| poll_fn(|cx| {
                        if polls.fetch_add(1, Ordering::SeqCst) == 0 {
                            elapse_in_poll(pending_time);
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        elapse_in_poll(BUDGET - pending_time);
                        Poll::Ready(Ok::<_, Infallible>(42))
                    })
                )
                .with_subscriber(capture.dispatch.clone())
        );

        // Repoll in this task turn, before Tokio can wake the registered deadline timer.
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(RunResult::Admitted {
            admission: Admission::Allowed { .. },
            work,
        }) = run.as_mut().poll(&mut cx)
        else {
            panic!("expected completion with the spent grant");
        };
        if pending_time == BUDGET {
            assert!(
                matches!(
                    work,
                    Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
                ),
                "{work:?}"
            );
            assert_eq!(polls.load(Ordering::SeqCst), 1);
            assert_work_event(&capture, "deadline_exceeded");
        } else {
            assert_eq!(work.unwrap(), 42);
            assert_eq!(polls.load(Ordering::SeqCst), 2);
            assert_work_event(&capture, "succeeded");
        }
    }
}
