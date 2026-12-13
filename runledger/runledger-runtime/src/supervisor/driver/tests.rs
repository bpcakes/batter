use super::*;
use crate::{
    RuntimeLoopExit, RuntimeShutdownFailure, RuntimeShutdownSettlement,
    supervisor::tests::{disabled_supervisor, test_budget},
    test_logs::{LogBuffer, capture_logs},
};
use std::{
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Duration,
};

mod cancellation;
mod panics;

const UNOBSERVED: &str = "jobs runtime settlement completed after its report waiter was dropped";

fn ready_signal(fails: bool) -> RuntimeShutdownSignal {
    if fails {
        RuntimeShutdownSignal::fallible(std::future::ready(Err::<(), _>(io::Error::other(
            "signal setup failed",
        ))))
    } else {
        RuntimeShutdownSignal::infallible(std::future::ready(()))
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_activation_preserves_ready_loop_failure_priority() {
    for panics in [false, true] {
        for signal_fails in [false, true] {
            let mut supervisor = disabled_supervisor();
            supervisor
                .tasks
                .spawn_on(&supervisor.runtime, "trigger", async move {
                    assert!(!panics, "native loop panic");
                    RuntimeLoopExit::Completed
                });
            supervisor.tasks.wait_until_finished_for_tests().await;
            supervisor
                .tasks
                .spawn_on(&supervisor.runtime, "stubborn", std::future::pending());
            let shutdown = supervisor.shutdown.clone();
            assert!(!shutdown.is_requested());

            let driver =
                supervisor.run_until_shutdown_report(ready_signal(signal_fails), test_budget());
            assert_eq!(
                shutdown.cause(),
                crate::RuntimeShutdownCause::LoopFailure("trigger")
            );
            let report = driver.await;
            assert_eq!(
                report.cause(),
                crate::RuntimeShutdownCause::LoopFailure("trigger")
            );
            assert!(report.graceful_timed_out());
            if panics {
                assert!(matches!(report.failure(),
                    Some(RuntimeShutdownFailure::LoopJoin { task: "trigger", source })
                        if source.is_panic()));
            } else {
                assert!(matches!(
                    report.failure(),
                    Some(RuntimeShutdownFailure::LoopExitedUnexpectedly { task: "trigger" })
                ));
            }
            assert!(report.signal_error().is_none());
            assert!(!report.is_success());
            assert!(!report.is_cooperatively_stopped());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_activation_preserves_ready_descendant_failure_priority() {
    for signal_fails in [false, true] {
        let mut supervisor = disabled_supervisor();
        let failed = supervisor.descendants.spawn("trigger", async {
            panic!("native descendant panic");
        });
        // Do not await the shared join: observing it would record the failure
        // before the terminal method and conceal the activation-order defect.
        while !failed.is_finished() {
            tokio::task::yield_now().await;
        }
        supervisor
            .tasks
            .spawn_on(&supervisor.runtime, "stubborn", std::future::pending());
        let shutdown = supervisor.shutdown.clone();
        assert!(!shutdown.is_requested());
        let driver =
            supervisor.run_until_shutdown_report(ready_signal(signal_fails), test_budget());
        assert!(matches!(
            shutdown.cause(),
            crate::RuntimeShutdownCause::DescendantFailure {
                task: "trigger",
                ..
            }
        ));
        let report = driver.await;
        assert!(matches!(
            report.cause(),
            crate::RuntimeShutdownCause::DescendantFailure {
                task: "trigger",
                ..
            }
        ));
        assert!(report.graceful_timed_out());
        assert!(matches!(report.failure(),
            Some(RuntimeShutdownFailure::DescendantJoin { task: "trigger", source })
                if source.is_panic()));
        assert!(report.signal_error().is_none());
        assert!(!report.is_success());
        assert!(!report.is_cooperatively_stopped());
    }
}

#[tokio::test]
async fn terminal_activation_without_failure_still_waits_for_signal() {
    let mut supervisor = disabled_supervisor();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "finished", async {
            RuntimeLoopExit::Shutdown
        });
    supervisor.tasks.wait_until_finished_for_tests().await;
    let shutdown = supervisor.shutdown.clone();
    let stopping = shutdown.clone();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "cooperative", async move {
            stopping.requested().await;
            RuntimeLoopExit::Shutdown
        });
    let (entered, entry) = oneshot::channel();
    let (stop, stopped) = oneshot::channel();
    let driver = supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::infallible(async move {
            entered.send(()).expect("test observes signal polling");
            stopped.await.expect("test supplies signal");
        }),
        test_budget(),
    );
    entry.await.expect("signal starts after harvest");
    assert!(!shutdown.is_requested());
    assert!(driver.report.is_empty());
    stop.send(()).expect("signal is still waiting");
    let report = driver.await;
    assert_eq!(report.cause(), crate::RuntimeShutdownCause::Requested);
    assert_eq!(report.loops().len(), 2);
    assert!(report.is_success());
    assert!(report.is_cooperatively_stopped());
}

struct PendingDropSignal {
    entered: Option<oneshot::Sender<()>>,
    dropped: Option<oneshot::Sender<()>>,
}

impl Future for PendingDropSignal {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).expect("test observes signal polling");
        }
        Poll::Pending
    }
}

impl Drop for PendingDropSignal {
    fn drop(&mut self) {
        if let Some(dropped) = self.dropped.take() {
            dropped
                .send(())
                .expect("test observes guarded signal destruction");
        }
    }
}

async fn wait_for_pending_signal(
    supervisor: Supervisor,
    budget: RuntimeShutdownBudget,
) -> (RuntimeShutdownDriver, oneshot::Receiver<()>) {
    let (entered, entry) = oneshot::channel();
    let (dropped, destruction) = oneshot::channel();
    let driver = supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::infallible(PendingDropSignal {
            entered: Some(entered),
            dropped: Some(dropped),
        }),
        budget,
    );
    entry.await.expect("application signal is being polled");
    (driver, destruction)
}

async fn wait_for_queued_report(driver: &RuntimeShutdownDriver) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while driver.report.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owner queues a report");
}

#[tokio::test]
async fn dropping_before_owner_poll_requests_stop_and_settles() {
    let log = LogBuffer::default();
    let _capture = capture_logs(&log);
    let mut supervisor = disabled_supervisor();
    let shutdown = supervisor.shutdown.clone();
    let original = shutdown.clone();
    let (stopped, stop) = oneshot::channel();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "cooperative", async move {
            shutdown.requested().await;
            stopped.send(()).expect("test observes cooperative stop");
            RuntimeLoopExit::Shutdown
        });
    let driver =
        supervisor.run_until_shutdown_report(RuntimeShutdownSignal::pending(), test_budget());
    drop(driver);
    assert!(original.is_requested());
    tokio::time::timeout(Duration::from_secs(1), stop)
        .await
        .expect("abandonment starts stop")
        .expect("native work settles");
    tokio::time::timeout(Duration::from_secs(1), async {
        while !log.text().contains(UNOBSERVED) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unobserved settlement diagnostic");
    assert_eq!(log.text().matches(UNOBSERVED).count(), 1);
}

#[tokio::test]
async fn dropping_while_waiting_for_signal_keeps_first_stop_clock() {
    let log = LogBuffer::default();
    let _capture = capture_logs(&log);
    let supervisor = disabled_supervisor();
    let shutdown = supervisor.shutdown.clone();
    let (driver, destruction) = wait_for_pending_signal(
        supervisor,
        RuntimeShutdownBudget::new(Duration::from_millis(25), Duration::from_secs(5))
            .expect("test cancellation budget is valid"),
    )
    .await;
    let first = tokio::time::Instant::now() - Duration::from_millis(50);
    shutdown.request_since(first, crate::RuntimeShutdownCause::Requested);
    drop(driver);
    destruction
        .await
        .expect("abandoned waiter does not cancel signal settlement");
    tokio::time::timeout(Duration::from_secs(1), async {
        while !log.text().contains(UNOBSERVED) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("owner emits the settled unobserved report");
    assert_eq!(shutdown.requested_at(), Some(first));
    let diagnostic = log.text();
    assert_eq!(diagnostic.matches(UNOBSERVED).count(), 1);
    assert!(diagnostic.contains("cause=Requested"));
    assert!(
        diagnostic.contains("settlement=Settled")
            || diagnostic.contains("settlement=GracefulTimeout"),
        "unexpected diagnostic: {diagnostic}"
    );
    assert!(!diagnostic.contains("settlement=AbortTimeout"));
    assert!(!diagnostic.contains("settlement=Interrupted"));
}

#[tokio::test]
async fn queued_report_abandonment_emits_exactly_one_diagnostic() {
    let log = LogBuffer::default();
    let _capture = capture_logs(&log);
    let driver = disabled_supervisor().shutdown_report(test_budget());
    wait_for_queued_report(&driver).await;
    assert!(!log.text().contains(UNOBSERVED));
    drop(driver);
    assert_eq!(log.text().matches(UNOBSERVED).count(), 1);
}

#[tokio::test]
async fn observing_a_report_disarms_its_diagnostic() {
    let log = LogBuffer::default();
    let _capture = capture_logs(&log);
    let driver = disabled_supervisor().shutdown_report(test_budget());
    wait_for_queued_report(&driver).await;
    assert!(driver.await.is_success());
    assert!(!log.text().contains(UNOBSERVED));
}

#[tokio::test]
async fn signal_panic_preserves_evidence_and_allows_native_cooperative_settlement() {
    let mut supervisor = disabled_supervisor();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "observed", async {
            RuntimeLoopExit::Shutdown
        });
    supervisor.tasks.wait_until_finished_for_tests().await;
    let shutdown = supervisor.shutdown.clone();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "cooperative", async move {
            shutdown.requested().await;
            tokio::task::yield_now().await;
            RuntimeLoopExit::Shutdown
        });
    let report = supervisor
        .run_until_shutdown_report(
            RuntimeShutdownSignal::infallible(async {
                panic!("private signal panic");
            }),
            test_budget(),
        )
        .await;
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::DescendantJoin { task: "shutdown_signal", source })
            if source.is_panic()
    ));
    assert!(
        report
            .loops()
            .iter()
            .any(|record| record.task == "observed")
    );
    assert!(report.loops().iter().any(|task| task.task == "cooperative"
        && matches!(task.result, Ok(RuntimeLoopExit::Shutdown))
        && !task.abort_requested));
    assert!(report.unjoined().is_empty());
    assert!(!report.is_cooperatively_stopped());
    assert!(!report.is_success());
    assert!(!report.graceful_timed_out());
    assert!(!report.abort_timed_out());
    assert!(matches!(report.signal_panic(),
        Some(crate::RuntimeShutdownSignalPanic::Poll { message })
            if message == "private signal panic"));
}

struct PanicOnDropSignal;

impl Future for PanicOnDropSignal {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }
}

impl Drop for PanicOnDropSignal {
    fn drop(&mut self) {
        panic!("private signal destructor panic");
    }
}

#[tokio::test]
async fn signal_destruction_cannot_erase_collected_loop_evidence() {
    let mut supervisor = disabled_supervisor();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "observed", async {
            RuntimeLoopExit::Shutdown
        });
    supervisor.tasks.wait_until_finished_for_tests().await;
    let report = supervisor
        .run_until_shutdown_report(
            RuntimeShutdownSignal::infallible(PanicOnDropSignal),
            test_budget(),
        )
        .await;
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert!(
        report
            .loops()
            .iter()
            .any(|record| record.task == "observed")
    );
    assert!(!report.is_cooperatively_stopped());
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::DescendantJoin { task: "shutdown_signal", source })
            if source.is_panic()
    ));
}

struct PendingPanicOnDropSignal(Option<oneshot::Sender<()>>);

impl Future for PendingPanicOnDropSignal {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if let Some(entered) = self.0.take() {
            let _ = entered.send(());
        }
        Poll::Pending
    }
}

impl Drop for PendingPanicOnDropSignal {
    fn drop(&mut self) {
        panic!("private pending signal destructor panic");
    }
}

#[tokio::test]
async fn cancelling_a_pending_signal_contains_its_destructor_panic() {
    let mut supervisor = disabled_supervisor();
    let stop = supervisor.shutdown.clone();
    let task_stop = stop.clone();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "cooperative", async move {
            task_stop.requested().await;
            RuntimeLoopExit::Shutdown
        });
    let (entered, entry) = oneshot::channel();
    let driver = supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::infallible(PendingPanicOnDropSignal(Some(entered))),
        test_budget(),
    );
    entry.await.expect("signal polled before requesting stop");
    stop.request();
    let report = driver.await;
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert!(matches!(
        report.cause(),
        crate::RuntimeShutdownCause::Requested
    ));
    assert!(
        report
            .loops()
            .iter()
            .all(|record| matches!(record.result, Ok(RuntimeLoopExit::Shutdown)))
    );
    assert!(matches!(report.failure(),
        Some(RuntimeShutdownFailure::DescendantJoin { task: "shutdown_signal", source }) if source.is_panic()));
    assert!(!report.is_cooperatively_stopped());
    assert_eq!(report.is_success(), report.failure().is_none());
}

struct ErrorThenPanicOnDropSignal;

impl Future for ErrorThenPanicOnDropSignal {
    type Output = Result<(), io::Error>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(Err(io::Error::other("private signal setup failure")))
    }
}

impl Drop for ErrorThenPanicOnDropSignal {
    fn drop(&mut self) {
        panic!("private failed signal destructor panic");
    }
}

#[tokio::test]
async fn signal_error_survives_a_second_failure_during_signal_destruction() {
    let report = disabled_supervisor()
        .run_until_shutdown_report(
            RuntimeShutdownSignal::fallible(ErrorThenPanicOnDropSignal),
            test_budget(),
        )
        .await;
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert!(matches!(
        report.cause(),
        crate::RuntimeShutdownCause::SignalFailed
    ));
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::Signal { .. })
    ));
    let error = report
        .signal_error()
        .expect("retain returned error before destruction");
    assert!(
        std::error::Error::source(error)
            .expect("retain original signal error")
            .downcast_ref::<io::Error>()
            .is_some()
    );
    assert!(
        report
            .descendants()
            .iter()
            .any(|record| record.task == "shutdown_signal"
                && record.error.as_ref().is_some_and(|error| error.is_panic()))
    );
    assert!(!report.is_cooperatively_stopped());
    assert!(!report.is_success());
    assert!(!format!("{report:?}").contains("private"));
    assert!(matches!(report.signal_panic(),
        Some(crate::RuntimeShutdownSignalPanic::Destruction { message })
            if message == "private failed signal destructor panic"));
}

#[tokio::test]
async fn unavailable_report_retains_live_signal_observations() {
    let mut supervisor = disabled_supervisor();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "pending", std::future::pending());
    let shutdown = supervisor.shutdown.clone();
    let mut driver = supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::fallible(ErrorThenPanicOnDropSignal),
        RuntimeShutdownBudget::new(Duration::from_secs(60), Duration::ZERO)
            .expect("long graceful allowance is valid"),
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        while shutdown.signal_error().is_none() || shutdown.signal_panic().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("signal observations are recorded before channel closure");
    driver.report.close();
    let report = driver.await;

    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Interrupted { .. }
    ));
    assert_eq!(report.cause(), crate::RuntimeShutdownCause::SignalFailed);
    assert!(report.signal_error().is_some());
    assert!(matches!(
        report.signal_panic(),
        Some(crate::RuntimeShutdownSignalPanic::Destruction { message })
            if message == "private failed signal destructor panic"
    ));
    assert!(!report.is_success());
    assert!(!report.is_cooperatively_stopped());
}

#[test]
fn never_polled_signal_destructor_cannot_unwind_the_settlement_owner() {
    use futures_util::FutureExt;
    let owner = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("construct captured runtime");
    let driver = {
        let _entered = owner.enter();
        disabled_supervisor().run_until_shutdown_report(
            RuntimeShutdownSignal::infallible(PanicOnDropSignal),
            test_budget(),
        )
    };
    drop(owner);
    let report = driver
        .now_or_never()
        .expect("owner destruction delivers partial report");
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Interrupted { .. }
    ));
    assert!(!report.is_cooperatively_stopped());
    assert!(!report.is_success());
}

#[test]
fn terminal_call_after_captured_runtime_stops_contains_signal_destructor_panic() {
    use futures_util::FutureExt;
    let owner = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("construct captured runtime");
    let supervisor = {
        let _entered = owner.enter();
        disabled_supervisor()
    };
    drop(owner);

    let driver = catch_unwind(AssertUnwindSafe(|| {
        supervisor.run_until_shutdown_report(
            RuntimeShutdownSignal::infallible(PanicOnDropSignal),
            test_budget(),
        )
    }))
    .expect("terminal call contains never-polled signal destruction panic");
    let report = driver
        .now_or_never()
        .expect("stopped owner reports without polling");
    assert!(matches!(
        report.signal_panic(),
        Some(crate::RuntimeShutdownSignalPanic::Destruction { message })
            if message == "private signal destructor panic"
    ));
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Interrupted { .. }
    ));
    assert!(!report.is_cooperatively_stopped());
    assert!(!report.is_success());
}

#[test]
fn owner_loss_retains_an_already_observed_signal_error() {
    use futures_util::FutureExt;
    let owner = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("construct captured runtime");
    let (entered, entry) = oneshot::channel();
    let driver = {
        let _entered = owner.enter();
        let mut supervisor = disabled_supervisor();
        supervisor
            .tasks
            .spawn_on(&supervisor.runtime, "pending", std::future::pending());
        supervisor.run_until_shutdown_report(
            RuntimeShutdownSignal::fallible(async move {
                entered.send(()).expect("test observes signal error");
                Err::<(), _>(io::Error::other("private retained error"))
            }),
            test_budget(),
        )
    };
    owner.block_on(entry).expect("signal polled to completion");
    drop(owner);
    let report = driver.now_or_never().expect("owner loss delivers evidence");
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Interrupted { .. }
    ));
    assert!(report.signal_error().is_some());
    assert!(matches!(
        report.cause(),
        crate::RuntimeShutdownCause::SignalFailed
    ));
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::Signal { .. })
    ));
    assert!(!report.is_success());
    assert!(!report.is_cooperatively_stopped());
}

#[tokio::test]
async fn unobserved_failure_diagnostic_redacts_panic_contents() {
    let log = LogBuffer::default();
    let _capture = capture_logs(&log);
    let mut supervisor = disabled_supervisor();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "panicking", async {
            panic!("private native panic payload");
        });
    supervisor.tasks.wait_until_finished_for_tests().await;
    let driver = supervisor.shutdown_report(test_budget());
    wait_for_queued_report(&driver).await;
    drop(driver);
    let text = log.text();
    assert_eq!(text.matches(UNOBSERVED).count(), 1);
    assert!(!text.contains("private native panic payload"));
    assert!(text.contains("successful=false"));
}
