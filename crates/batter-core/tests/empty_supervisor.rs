//! Empty unapproved supervisor rejection, recovery, and capacity-only startup.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

use batter_core::{
    BoxError, RedactedDiagnostic,
    cleanup::CleanupBudget,
    lifecycle::{
        EmptySupervisorError, Fatal, ProcessCapacity, Readiness, ShutdownBudget, Supervisor,
    },
};
use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

fn cleanup_budget() -> CleanupBudget {
    CleanupBudget::new(
        Duration::from_millis(50),
        Duration::from_millis(50),
        Duration::from_millis(50),
    )
    .unwrap()
}

fn budget() -> ShutdownBudget {
    ShutdownBudget::new(
        Duration::from_millis(50),
        Duration::from_millis(50),
        Duration::from_millis(50),
        cleanup_budget(),
    )
    .unwrap()
}

fn assert_error_bounds<T: Error + RedactedDiagnostic + Send + Sync + 'static>() {}

#[test]
fn empty_supervisor_rejects_without_runtime_and_preserves_handles_until_drop() {
    assert_error_bounds::<EmptySupervisorError>();
    let supervisor = Supervisor::new(budget());
    assert!(supervisor.is_empty());
    let status = supervisor.status();
    let signal = supervisor.handle().signal();
    let Err(error) = supervisor.start_unapproved() else {
        panic!("empty supervisor cannot become ready");
    };
    assert_eq!(format!("{error:?}"), "EmptySupervisorError");
    assert!(error.to_string().contains("new_with_readiness_approval"));
    assert_eq!(error.diagnostic_cause().code, "shutdown.empty_supervisor");
    assert_eq!(status.readiness(), Readiness::Starting);
    assert!(!signal.is_cancelled());

    let boxed: BoxError = error.into();
    drop(boxed);
    assert_eq!(status.readiness(), Readiness::Draining);
    assert!(signal.is_cancelled());
}

#[tokio::test]
async fn empty_supervisor_error_recovers_and_runs_registered_cleanup() {
    let mut supervisor = Supervisor::new(budget());
    let ran = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ran);
    supervisor
        .on_cleanup("resource", move || async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
    assert!(supervisor.is_empty());
    let status = supervisor.status();
    let signal = supervisor.handle().signal();

    let Err(error) = supervisor.start_unapproved() else {
        panic!("cleanup-only supervisor has no components or process capacity");
    };
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_eq!(status.readiness(), Readiness::Starting);
    assert!(!signal.is_cancelled());

    let cleanup = error.into_cleanup();
    assert_eq!(status.readiness(), Readiness::Draining);
    assert!(signal.is_cancelled());
    let report = cleanup.close(cleanup_budget()).await;
    assert!(report.is_success());
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn empty_supervisor_error_recovers_supervisor_for_registration_and_start() {
    let supervisor = Supervisor::new(budget());
    let status = supervisor.status();
    let Err(error) = supervisor.start_unapproved() else {
        panic!("empty supervisor cannot start unapproved");
    };
    assert_eq!(status.readiness(), Readiness::Starting);

    let mut supervisor = error.into_supervisor();
    supervisor
        .register("worker", |startup| async move {
            let running = startup.acknowledge_started();
            running.draining().await;
            Ok(running.stopped())
        })
        .unwrap();
    assert!(!supervisor.is_empty());
    let unapproved = supervisor.start_unapproved().unwrap();
    assert_eq!(status.readiness(), Readiness::Starting);
    let running = unapproved.approve_readiness();
    running.status().wait_ready().await.unwrap();
    running.shutdown_checked().await.unwrap();
}

#[tokio::test]
async fn process_capacity_only_supervisor_starts_unapproved_and_runs_finite_work() {
    let supervisor = Supervisor::with_process_capacity(budget(), ProcessCapacity::new(1).unwrap());
    assert!(!supervisor.is_empty());
    let process = supervisor.process_handle().unwrap();
    let unapproved = supervisor.start_unapproved().unwrap();
    assert_eq!(unapproved.status().readiness(), Readiness::Starting);
    let running = unapproved.approve_readiness();
    running.status().wait_ready().await.unwrap();

    let receipt = process
        .try_spawn("job", |_| async { Ok::<_, Fatal<std::io::Error>>(42_u8) })
        .unwrap();
    assert_eq!(receipt.wait().await.unwrap(), 42);
    running.shutdown_checked().await.unwrap();
}
