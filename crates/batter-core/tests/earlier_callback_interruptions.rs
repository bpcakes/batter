//! Exhaustive `ShutdownOutcome` classification, conservative vs assumed
//! callback-ownership cleanup, and late process stop-clock reconciliation.
#![deny(unused_must_use)]
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[path = "support/dispatch.rs"]
mod test_dispatch;

use batter_core::{
    BoxError,
    cleanup::{CleanupBudget, CleanupOutcome, SkipReason},
    lifecycle::{
        Fatal, ManagedComponent, ManagedDisposition, ManagedInitialization, ManagedSettlement,
        ProcessAdmissionError, ProcessCapacity, ShutdownBudget, ShutdownFailure, ShutdownOutcome,
        Supervisor, classify_shutdown,
    },
    operation::OperationOwner,
    periodic::{PeriodicPolicy, PeriodicShutdown, PeriodicStartup, register_periodic_in},
    service::{self, CompletionCoverage, DiagnosticCompletion, DiagnosticOutcome, Diagnostics},
    startup::Startup,
};
use std::{
    fmt,
    future::{pending, poll_fn},
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};
use tracing_subscriber::prelude::*;

struct Dispositions(ManagedDisposition);

impl ManagedSettlement for Dispositions {
    fn disposition(&self) -> ManagedDisposition {
        self.0
    }
}

struct CoverageDiagnostics;

impl Diagnostics for CoverageDiagnostics {
    type Report = CompletionCoverage;

    async fn install(self, completion: DiagnosticCompletion) -> Self::Report {
        completion.wait().await.coverage()
    }
}

#[derive(Default)]
struct EventCapture {
    task: Option<String>,
    message: Option<String>,
}

impl tracing::field::Visit for EventCapture {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "task" {
            self.task = Some(value.to_owned());
        } else if field.name() == "message" {
            self.message = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" && self.message.is_none() {
            self.message = Some(format!("{value:?}"));
        }
    }
}

struct TaskObservationLayer {
    watched_task: &'static str,
    observed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    events: Arc<Mutex<Vec<(tracing::Level, String)>>>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TaskObservationLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != "batter" {
            return;
        }
        let mut capture = EventCapture::default();
        event.record(&mut capture);
        if capture.task.as_deref() == Some(self.watched_task) {
            let message = capture.message.unwrap_or_default();
            self.events
                .lock()
                .unwrap()
                .push((*event.metadata().level(), message));
            if let Some(notify) = self.observed.lock().unwrap().take() {
                notify();
            }
        }
    }
}

fn cleanup_budget() -> CleanupBudget {
    let second = Duration::from_secs(1);
    CleanupBudget::new(second, second, second).unwrap()
}

fn shutdown_budget() -> ShutdownBudget {
    let second = Duration::from_secs(1);
    ShutdownBudget::new(second, second, second, cleanup_budget()).unwrap()
}

fn context() -> batter_core::operation::OperationContext {
    OperationOwner::new(Duration::from_secs(5))
        .unwrap()
        .into_context()
}

fn register_managed_disposition(
    supervisor: &mut Supervisor,
    name: &'static str,
    disposition: ManagedDisposition,
) {
    supervisor
        .register_managed(name, context(), move |_| {
            let (stop, stopped) = oneshot::channel();
            let mut stop = Some(stop);
            Ok(ManagedComponent::new(
                async { Ok(()) },
                pending(),
                move |started| {
                    if let Some(stop) = stop.take() {
                        let _ = stop.send(());
                    }
                    started
                },
                async move {
                    let _ = stopped.await;
                    Dispositions(disposition)
                },
            ))
        })
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn conservative_earlier_interruptions_skip_cleanup_and_classify_across_every_surface() {
    let count = NonZeroU64::new(3).unwrap();
    let latest_at = Instant::now();
    tokio::time::advance(Duration::from_millis(10)).await;
    let disposition =
        ManagedDisposition::CleanupSkippedAfterEarlierInterruptions { count, latest_at };

    let mut supervisor = Supervisor::new(shutdown_budget());
    register_managed_disposition(&mut supervisor, "worker", disposition);
    let closed = Arc::new(AtomicBool::new(false));
    let closing = closed.clone();
    supervisor
        .on_cleanup("postgres.pool", move || async move {
            closing.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();

    let running = supervisor.start();
    let observer = running.observer();
    running.status().wait_ready().await.unwrap();

    let checked = running.shutdown_checked().await;
    assert!(checked.is_err());
    assert!(!closed.load(Ordering::SeqCst));

    for outcome in [
        running.wait_outcome().await,
        observer.wait_outcome().await,
        classify_shutdown(running.wait_report().await),
        ShutdownOutcome::from_checked(checked),
    ] {
        let ShutdownOutcome::CleanupSkippedAfterEarlierInterruptions(skipped) = outcome else {
            panic!("expected CleanupSkippedAfterEarlierInterruptions, got {outcome:?}");
        };
        assert_eq!(skipped.count(), count);
        assert_eq!(skipped.report().cleanup.records.len(), 0);
        assert_eq!(skipped.report().cleanup.skipped.len(), 1);
        assert_eq!(
            skipped.report().cleanup.skipped[0].reason,
            SkipReason::UnsafeTaskExit
        );
    }

    let mut hookless_ready = Supervisor::new(shutdown_budget());
    register_managed_disposition(&mut hookless_ready, "worker", disposition);
    let unapproved = hookless_ready.start_unapproved();
    let running_hookless = unapproved.approve_readiness();
    running_hookless.status().wait_ready().await.unwrap();
    let ShutdownOutcome::CleanupSkippedAfterEarlierInterruptions(skipped) =
        running_hookless.shutdown_outcome().await
    else {
        panic!("hookless conservative stop must still report skipped cleanup policy");
    };
    assert_eq!(skipped.count(), count);
    assert!(skipped.into_report().cleanup.skipped.is_empty());
}

#[tokio::test(start_paused = true)]
async fn drain_during_managed_initialization_fails_despite_historical_interruptions() {
    let disposition = ManagedDisposition::CleanupSkippedAfterEarlierInterruptions {
        count: NonZeroU64::MIN,
        latest_at: Instant::now(),
    };
    tokio::time::advance(Duration::from_millis(10)).await;
    let mut supervisor = Supervisor::new(shutdown_budget());
    let (initializing, started) = oneshot::channel();
    supervisor
        .register_managed("worker", context(), move |_| {
            let (stop, stopped) = oneshot::channel();
            let mut stop = Some(stop);
            Ok(ManagedComponent::new(
                async move {
                    initializing.send(()).unwrap();
                    pending().await
                },
                pending(),
                move |since| {
                    if let Some(stop) = stop.take() {
                        stop.send(()).unwrap();
                    }
                    since
                },
                async move {
                    stopped.await.unwrap();
                    Dispositions(disposition)
                },
            ))
        })
        .unwrap();
    let running = supervisor.start();
    started.await.unwrap();
    let ShutdownOutcome::Failed(failed) = running.shutdown_outcome().await else {
        panic!("drain during managed initialization must produce Failed");
    };
    let ShutdownFailure::Report(report) = failed.into_failure() else {
        panic!("drain during managed initialization must carry a report");
    };
    let managed = &report.managed[0].outcome;
    assert!(matches!(
        managed.initialization,
        ManagedInitialization::Draining
    ));
    assert_eq!(
        managed.settlement.as_ref().unwrap().disposition(),
        disposition
    );
}

#[tokio::test(start_paused = true)]
async fn permitted_earlier_interruptions_run_lifo_cleanup_stop_support_early_and_report_coverage() {
    let count = NonZeroU64::new(2).unwrap();
    let latest_at = Instant::now();
    tokio::time::advance(Duration::from_millis(10)).await;
    let disposition =
        ManagedDisposition::CleanupPermittedAfterEarlierInterruptions { count, latest_at };
    let order = Arc::new(Mutex::new(Vec::new()));

    let process = Supervisor::new(shutdown_budget());
    let status = process.status();
    let startup_order = order.clone();
    let startup = Startup::protected(process, context(), cleanup_budget(), async move |scope| {
        let first = startup_order.clone();
        scope
            .reserve_cleanup("postgres.pool")?
            .register(move || async move {
                first.lock().unwrap().push("postgres.pool");
                Ok(())
            });
        let second = startup_order.clone();
        scope
            .reserve_cleanup("cache.client")?
            .register(move || async move {
                second.lock().unwrap().push("cache.client");
                Ok(())
            });
        let policy = PeriodicPolicy::new(
            Duration::from_millis(200),
            Duration::from_millis(50),
            PeriodicStartup::immediate(),
            PeriodicShutdown::SupportThroughDrain,
        )?;
        let _reader = register_periodic_in(scope, "quota.expiry", policy, |_| async {
            Ok::<(), batter_core::periodic::PeriodicFailure<std::io::Error>>(())
        })?;
        scope
            .registration()
            .register_managed("worker", context(), move |_| {
                let (stop, stopped) = oneshot::channel();
                let mut stop = Some(stop);
                Ok(ManagedComponent::new(
                    async { Ok(()) },
                    pending(),
                    move |started| {
                        if let Some(stop) = stop.take() {
                            let _ = stop.send(());
                        }
                        started
                    },
                    async move {
                        let _ = stopped.await;
                        Dispositions(disposition)
                    },
                ))
            })?;
        Ok::<(), batter_core::startup::ApplicationError>(())
    });

    let owner = service::start(startup, CoverageDiagnostics);
    status.wait_ready().await.unwrap();
    owner.request_shutdown();
    let completion = owner.wait().await;

    assert_eq!(
        *order.lock().unwrap(),
        ["cache.client", "postgres.pool"],
        "LIFO finalizers must run after permitted earlier callback interruptions"
    );
    assert!(matches!(
        completion.diagnostics(),
        DiagnosticOutcome::Completed(CompletionCoverage::Reported)
    ));
    let Some(ShutdownOutcome::CleanedUpAfterEarlierInterruptions(cleaned)) =
        completion.service().shutdown_outcome()
    else {
        panic!("expected CleanedUpAfterEarlierInterruptions, got {completion:?}");
    };
    assert_eq!(cleaned.count(), count);
    assert!(!cleaned.report().is_success());
    assert!(!cleaned.report().forced_cancellation);
}

#[tokio::test(start_paused = true)]
async fn conservative_earlier_interruptions_keep_periodic_support_running_until_forced_cancel() {
    let count = NonZeroU64::new(1).unwrap();
    let latest_at = Instant::now();
    tokio::time::advance(Duration::from_millis(10)).await;
    let disposition =
        ManagedDisposition::CleanupSkippedAfterEarlierInterruptions { count, latest_at };
    let closed = Arc::new(AtomicBool::new(false));
    let closing = closed.clone();

    let process = Supervisor::new(shutdown_budget());
    let status = process.status();
    let startup = Startup::protected(process, context(), cleanup_budget(), async move |scope| {
        scope
            .reserve_cleanup("postgres.pool")?
            .register(move || async move {
                closing.store(true, Ordering::SeqCst);
                Ok(())
            });
        let policy = PeriodicPolicy::new(
            Duration::from_millis(200),
            Duration::from_millis(50),
            PeriodicStartup::immediate(),
            PeriodicShutdown::SupportThroughDrain,
        )?;
        let _reader = register_periodic_in(scope, "quota.expiry", policy, |_| async {
            Ok::<(), batter_core::periodic::PeriodicFailure<std::io::Error>>(())
        })?;
        scope
            .registration()
            .register_managed("worker", context(), move |_| {
                let (stop, stopped) = oneshot::channel();
                let mut stop = Some(stop);
                Ok(ManagedComponent::new(
                    async { Ok(()) },
                    pending(),
                    move |started| {
                        if let Some(stop) = stop.take() {
                            let _ = stop.send(());
                        }
                        started
                    },
                    async move {
                        let _ = stopped.await;
                        Dispositions(disposition)
                    },
                ))
            })?;
        Ok::<(), batter_core::startup::ApplicationError>(())
    });

    let running = startup.start().finish().await.unwrap();
    status.wait_ready().await.unwrap();
    let ShutdownOutcome::Failed(failed) = running.shutdown_outcome().await else {
        panic!("active SupportThroughDrain under conservative skip must escalate and fail");
    };
    let report = failed.report().expect("report failure");
    assert!(report.forced_cancellation);
    assert!(!closed.load(Ordering::SeqCst));
    assert_eq!(report.cleanup.skipped.len(), 1);
    assert_eq!(report.cleanup.skipped[0].reason, SkipReason::UnsafeTaskExit);
}

fn peer_clock_budget() -> ShutdownBudget {
    let generous = Duration::from_secs(30);
    ShutdownBudget::new(generous, generous, generous, cleanup_budget()).unwrap()
}

fn register_peer_clock_workers(
    supervisor: &mut Supervisor,
    disposition_at_t2: ManagedDisposition,
    t1_peer_stop: Instant,
    allow_clock_update: std::sync::mpsc::Receiver<()>,
    b_tightened_tx: oneshot::Sender<()>,
    parent_checked_rx: oneshot::Receiver<()>,
) {
    let a_stopped = Arc::new(AtomicBool::new(false));
    let a_stopped_poll = a_stopped.clone();
    supervisor
        .register_managed("worker_a", context(), move |_| {
            Ok(ManagedComponent::new(
                async { Ok(()) },
                pending(),
                move |started| {
                    a_stopped.store(true, Ordering::SeqCst);
                    started
                },
                poll_fn(move |_| {
                    if a_stopped_poll.load(Ordering::SeqCst) {
                        Poll::Ready(Dispositions(disposition_at_t2))
                    } else {
                        Poll::Pending
                    }
                }),
            ))
        })
        .unwrap();

    let mut allow_clock_update = Some(allow_clock_update);
    let (b_stopped_tx, b_stopped_rx) = oneshot::channel();
    let mut b_stopped_tx = Some(b_stopped_tx);
    supervisor
        .register_managed("worker_b", context(), move |_| {
            Ok(ManagedComponent::new(
                async { Ok(()) },
                pending(),
                move |_started| {
                    if let Some(rx) = allow_clock_update.take() {
                        tokio::task::block_in_place(|| rx.recv_timeout(Duration::from_secs(30)))
                            .expect("parent must probe admission after worker_a is harvested and before worker_b tightens the clock");
                    }
                    if let Some(tx) = b_stopped_tx.take() {
                        let _ = tx.send(());
                    }
                    t1_peer_stop
                },
                async move {
                    // During initialization this parks on `b_stopped_rx`; once `stop` sends on
                    // `b_stopped_tx`, `drive` calls `request_since(t1_peer_stop)` before polling
                    // `settlement` again.
                    let _ = b_stopped_rx.await;
                    let _ = b_tightened_tx.send(());
                    let _ = parent_checked_rx.await;
                    Dispositions(ManagedDisposition::Clean)
                },
            ))
        })
        .unwrap();
}

async fn assert_peer_stop_clock_reclassifies(
    disposition_at_t2: ManagedDisposition,
    t1_peer_stop: Instant,
) {
    let expected_cooperative_wrapper = matches!(
        disposition_at_t2,
        ManagedDisposition::CleanupPermittedAfterEarlierInterruptions { .. }
            | ManagedDisposition::CleanupSkippedAfterEarlierInterruptions { .. }
    );
    let (a_wrapper_observed_tx, a_wrapper_observed_rx) = oneshot::channel();
    let (release_clock_update, allow_clock_update) = std::sync::mpsc::sync_channel(1);
    let worker_a_events = Arc::new(Mutex::new(Vec::new()));
    let dispatch = test_dispatch::new(tracing_subscriber::registry().with(TaskObservationLayer {
        watched_task: "worker_a",
        observed: Mutex::new(Some(Box::new(move || {
            let _ = a_wrapper_observed_tx.send(());
        }))),
        events: worker_a_events.clone(),
    }));

    let (b_tightened_tx, b_tightened_rx) = oneshot::channel();
    let (parent_checked_tx, parent_checked_rx) = oneshot::channel();
    let mut supervisor =
        Supervisor::with_process_capacity(peer_clock_budget(), ProcessCapacity::new(4).unwrap());
    register_peer_clock_workers(
        &mut supervisor,
        disposition_at_t2,
        t1_peer_stop,
        allow_clock_update,
        b_tightened_tx,
        parent_checked_rx,
    );

    let closed = Arc::new(AtomicBool::new(false));
    let closing = closed.clone();
    supervisor
        .on_cleanup("postgres.pool", move || async move {
            closing.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();

    let process = supervisor.process_handle().unwrap();
    let running = tracing::dispatcher::with_default(&dispatch, || supervisor.start());
    running.status().wait_ready().await.unwrap();

    let (entered, entering) = oneshot::channel();
    let receipt = process
        .try_spawn("parent.step", move |scope| async move {
            entered.send(()).unwrap();
            a_wrapper_observed_rx.await.unwrap();
            let before = scope.try_spawn("before.clock", |_| async {
                Ok::<_, Fatal<std::io::Error>>(())
            });
            if expected_cooperative_wrapper {
                before
                    .expect("cooperative wrapper leaves descendant admission open")
                    .wait()
                    .await
                    .unwrap();
            } else {
                assert!(
                    matches!(before, Err(ProcessAdmissionError::Closed)),
                    "failed settlement closes admission at publication"
                );
            }
            release_clock_update.send(()).unwrap();
            b_tightened_rx.await.unwrap();
            let attempt = scope.try_spawn("child.step", |_| async {
                Ok::<_, Fatal<std::io::Error>>(1_u64)
            });
            let closed_after_tightening = matches!(attempt, Err(ProcessAdmissionError::Closed));
            assert!(
                !scope.signal().is_cancelled(),
                "forced cancellation preceded the admission probe"
            );
            let _ = parent_checked_tx.send(());
            Ok::<_, Fatal<std::io::Error>>(closed_after_tightening)
        })
        .unwrap();
    entering.await.unwrap();

    let ShutdownOutcome::Failed(failed) = running.shutdown_outcome().await else {
        panic!("interruption overlapping tightened process clock must fail shutdown");
    };
    let report = failed.report().expect("report failure");
    assert!(
        receipt.wait().await.unwrap(),
        "descendant admission must close when a peer stop clock downgrades a settled component"
    );
    if expected_cooperative_wrapper {
        assert_eq!(
            *worker_a_events.lock().unwrap(),
            vec![(tracing::Level::DEBUG, "task exit observed".to_owned())]
        );
    }
    assert!(!closed.load(Ordering::SeqCst));
    assert!(
        !report.forced_cancellation,
        "the admitted parent completed during drain"
    );
    assert_unsettled_peer_report(report);
}

fn assert_unsettled_peer_report(report: &batter_core::lifecycle::ShutdownReport) {
    assert_eq!(report.cleanup.skipped.len(), 1);
    assert_eq!(report.cleanup.skipped[0].reason, SkipReason::UnsafeTaskExit);
    assert_eq!(
        report.managed[0]
            .outcome
            .settlement
            .as_ref()
            .unwrap()
            .disposition(),
        ManagedDisposition::Unsettled
    );
    assert_eq!(
        report.managed[0]
            .observer
            .snapshot()
            .settlement
            .as_ref()
            .unwrap()
            .disposition(),
        ManagedDisposition::Unsettled
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn earlier_peer_stop_clock_reclassifies_settled_component_and_closes_admission() {
    let count = NonZeroU64::new(1).unwrap();
    for case in 0..3 {
        let t1_peer_stop = Instant::now();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let latest_at = Instant::now();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let disposition = match case {
            0 => ManagedDisposition::CleanupPermittedAfterEarlierInterruptions { count, latest_at },
            1 => ManagedDisposition::CleanupSkippedAfterEarlierInterruptions { count, latest_at },
            _ => ManagedDisposition::FailedWithCleanupPermitted {
                latest_prior_interruption_at: Some(latest_at),
            },
        };
        assert_peer_stop_clock_reclassifies(disposition, t1_peer_stop).await;
    }
}

#[tokio::test(start_paused = true)]
async fn failed_cleanup_or_sibling_failure_after_earlier_interruptions_remains_failed() {
    let count = NonZeroU64::new(1).unwrap();
    let latest_at = Instant::now();
    tokio::time::advance(Duration::from_millis(10)).await;
    let permitted =
        ManagedDisposition::CleanupPermittedAfterEarlierInterruptions { count, latest_at };
    let skipped = ManagedDisposition::CleanupSkippedAfterEarlierInterruptions { count, latest_at };

    // 1. Permitted cleanup runs, and a finalizer returns an error -> Failed.
    let mut failing_cleanup = Supervisor::new(shutdown_budget());
    register_managed_disposition(&mut failing_cleanup, "worker", permitted);
    failing_cleanup
        .on_cleanup("postgres.pool", || async {
            Err(std::io::Error::other("pool-close-failed").into())
        })
        .unwrap();
    let running = failing_cleanup.start();
    running.status().wait_ready().await.unwrap();
    let ShutdownOutcome::Failed(failed) = running.shutdown_outcome().await else {
        panic!("failed finalizer must classify as ShutdownOutcome::Failed");
    };
    let report = failed.report().expect("report failure");
    assert_eq!(report.cleanup.records[0].outcome, CleanupOutcome::Failed);

    // 2. Sibling direct component fails while managed component has skipped policy -> Failed.
    let mut sibling_failed = Supervisor::new(shutdown_budget());
    register_managed_disposition(&mut sibling_failed, "worker", skipped);
    sibling_failed
        .register("http", |startup| async move {
            let shutdown = startup.acknowledge_started();
            shutdown.draining().await;
            Err::<_, BoxError>(std::io::Error::other("http-drain-error").into())
        })
        .unwrap();
    let running = sibling_failed.start();
    running.status().wait_ready().await.unwrap();
    assert!(matches!(
        running.shutdown_outcome().await,
        ShutdownOutcome::Failed(_)
    ));

    // 3. Mixed managed components (one permitted, one skipped) -> skips cleanup and sums counts.
    let mut mixed = Supervisor::new(shutdown_budget());
    register_managed_disposition(&mut mixed, "worker_a", permitted);
    register_managed_disposition(
        &mut mixed,
        "worker_b",
        ManagedDisposition::CleanupSkippedAfterEarlierInterruptions {
            count: NonZeroU64::new(4).unwrap(),
            latest_at,
        },
    );
    let closed = Arc::new(AtomicBool::new(false));
    let closing = closed.clone();
    mixed
        .on_cleanup("postgres.pool", move || async move {
            closing.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
    let running = mixed.start();
    running.status().wait_ready().await.unwrap();
    let ShutdownOutcome::CleanupSkippedAfterEarlierInterruptions(mixed_skipped) =
        running.shutdown_outcome().await
    else {
        panic!("mixed policies must conservatively skip cleanup");
    };
    assert_eq!(mixed_skipped.count().get(), 5);
    assert!(!closed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn forced_cancellation_excludes_earlier_interruption_witnesses() {
    let count = NonZeroU64::new(2).unwrap();
    let latest_at = Instant::now();
    tokio::time::advance(Duration::from_millis(10)).await;
    for disposition in [
        ManagedDisposition::CleanupPermittedAfterEarlierInterruptions { count, latest_at },
        ManagedDisposition::CleanupSkippedAfterEarlierInterruptions { count, latest_at },
    ] {
        let mut supervisor = Supervisor::new(shutdown_budget());
        register_managed_disposition(&mut supervisor, "worker", disposition);
        supervisor
            .register("http", |startup| async move {
                let shutdown = startup.acknowledge_started();
                shutdown.cancelled().await;
                Ok::<_, BoxError>(shutdown.stopped())
            })
            .unwrap();
        let running = supervisor.start();
        running.status().wait_ready().await.unwrap();
        let ShutdownOutcome::Failed(failed) = running.shutdown_outcome().await else {
            panic!("forced cancellation must never mint an earlier-interruption witness");
        };
        assert!(failed.report().expect("report failure").forced_cancellation);
    }
}

#[tokio::test(start_paused = true)]
async fn draining_finite_work_can_still_admit_descendants_after_managed_earlier_interruptions() {
    let count = NonZeroU64::new(1).unwrap();
    let latest_at = Instant::now();
    tokio::time::advance(Duration::from_millis(10)).await;
    let (worker_observed_tx, worker_observed_rx) = oneshot::channel();
    let worker_events = Arc::new(Mutex::new(Vec::new()));
    let dispatch = test_dispatch::new(tracing_subscriber::registry().with(TaskObservationLayer {
        watched_task: "worker",
        observed: Mutex::new(Some(Box::new(move || {
            let _ = worker_observed_tx.send(());
        }))),
        events: worker_events.clone(),
    }));

    let mut supervisor =
        Supervisor::with_process_capacity(shutdown_budget(), ProcessCapacity::new(4).unwrap());
    register_managed_disposition(
        &mut supervisor,
        "worker",
        ManagedDisposition::CleanupPermittedAfterEarlierInterruptions { count, latest_at },
    );
    let process = supervisor.process_handle().unwrap();
    let running = tracing::dispatcher::with_default(&dispatch, || supervisor.start());
    running.status().wait_ready().await.unwrap();

    let (entered, entering) = oneshot::channel();
    let receipt = process
        .try_spawn("parent.step", move |scope| async move {
            entered.send(()).unwrap();
            scope.signal().draining().await;
            // Synchronize strictly after the coordinator harvests the managed wrapper exit.
            worker_observed_rx.await.unwrap();
            let child = scope
                .try_spawn("child.step", |_| async {
                    Ok::<_, Fatal<std::io::Error>>(42_u64)
                })
                .expect("active process scope must stay open during cooperative drain");
            let value = child.wait().await.expect("child finishes");
            Ok::<_, Fatal<std::io::Error>>(value)
        })
        .unwrap();
    entering.await.unwrap();

    let outcome = running.shutdown_outcome().await;
    assert_eq!(receipt.wait().await.unwrap(), 42);
    let ShutdownOutcome::CleanedUpAfterEarlierInterruptions(cleaned) = outcome else {
        panic!("expected CleanedUpAfterEarlierInterruptions, got {outcome:?}");
    };
    assert_eq!(cleaned.report().completed_process_tasks, 2);
    assert_eq!(
        *worker_events.lock().unwrap(),
        vec![(tracing::Level::DEBUG, "task exit observed".to_owned())],
        "cooperative managed exit after earlier interruptions must log DEBUG task exit observed"
    );
}
