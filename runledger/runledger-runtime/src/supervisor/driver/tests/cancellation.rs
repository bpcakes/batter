use super::*;

fn signal_record(report: &RuntimeShutdownReport) -> &crate::RuntimeTaskRecord {
    report
        .descendants()
        .iter()
        .find(|record| record.task == "shutdown_signal")
        .expect("retain the shutdown signal join")
}

async fn assert_initiator_survives_grace(descendants: &crate::settlement::TaskRegistry) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !descendants.graceful_abort_started_for_tests() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("settlement enters the abort allowance");
    assert!(
        descendants
            .snapshot()
            .1
            .iter()
            .any(|task| { task.task == "shutdown_signal" && !task.abort_requested })
    );
}

fn assert_initiator_joined(report: &RuntimeShutdownReport) {
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::GracefulTimeout
    ));
    assert!(report.unjoined().is_empty());
    assert!(report.is_cooperatively_stopped());
    assert!(!report.is_success());
    let signal = signal_record(report);
    assert!(!signal.abort_requested);
    assert!(signal.error.is_none());
}

fn abort_budget() -> RuntimeShutdownBudget {
    RuntimeShutdownBudget::new(Duration::ZERO, Duration::from_secs(1))
        .expect("zero grace with an abort allowance is valid")
}

async fn wait_for_signal(entered: oneshot::Receiver<()>, message: &str) {
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect(message)
        .expect("signal dropped before reaching the expected stage");
}

struct BlockingDropSignal {
    entered: Option<oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}

impl Future for BlockingDropSignal {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Ready(())
    }
}

impl Drop for BlockingDropSignal {
    fn drop(&mut self) {
        if let Some(entered) = self.entered.take() {
            entered.send(()).expect("test observes signal destruction");
        }
        tokio::task::block_in_place(|| {
            let _ = self.release.recv();
        });
    }
}

async fn block_signal_destruction(
    supervisor: Supervisor,
    budget: RuntimeShutdownBudget,
) -> (RuntimeShutdownDriver, std::sync::mpsc::Sender<()>) {
    let (entered, entry) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let driver = supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::infallible(BlockingDropSignal {
            entered: Some(entered),
            release: blocked,
        }),
        budget,
    );
    wait_for_signal(entry, "signal reaches guarded destruction").await;
    (driver, release)
}

struct BlockingPollSignal {
    entered: Option<oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
    dropped: Option<oneshot::Sender<()>>,
    panic_on_drop: bool,
}

impl Future for BlockingPollSignal {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if let Some(entered) = this.entered.take() {
            entered.send(()).expect("test observes signal polling");
        }
        tokio::task::block_in_place(|| this.release.recv())
            .expect("test releases the blocked signal poll");
        Poll::Pending
    }
}

impl Drop for BlockingPollSignal {
    fn drop(&mut self) {
        if let Some(dropped) = self.dropped.take() {
            dropped
                .send(())
                .expect("test observes guarded signal destruction");
        }
        if self.panic_on_drop {
            panic!("private abort-path signal destruction panic");
        }
    }
}

struct SignalAbort {
    driver: RuntimeShutdownDriver,
    release: std::sync::mpsc::Sender<()>,
    dropped: oneshot::Receiver<()>,
}

impl SignalAbort {
    async fn join(self) -> RuntimeShutdownReport {
        self.release.send(()).expect("release blocked signal poll");
        let report = self.driver.await;
        self.dropped
            .await
            .expect("joined cancellation completed guarded destruction");
        report
    }
}

async fn begin_signal_abort(panic_on_drop: bool) -> SignalAbort {
    let supervisor = disabled_supervisor();
    let shutdown = supervisor.shutdown.clone();
    let descendants = supervisor.descendants.clone();
    let (entered, entry) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let (drop_tx, dropped) = oneshot::channel();
    let driver = supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::infallible(BlockingPollSignal {
            entered: Some(entered),
            release: blocked,
            dropped: Some(drop_tx),
            panic_on_drop,
        }),
        abort_budget(),
    );
    wait_for_signal(entry, "signal poll blocks before external stop").await;
    shutdown.request();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (_, unjoined) = descendants.snapshot();
            if unjoined
                .iter()
                .any(|task| task.task == "shutdown_signal" && task.abort_requested)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("settlement owner requests signal cancellation");
    SignalAbort {
        driver,
        release,
        dropped,
    }
}

struct BlockingErrorOutputSignal {
    poll_entered: Option<oneshot::Sender<()>>,
    release_poll: std::sync::mpsc::Receiver<()>,
    destruction_entered: Option<oneshot::Sender<()>>,
    release_destruction: std::sync::mpsc::Receiver<()>,
}

impl Future for BlockingErrorOutputSignal {
    type Output = Result<(), io::Error>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(entered) = this.poll_entered.take() {
            entered.send(()).expect("test observes signal polling");
        }
        this.release_poll
            .recv()
            .expect("test releases the blocked signal poll");
        Poll::Ready(Err(io::Error::other("losing signal failed")))
    }
}

impl Drop for BlockingErrorOutputSignal {
    fn drop(&mut self) {
        if let Some(entered) = self.destruction_entered.take() {
            entered
                .send(())
                .expect("test observes losing signal destruction");
        }
        self.release_destruction
            .recv()
            .expect("test releases losing signal destruction");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_aborted_custom_signal_denies_cleanup_with_zero_grace() {
    let abort = begin_signal_abort(false).await;
    let report = abort.join().await;

    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::GracefulTimeout
    ));
    assert!(report.unjoined().is_empty());
    assert!(!report.is_cooperatively_stopped());
    assert!(!report.is_success());
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::GracefulTimeout)
    ));
    let signal = signal_record(&report);
    assert!(signal.abort_requested);
    assert!(!signal.cancelled_by_owner());
    assert!(signal.cancelled_by_abort());
    assert!(
        signal
            .error
            .as_ref()
            .is_some_and(|error| error.is_cancelled())
    );
    assert!(matches!(
        signal.failure(),
        Some(RuntimeShutdownFailure::DescendantJoin {
            task: "shutdown_signal",
            source,
        }) if source.is_cancelled()
    ));
}

async fn assert_owner_cancellation(signal: RuntimeShutdownSignal) {
    let supervisor = disabled_supervisor();
    let shutdown = supervisor.shutdown.clone();
    let descendants = supervisor.descendants.clone();
    let driver = supervisor.run_until_shutdown_report(signal, test_budget());

    shutdown.request();
    descendants.abort_all();
    let report = driver.await;

    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert!(report.is_cooperatively_stopped());
    assert!(report.is_success());
    let signal = signal_record(&report);
    assert!(signal.abort_requested);
    assert!(signal.cancelled_by_owner());
    assert!(signal.cancelled_by_abort());
    assert!(signal.error.is_none());
    assert!(signal.failure().is_none());
}

#[tokio::test]
async fn runtime_authored_pending_signal_owner_cancellation_is_accounted() {
    assert_owner_cancellation(RuntimeShutdownSignal::pending()).await;
}

#[tokio::test]
async fn runtime_authored_ctrl_c_owner_cancellation_is_accounted() {
    assert_owner_cancellation(RuntimeShutdownSignal::ctrl_c()).await;
}

#[cfg(unix)]
#[test]
fn ctrl_c_without_a_signal_driver_is_retained_as_panic_evidence() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("construct Tokio runtime without I/O");
    let report = runtime.block_on(async {
        disabled_supervisor()
            .run_until_shutdown_report(RuntimeShutdownSignal::ctrl_c(), test_budget())
            .await
    });

    assert!(matches!(
        report.signal_panic(),
        Some(crate::RuntimeShutdownSignalPanic::Poll { .. })
    ));
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::DescendantJoin {
            task: "shutdown_signal",
            source,
        }) if source.is_panic()
    ));
    assert!(!report.is_cooperatively_stopped());
    assert!(!report.is_success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_phase_signal_destruction_panic_directly_denies_cleanup() {
    let abort = begin_signal_abort(true).await;
    let report = abort.join().await;

    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::GracefulTimeout
    ));
    assert!(report.unjoined().is_empty());
    assert!(
        report
            .descendants()
            .iter()
            .any(|record| { record.task == "shutdown_signal" && record.abort_requested })
    );
    assert!(matches!(report.signal_panic(),
        Some(crate::RuntimeShutdownSignalPanic::Destruction { message })
            if message == "private abort-path signal destruction panic"));
    assert!(!report.is_cooperatively_stopped());
    assert!(!report.is_success());
    assert_eq!(report.is_success(), report.failure().is_none());
}

#[tokio::test]
async fn unjoined_initiating_signal_still_denies_cleanup_without_self_abort() {
    let supervisor = disabled_supervisor();
    supervisor
        .descendants
        .spawn_initiating_shutdown_signal_on_for_tests(&supervisor.runtime, std::future::pending());
    let report = tokio::time::timeout(
        Duration::from_secs(2),
        supervisor.shutdown_report(
            RuntimeShutdownBudget::new(Duration::ZERO, Duration::ZERO)
                .expect("zero budget is valid"),
        ),
    );
    let report = report.await.expect("zero-budget settlement is bounded");

    assert!(
        matches!(
            report.settlement(),
            RuntimeShutdownSettlement::AbortTimeout { .. }
        ),
        "unexpected settlement: {:?}",
        report.settlement()
    );
    assert!(
        report
            .unjoined()
            .iter()
            .any(|task| task.task == "shutdown_signal" && !task.abort_requested)
    );
    assert!(!report.is_cooperatively_stopped());
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::AbortTimeout { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_publishes_stop_before_its_blocking_destruction_joins() {
    let supervisor = disabled_supervisor();
    let shutdown = supervisor.shutdown.clone();
    let (driver, release_tx) = block_signal_destruction(supervisor, test_budget()).await;
    assert!(
        shutdown.is_requested(),
        "signal output publishes stop before guarded destruction joins"
    );
    release_tx.send(()).expect("release signal destruction");

    let report = driver.await;
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert!(report.unjoined().is_empty());
    assert!(report.is_success());
    assert!(report.is_cooperatively_stopped());
    assert!(report.descendants().iter().any(|record| {
        record.task == "shutdown_signal" && !record.abort_requested && record.error.is_none()
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initiating_signal_is_not_aborted_after_grace_expires() {
    let supervisor = disabled_supervisor();
    let descendants = supervisor.descendants.clone();
    let (driver, release_tx) = block_signal_destruction(supervisor, abort_budget()).await;
    assert_initiator_survives_grace(&descendants).await;

    release_tx
        .send(())
        .expect("release initiating signal destruction");
    let report = driver.await;
    assert_initiator_joined(&report);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signal_output_that_loses_first_cause_remains_abortable() {
    let mut supervisor = disabled_supervisor();
    let shutdown = supervisor.shutdown.clone();
    let descendants = supervisor.descendants.clone();
    let (fail_loop, fail_requested) = oneshot::channel();
    supervisor
        .tasks
        .spawn_on(&supervisor.runtime, "trigger", async move {
            fail_requested.await.expect("test fails the native loop");
            RuntimeLoopExit::Completed
        });
    let (poll_entered_tx, poll_entered_rx) = oneshot::channel();
    let (release_poll_tx, release_poll_rx) = std::sync::mpsc::channel();
    let (destruction_entered_tx, destruction_entered_rx) = oneshot::channel();
    let (release_destruction_tx, release_destruction_rx) = std::sync::mpsc::channel();
    let driver = supervisor.run_until_shutdown_report(
        RuntimeShutdownSignal::fallible(BlockingErrorOutputSignal {
            poll_entered: Some(poll_entered_tx),
            release_poll: release_poll_rx,
            destruction_entered: Some(destruction_entered_tx),
            release_destruction: release_destruction_rx,
        }),
        RuntimeShutdownBudget::new(Duration::from_secs(10), Duration::from_secs(1))
            .expect("test controls graceful escalation directly"),
    );
    let report = tokio::spawn(driver);

    wait_for_signal(
        poll_entered_rx,
        "signal poll blocks before another cause wins",
    )
    .await;
    fail_loop.send(()).expect("release failing native loop");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(
            shutdown.cause(),
            crate::RuntimeShutdownCause::LoopFailure("trigger")
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("native loop wins first-cause arbitration");

    release_poll_tx.send(()).expect("release signal output");
    wait_for_signal(
        destruction_entered_rx,
        "losing signal reaches guarded destruction",
    )
    .await;
    assert!(shutdown.signal_error().is_some());

    descendants.abort_after_graceful_timeout();
    assert!(
        descendants
            .snapshot()
            .1
            .iter()
            .any(|task| task.task == "shutdown_signal" && task.abort_requested)
    );

    release_destruction_tx
        .send(())
        .expect("release losing signal destruction");
    let report = report.await.expect("report waiter joins");
    assert!(matches!(
        report.cause(),
        crate::RuntimeShutdownCause::LoopFailure("trigger")
    ));
    assert!(report.signal_error().is_some());
    assert!(matches!(
        report.failure(),
        Some(RuntimeShutdownFailure::LoopExitedUnexpectedly { task: "trigger" })
    ));
    assert!(
        report
            .descendants()
            .iter()
            .any(|record| { record.task == "shutdown_signal" && record.abort_requested })
    );
    assert!(!report.is_success());
}

#[tokio::test]
async fn initiating_signal_uses_abort_allowance_without_self_abort() {
    let supervisor = disabled_supervisor();
    let descendants = supervisor.descendants.clone();
    let (release_tx, release_rx) = oneshot::channel();
    descendants.spawn_initiating_shutdown_signal_on_for_tests(&supervisor.runtime, async move {
        let _ = release_rx.await;
    });
    let driver = supervisor.shutdown_report(abort_budget());
    let mut report = tokio::spawn(driver);

    assert_initiator_survives_grace(&descendants).await;

    release_tx.send(()).expect("release initiating signal join");
    let report = tokio::time::timeout(Duration::from_secs(2), &mut report)
        .await
        .expect("report completes inside the abort allowance")
        .expect("report waiter joins");
    assert_initiator_joined(&report);
}

#[tokio::test]
async fn fallible_ok_signal_is_a_clean_requested_trigger() {
    let report = disabled_supervisor()
        .run_until_shutdown_report(
            RuntimeShutdownSignal::fallible(std::future::ready(Ok::<(), io::Error>(()))),
            test_budget(),
        )
        .await;

    assert_eq!(report.cause(), crate::RuntimeShutdownCause::Requested);
    assert!(report.signal_error().is_none());
    assert!(report.signal_panic().is_none());
    assert!(report.is_success());
    assert!(report.is_cooperatively_stopped());
}

async fn assert_losing_signal_retires(budget: RuntimeShutdownBudget) {
    let supervisor = disabled_supervisor();
    let shutdown = supervisor.shutdown.clone();
    let (driver, destruction) = wait_for_pending_signal(supervisor, budget).await;
    shutdown.request();
    destruction
        .await
        .expect("losing signal is destroyed within graceful allowance");
    let report = tokio::time::timeout(Duration::from_secs(3), driver)
        .await
        .expect("native settlement completes within the test allowance");

    assert_eq!(report.cause(), crate::RuntimeShutdownCause::Requested);
    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::Settled
    ));
    assert!(report.signal_error().is_none());
    assert!(report.is_success());
    assert!(report.is_cooperatively_stopped());
    let signal = signal_record(&report);
    assert!(!signal.abort_requested);
    assert!(signal.error.is_none());
    assert!(matches!(
        report.classify(),
        crate::RuntimeSettlement::Clean(_)
    ));
}

#[tokio::test]
async fn application_signal_that_loses_requested_cause_retires_cleanly() {
    assert_losing_signal_retires(test_budget()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_application_signal_retires_within_nonzero_grace_on_multithread_runtime() {
    let budget = RuntimeShutdownBudget::new(Duration::from_millis(250), Duration::from_secs(1))
        .expect("nonzero grace and abort allowance are valid");
    assert_losing_signal_retires(budget).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_driver_during_abort_join_keeps_owner_settlement_alive() {
    let abort = begin_signal_abort(false).await;
    let report = abort.driver.drop_and_retain_report_for_tests();
    abort
        .release
        .send(())
        .expect("release abort-phase signal destruction");
    abort
        .dropped
        .await
        .expect("driver drop does not cancel guarded destruction");
    let report = report
        .await
        .expect("settlement owner survives driver drop")
        .observe();

    assert!(matches!(
        report.settlement(),
        RuntimeShutdownSettlement::GracefulTimeout
    ));
    let signal = signal_record(&report);
    assert!(signal.abort_requested);
    assert!(
        signal
            .error
            .as_ref()
            .is_some_and(|error| error.is_cancelled())
    );
    assert!(!report.is_cooperatively_stopped());
}
