use crate::lifecycle::state::Supervision;

use super::*;
use std::{future::pending, sync::Mutex, time::Duration};
use tokio::time::Instant;

#[tokio::test(start_paused = true)]
async fn settlement_propagates_each_earlier_clock_even_during_a_stop_callback() {
    use std::task::{Context, Waker};
    let mut cx = Context::from_waker(Waker::noop());
    let shared = Arc::new(crate::lifecycle::state::Shared::new(Supervision::Driven(
        Duration::from_secs(1),
    )));
    let coordinator = crate::lifecycle::LifecycleCoordinator {
        shared: shared.clone(),
    };
    let first = Instant::now();
    tokio::time::advance(Duration::from_secs(5)).await;
    coordinator.shared.request();
    let sent = Instant::now();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    let mut stop = move |started| {
        observed.lock().unwrap().push(started);
        // Another native owner reveals an even earlier clock before this callback
        // returns. The acknowledgement must not swallow that unsent update.
        shared.request_since(first);
        started
    };
    let mut settlement = Guarded::new(Box::pin(pending::<SettlementEvidence>()));
    let mut outcome = ManagedOutcome::default();
    let (publication, _) = watch::channel(outcome.clone());
    let waiter = settle_with_clock(
        &mut settlement,
        &mut stop,
        Some(sent),
        &coordinator,
        &mut outcome,
        &publication,
    );
    tokio::pin!(waiter);
    assert!(waiter.as_mut().poll(&mut cx).is_pending());
    coordinator
        .shared
        .request_since(first + Duration::from_secs(2));
    assert!(waiter.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        *calls.lock().unwrap(),
        [first + Duration::from_secs(2), first]
    );
}

struct JoinedNative;

impl crate::lifecycle::ManagedSettlement for JoinedNative {
    fn disposition(&self) -> crate::lifecycle::ManagedDisposition {
        crate::lifecycle::ManagedDisposition::Clean
    }
}

#[tokio::test(start_paused = true)]
async fn repeated_stop_panic_is_retained_before_pending_settlement_finishes() {
    use crate::{cleanup::CleanupBudget, lifecycle::Supervisor};
    use tokio::sync::oneshot;
    let second = Duration::from_secs(1);
    let mut process = Supervisor::new(
        ShutdownBudget::new(
            second,
            second,
            second,
            CleanupBudget::new(second, second, second).unwrap(),
        )
        .unwrap(),
    );
    process
        .on_cleanup("dependency", || async {
            panic!("pending native settlement must prevent dependency cleanup")
        })
        .unwrap();
    let (first_stop, first_called) = oneshot::channel();
    let (repeated_stop, repeated_called) = oneshot::channel();
    let (release, settling) = oneshot::channel();
    process
        .register_managed(
            "native",
            crate::operation::OperationOwner::new(Duration::from_secs(10))
                .unwrap()
                .into_context(),
            move |_| {
                let mut first_stop = Some(first_stop);
                let mut repeated_stop = Some(repeated_stop);
                Ok(ManagedComponent::new(
                    async { Ok(()) },
                    pending(),
                    move |started| {
                        if let Some(first_stop) = first_stop.take() {
                            first_stop.send(()).unwrap();
                            return started;
                        }
                        repeated_stop.take().unwrap().send(()).unwrap();
                        panic!("original repeated stop failure");
                    },
                    async move {
                        settling.await.unwrap();
                        JoinedNative
                    },
                ))
            },
        )
        .unwrap();
    let coordinator = process.coordinator.clone();
    let running = process.start();
    let handle = running.handle();
    handle.status().wait_ready().await.unwrap();
    let native_started = Instant::now();
    tokio::time::advance(second).await;
    handle.request();
    first_called.await.unwrap();
    // Model another native component revealing its earlier stop timestamp.
    coordinator.shared.request_since(native_started);
    repeated_called.await.unwrap();
    let report = running.wait().await.unwrap();
    let record = &report.managed[0];
    let frozen = record.outcome.clone();
    release.send(()).unwrap();
    let eventual = record.observer.wait().await;
    assert!(eventual.finished);
    assert!(!frozen.finished);
    assert!(frozen.settlement.is_none());
    assert!(!frozen.allows_dependency_cleanup());
    assert_eq!(report.cleanup.skipped.len(), 1);
    assert_eq!(
        frozen.failures.len(),
        1,
        "already-observed stop panic missing from frozen report"
    );
    let ManagedFailure::Panicked(payload) = &frozen.failures[0] else {
        panic!("original stop panic was replaced");
    };
    payload
        .try_inspect(|value| {
            assert_eq!(
                value.downcast_ref::<&str>(),
                Some(&"original repeated stop failure")
            )
        })
        .expect("payload inspection is uncontended");
    assert_eq!(eventual.failures.len(), 1);
}

#[derive(Clone, Copy)]
enum PollOutcome {
    Return,
    Panic,
}

struct ObservedFuture {
    polls: Arc<std::sync::atomic::AtomicUsize>,
    outcome: PollOutcome,
}

impl Future for ObservedFuture {
    type Output = u32;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<u32> {
        self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !matches!(self.outcome, PollOutcome::Panic),
            "original poll failure"
        );
        Poll::Ready(42)
    }
}

impl Drop for ObservedFuture {
    fn drop(&mut self) {
        panic!("separate destruction failure");
    }
}

fn observed_future_is_retained_without_repolling(outcome: PollOutcome) {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        task::Waker,
    };
    let polls = Arc::new(AtomicUsize::new(0));
    let mut future = Guarded::new(Box::pin(ObservedFuture {
        polls: polls.clone(),
        outcome,
    }));
    let mut cx = Context::from_waker(Waker::noop());
    let result = Pin::new(&mut future).poll(&mut cx);
    if matches!(outcome, PollOutcome::Panic) {
        let Poll::Ready(Err(ManagedFailure::Panicked(payload))) = result else {
            panic!("poll panic must be retained");
        };
        payload
            .try_inspect(|value| {
                assert_eq!(value.downcast_ref::<&str>(), Some(&"original poll failure"));
            })
            .unwrap();
    } else {
        assert!(matches!(result, Poll::Ready(Ok(42))));
    }
    assert!(!future.is_pending());
    assert!(Pin::new(&mut future).poll(&mut cx).is_pending());
    assert_eq!(polls.load(Ordering::SeqCst), 1);
    let mut outcome = ManagedOutcome::default();
    future.destroy(&mut outcome);
    let [ManagedFailure::Panicked(payload)] = outcome.failures.as_slice() else {
        panic!("destruction failure must be retained separately");
    };
    payload
        .try_inspect(|value| {
            assert_eq!(
                value.downcast_ref::<&str>(),
                Some(&"separate destruction failure")
            );
        })
        .unwrap();
}

#[test]
fn successful_future_is_never_repolled_and_retains_destruction_failure() {
    observed_future_is_retained_without_repolling(PollOutcome::Return);
}

#[test]
fn panicked_future_is_never_repolled_and_retains_destruction_failure() {
    observed_future_is_retained_without_repolling(PollOutcome::Panic);
}

#[tokio::test(start_paused = true)]
async fn a_finished_unsettled_report_closes_admission_before_wrapper_collection() {
    use crate::{
        cleanup::CleanupBudget,
        lifecycle::{
            ManagedDisposition, ManagedSettlement, ProcessAdmissionError, Supervisor, TaskSet,
            state::QueueState,
        },
    };
    use std::sync::atomic::AtomicBool;
    struct Unsettled;
    impl ManagedSettlement for Unsettled {
        fn disposition(&self) -> ManagedDisposition {
            ManagedDisposition::Unsettled
        }
    }
    let second = Duration::from_secs(1);
    let cleanup = CleanupBudget::new(second, second, second).unwrap();
    let budget = ShutdownBudget::new(second, second, second, cleanup).unwrap();
    let mut process = Supervisor::new(budget);
    process
        .register_managed(
            "worker",
            crate::operation::OperationOwner::new(second)
                .unwrap()
                .into_context(),
            |_| {
                let (stop, stopped) = tokio::sync::oneshot::channel();
                let mut stop = Some(stop);
                Ok(ManagedComponent::new(
                    async { Ok(()) },
                    pending(),
                    move |at| {
                        if let Some(stop) = stop.take() {
                            stop.send(()).unwrap();
                        }
                        at
                    },
                    async move {
                        stopped.await.unwrap();
                        Unsettled
                    },
                ))
            },
        )
        .unwrap();
    let (component, observer) = process.managed.pop().unwrap().prepare(budget);
    let shared = &process.coordinator.shared;
    shared.start_driver();
    shared.mark_ready();
    let mut tasks = TaskSet::default();
    tasks.spawn_component(component);
    shared.wait_ready().await.unwrap();
    let active = AtomicBool::new(true);
    assert!(
        shared
            .admission()
            .check(Some(&active), QueueState::Open)
            .is_ok()
    );
    shared.request();
    assert!(observer.wait().await.finished);
    assert!(!tasks.is_empty(), "wrapper join is still uncollected");
    assert!(!shared.is_cancelled());
    assert!(matches!(
        shared.admission().check(Some(&active), QueueState::Open),
        Err(ProcessAdmissionError::Closed)
    ));
    tasks.next_exit(&process.coordinator).await;
}
