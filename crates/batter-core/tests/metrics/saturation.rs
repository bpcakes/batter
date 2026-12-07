use super::*;
use std::{
    future::{Future, pending},
    pin::Pin,
    task::{Context, Poll, Waker},
};

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

fn named(name: &'static str, size: usize) -> Bulkhead {
    Bulkhead::named(BulkheadCapacity::new(size).unwrap(), name).unwrap()
}

#[tokio::test(start_paused = true)]
async fn pending_acquisitions_finish_on_grant_deadline_and_close() {
    for (mode, name) in ["metrics.grant", "metrics.deadline", "metrics.closed"]
        .into_iter()
        .enumerate()
    {
        let capture = Capture::unbounded();
        let _recorder = facade::set_default_local_recorder(&capture);
        let bulkhead = named(name, 1);
        let context = owner().into_context();
        let mut held = Box::pin(bulkhead.run(&context, Admission::Reject, "held", |_| {
            pending::<Result<(), Infallible>>()
        }));
        assert!(poll_once(held.as_mut()).is_pending());
        let mut waiter = Box::pin(
            bulkhead.run(&context, Admission::Wait, "waiting", |_| async {
                Ok::<_, Infallible>(())
            }),
        );
        assert!(poll_once(waiter.as_mut()).is_pending());
        match mode {
            0 => {
                tokio::time::advance(Duration::from_millis(20)).await;
                drop(held);
                waiter.await.unwrap();
            }
            1 => {
                tokio::time::advance(Duration::from_secs(6)).await;
                assert!(matches!(
                    waiter.await,
                    Err(batter_core::admission::BulkheadError::NotAdmitted(
                        AdmissionError::Interrupted(Interruption::DeadlineExceeded)
                    ))
                ));
                drop(held);
            }
            _ => {
                tokio::time::advance(Duration::from_millis(20)).await;
                bulkhead.close();
                assert!(matches!(
                    waiter.await,
                    Err(batter_core::admission::BulkheadError::NotAdmitted(
                        AdmissionError::Closed
                    ))
                ));
                drop(held);
            }
        }
        assert_eq!(capture.gauge(BULKHEAD_WAITERS, &[("bulkhead", name)]), 0.0);
        assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &[("bulkhead", name)]), 0.0);
        let durations = capture.samples(BULKHEAD_WAIT_DURATION);
        assert_eq!(durations.len(), 1);
        assert!(durations[0].value > 0.0);
    }
}

#[test]
fn concurrent_handoffs_never_publish_over_capacity_and_settle_to_zero() {
    let capture = Capture::unbounded();
    let bulkhead = named("metrics.concurrent", 2);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let capture = capture.clone();
            let bulkhead = bulkhead.clone();
            scope.spawn(move || {
                facade::with_local_recorder(&capture, || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(async {
                            let context = owner().into_context();
                            for _ in 0..50 {
                                bulkhead
                                    .run(&context, Admission::Wait, "handoff", |_| async {
                                        tokio::task::yield_now().await;
                                        Ok::<_, Infallible>(())
                                    })
                                    .await
                                    .unwrap();
                            }
                        });
                })
            });
        }
    });
    let labels = [("bulkhead", "metrics.concurrent")];
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 0.0);
    assert_eq!(capture.gauge(BULKHEAD_WAITERS, &labels), 0.0);
    assert!(
        capture
            .samples(BULKHEAD_OCCUPIED)
            .iter()
            .all(|sample| (0.0..=2.0).contains(&sample.value))
    );
    drop(bulkhead);
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 0.0);
}

#[tokio::test]
async fn construction_and_unpolled_calls_do_not_register_or_record() {
    let capture = Capture::unbounded();
    let _recorder = facade::set_default_local_recorder(&capture);
    let bulkhead = named("metrics.inert", 1);
    let context = owner().into_context();
    drop(bulkhead.run(&context, Admission::Wait, "never", |_| async {
        Ok::<_, Infallible>(())
    }));
    drop(bulkhead.run_blocking(&context, Admission::Wait, || panic!("never invoked")));
    drop(bulkhead);
    assert_eq!(capture.registrations(), 0);
    assert_eq!(capture.sample_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn saturation_counts_actual_waits_and_follows_permit_and_clone_lifetimes() {
    let capture = Capture::unbounded();
    let _recorder = facade::set_default_local_recorder(&capture);
    let bulkhead = named("metrics.saturation", 1);
    let clone = bulkhead.clone();
    let labels = [("bulkhead", "metrics.saturation")];
    let context = owner().into_context();
    let mut held = Box::pin(bulkhead.run(&context, Admission::Reject, "held", |_| {
        pending::<Result<(), Infallible>>()
    }));
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 0.0);
    assert!(poll_once(held.as_mut()).is_pending());
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 1.0);
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 1.0);
    assert!(capture.samples(BULKHEAD_WAIT_DURATION).is_empty());
    let mut waiter = Box::pin(clone.run(&context, Admission::Wait, "waiting", |_| async {
        Ok::<_, Infallible>(())
    }));
    assert!(poll_once(waiter.as_mut()).is_pending());
    assert_eq!(capture.gauge(BULKHEAD_WAITERS, &labels), 1.0);
    tokio::time::advance(Duration::from_millis(25)).await;
    drop(waiter);
    assert_eq!(capture.gauge(BULKHEAD_WAITERS, &labels), 0.0);
    assert_eq!(capture.samples(BULKHEAD_WAIT_DURATION)[0].value, 0.025);
    assert_eq!(
        capture.count(
            BULKHEAD_NAMED_DECISIONS,
            &[("bulkhead", "metrics.saturation"), ("decision", "dropped")]
        ),
        1.0
    );
    drop(held);
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 0.0);
    drop(bulkhead);
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 1.0);
    drop(clone);
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 0.0);
}

#[tokio::test]
async fn later_recorder_sees_bulkhead_used_before_installation_and_large_capacity_balances() {
    let huge = named("metrics.large", tokio::sync::Semaphore::MAX_PERMITS);
    let small = named("metrics.large", 1);
    let context = owner().into_context();
    huge.run(&context, Admission::Wait, "before.recorder", |_| async {
        Ok::<_, Infallible>(())
    })
    .await
    .unwrap();
    let capture = Capture::unbounded();
    let _recorder = facade::set_default_local_recorder(&capture);
    let labels = [("bulkhead", "metrics.large")];
    huge.run(&context, Admission::Wait, "after.recorder", |_| async {
        Ok::<_, Infallible>(())
    })
    .await
    .unwrap();
    small
        .run(&context, Admission::Wait, "small", |_| async {
            Ok::<_, Infallible>(())
        })
        .await
        .unwrap();
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 0.0);
    assert!(
        capture.samples(BULKHEAD_WAIT_DURATION).is_empty(),
        "immediately ready acquisitions never waited"
    );
    drop(huge);
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 1.0);
    drop(small);
    assert_eq!(capture.gauge(BULKHEAD_CAPACITY, &labels), 0.0);
    assert!(
        capture
            .samples(BULKHEAD_CAPACITY)
            .iter()
            .all(|sample| sample.value >= 0.0)
    );
}

#[tokio::test]
async fn blocking_work_stays_occupied_after_caller_cancellation() {
    let capture = Capture::unbounded();
    let _recorder = facade::set_default_local_recorder(&capture);
    let bulkhead = named("metrics.blocking", 1);
    let labels = [("bulkhead", "metrics.blocking")];
    let owner = owner();
    let (release, released) = std::sync::mpsc::channel();
    let (entered, entry) = tokio::sync::oneshot::channel();
    let work = bulkhead.run_blocking(owner.context(), Admission::Reject, move || {
        entered.send(()).unwrap();
        released.recv().unwrap();
    });
    let mut work = Box::pin(work);
    assert!(poll_once(work.as_mut()).is_pending());
    entry.await.unwrap();
    owner.cancel();
    assert!(matches!(
        work.await,
        Err(batter_core::admission::BlockingError::Abandoned(_))
    ));
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 1.0);
    drop(bulkhead);
    assert_eq!(
        capture.gauge(BULKHEAD_CAPACITY, &labels),
        1.0,
        "closure still retains capacity ownership"
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while capture.gauge(BULKHEAD_CAPACITY, &labels) != 0.0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 0.0);
}

#[tokio::test]
async fn rejected_cancelled_and_panicking_calls_leave_no_occupied_or_waiting_work() {
    let capture = Capture::unbounded();
    let _recorder = facade::set_default_local_recorder(&capture);
    let bulkhead = named("metrics.failures", 1);
    let labels = [("bulkhead", "metrics.failures")];
    let context = owner().into_context();
    let mut held = Box::pin(bulkhead.run(&context, Admission::Reject, "held", |_| {
        pending::<Result<(), Infallible>>()
    }));
    assert!(poll_once(held.as_mut()).is_pending());
    assert!(matches!(
        bulkhead
            .run(&context, Admission::Reject, "rejected", |_| async {
                Ok::<_, Infallible>(())
            })
            .await,
        Err(batter_core::admission::BulkheadError::NotAdmitted(
            AdmissionError::Overloaded
        ))
    ));
    let cancelled = owner();
    let mut waiter = Box::pin(bulkhead.run(
        cancelled.context(),
        Admission::Wait,
        "cancelled",
        |_| async { Ok::<_, Infallible>(()) },
    ));
    assert!(poll_once(waiter.as_mut()).is_pending());
    cancelled.cancel();
    assert!(waiter.await.is_err());
    assert_eq!(capture.gauge(BULKHEAD_WAITERS, &labels), 0.0);
    drop(held);
    let mut panics = Box::pin(
        bulkhead.run(&context, Admission::Reject, "panicking", |_| async {
            panic!("fixture panic");
            #[allow(
                unreachable_code,
                reason = "the handler deliberately panics before its declared result"
            )]
            Ok::<(), Infallible>(())
        }),
    );
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| poll_once(panics.as_mut())))
            .is_err()
    );
    drop(panics);
    assert_eq!(capture.gauge(BULKHEAD_OCCUPIED, &labels), 0.0);
    assert!(Bulkhead::named(BulkheadCapacity::new(1).unwrap(), "invalid/path").is_err());
}
