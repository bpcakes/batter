mod cadence;
#[path = "../../tests/support/reaper.rs"]
mod fixtures;

use std::time::Duration;

use chrono::Utc;
use runledger_core::jobs::{
    JobCompletion, JobContext, JobDeadLetterInfo, JobDeadLetterReason, JobFailure, JobType,
    JobTypeName,
};
use runledger_postgres::jobs::test_support::{
    reaped_lease_record as postgres_reaped_lease_record, reaped_lease_record_with_checkpoint,
};
use runledger_postgres::jobs::{ReapedLeaseDisposition, ReapedLeaseRecord};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};

use crate::observer::{JobLeaseReapedEvent, JobLifecycleObserver, JobLifecycleObservers};
use crate::registry::{JobHandler, JobRegistry};
use crate::test_logs::{LogBuffer, SentinelPayload, capture_logs};

pub(super) use fixtures::{HOOK_JOB_TYPE, recording_registry};
use fixtures::{HookGate, controlled_registry, pending_observer};

use super::observers::ReapedObserverTasks;
use super::terminal_hooks::{
    TerminalHookFanoutResult, notify_handlers_of_terminal_lease_expirations,
    notify_handlers_of_terminal_lease_expirations_with_before_first_hook_admission,
};
use super::{ReaperNotificationFanoutResult, notify_reaped_lease_side_effects};

struct PanickingDeadLetterHandler(SentinelPayload);

#[async_trait::async_trait]
impl JobHandler for PanickingDeadLetterHandler {
    fn job_type(&self) -> JobType<'static> {
        JobType::new(HOOK_JOB_TYPE)
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        Ok(JobCompletion::success())
    }

    async fn on_dead_letter(
        &self,
        _context: JobContext,
        _payload: Value,
        _dead_letter: JobDeadLetterInfo,
    ) {
        self.0.raise();
    }
}

pub(super) fn panicking_registry(payload: SentinelPayload) -> JobRegistry {
    let mut registry = JobRegistry::new();
    registry.register(PanickingDeadLetterHandler(payload));
    registry
}

struct RecordingObserver(mpsc::UnboundedSender<JobLeaseReapedEvent>);

#[async_trait::async_trait]
impl JobLifecycleObserver for RecordingObserver {
    async fn on_job_lease_reaped(&self, event: JobLeaseReapedEvent) {
        self.0.send(event).expect("test receives every event");
    }
}

fn recording_observer() -> (
    JobLifecycleObservers,
    mpsc::UnboundedReceiver<JobLeaseReapedEvent>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        JobLifecycleObservers::from_observer(RecordingObserver(tx)),
        rx,
    )
}

async fn next_event(
    events: &mut mpsc::UnboundedReceiver<JobLeaseReapedEvent>,
) -> JobLeaseReapedEvent {
    timeout(Duration::from_millis(500), events.recv())
        .await
        .expect("timed out waiting for reaped event")
        .expect("observer stopped before delivery")
}

fn reaped_lease_record(job_type: &'static str) -> ReapedLeaseRecord {
    postgres_reaped_lease_record(
        Uuid::now_v7(),
        JobTypeName::from_static(job_type),
        None,
        1,
        1,
        3,
        Some("worker-reaped-observer".to_owned()),
        false,
        ReapedLeaseDisposition::ReleasedToPending,
    )
}

fn terminal_lease(kind: &str, checkpoint: Option<Value>) -> ReapedLeaseRecord {
    reaped_lease_record_with_checkpoint(
        Uuid::now_v7(),
        JobTypeName::from_static(HOOK_JOB_TYPE),
        None,
        1,
        1,
        1,
        checkpoint,
        Some("worker-reaped-terminal".to_owned()),
        false,
        ReapedLeaseDisposition::DeadLetteredTerminal {
            payload: json!({ "kind": kind }),
        },
    )
}

#[tokio::test]
async fn notify_observers_reports_reaped_retryable_lease() {
    let (observers, mut events) = recording_observer();
    let next_run_at = Utc::now();
    let mut tasks = ReapedObserverTasks::owned();

    let job = postgres_reaped_lease_record(
        Uuid::now_v7(),
        JobTypeName::from_static("jobs.test.reaper.observer"),
        None,
        1,
        2,
        3,
        Some("worker-lost-lease".to_owned()),
        true,
        ReapedLeaseDisposition::RetryScheduled {
            retry_delay_ms: 1_000,
            next_run_at,
        },
    );
    tasks.spawn_batch(&observers, &[job]);
    let reaped = next_event(&mut events).await;
    tasks.abort_for_shutdown().await;
    assert!(events.is_empty());
    assert_eq!(reaped.job.worker_id, "worker-lost-lease");
    assert_eq!(reaped.job.attempt, 2);
    assert_eq!(reaped.job.max_attempts, 3);
    assert_eq!(reaped.failure.code, "job.lease_expired");
    assert!(reaped.started_without_renewal_heartbeat);
    assert!(matches!(
        reaped.disposition,
        crate::observer::JobLeaseReapedDisposition::RetryScheduled { .. }
    ));
}

#[tokio::test]
async fn reaped_observer_task_owner_drops_newest_callback_at_cap() {
    let (observers, observer) = pending_observer();
    let jobs: Vec<_> = (0..2)
        .map(|_| reaped_lease_record("jobs.test.reaper.observer.cap"))
        .collect();
    let mut tasks = ReapedObserverTasks::owned_with_max_concurrency(1);

    tasks.spawn_batch(&observers, &jobs);
    timeout(Duration::from_millis(500), observer.wait_for_starts(1))
        .await
        .expect("first reaped observer callback should start");
    sleep(Duration::from_millis(25)).await;

    assert_eq!(observer.active(), 1);
    assert_eq!(tasks.in_flight_count(), 1);
    tasks.abort_for_shutdown().await;
    assert_eq!(observer.active(), 0);
}

#[tokio::test]
async fn reaped_observer_task_owner_reclaims_completed_capacity() {
    let (observers, mut events) = recording_observer();
    let jobs = [
        reaped_lease_record("jobs.test.reaper.observer.reclaim.first"),
        reaped_lease_record("jobs.test.reaper.observer.reclaim.second"),
    ];
    let mut tasks = ReapedObserverTasks::owned_with_max_concurrency(1);

    tasks.spawn_batch(&observers, &jobs[..1]);
    let first = next_event(&mut events).await;
    assert_eq!(first.job.job_id, jobs[0].job_id);
    timeout(Duration::from_millis(500), async {
        while tasks.in_flight_count() != 0 {
            tasks.drain_finished();
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("completed reaped observer task should be drained");

    tasks.spawn_batch(&observers, &jobs[1..]);
    let second = next_event(&mut events).await;
    tasks.abort_for_shutdown().await;
    assert_eq!(second.job.job_id, jobs[1].job_id);
    assert!(events.is_empty());
}

#[tokio::test]
async fn notify_observers_starts_multiple_reaped_callbacks_without_serial_timeout() {
    let (observers, observer) = pending_observer();
    let jobs: Vec<_> = (0..3)
        .map(|_| reaped_lease_record("jobs.test.reaper.concurrent.observer"))
        .collect();
    let mut tasks = ReapedObserverTasks::owned();

    tasks.spawn_batch(&observers, &jobs);
    timeout(Duration::from_millis(75), observer.wait_for_starts(3))
        .await
        .expect("reaped observer callbacks should not wait for serial observer timeouts to start");
    assert_eq!(observer.active(), 3);

    tasks.abort_for_shutdown().await;
    assert_eq!(observer.active(), 0);
}

#[tokio::test]
async fn notify_observers_shutdown_cancels_inflight_reaped_observer() {
    let (observers, observer) = pending_observer();
    let jobs: Vec<_> = (0..2)
        .map(|_| reaped_lease_record("jobs.test.reaper.cancel.observer"))
        .collect();
    let mut tasks = ReapedObserverTasks::owned();

    tasks.spawn_batch(&observers, &jobs);
    timeout(Duration::from_millis(500), observer.wait_for_starts(2))
        .await
        .expect("reaped observer callbacks should start");
    assert_eq!(observer.active(), 2);

    tasks.abort_for_shutdown().await;
    assert_eq!(
        observer.active(),
        0,
        "reaped observer callback must be cancelled before shutdown returns"
    );
}

#[tokio::test]
async fn reaper_side_effects_notify_terminal_hooks_before_slow_reaped_observers() {
    let (registry, hook) = controlled_registry();

    let (observers, observer) = pending_observer();
    let reaped_leases = [terminal_lease("reaper-side-effect-order", None)];
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let mut notification_task = tokio::spawn(async move {
        let mut reaped_observer_tasks = ReapedObserverTasks::owned();
        let result = notify_reaped_lease_side_effects(
            &registry,
            &observers,
            &mut reaped_observer_tasks,
            &reaped_leases,
            &mut shutdown_rx,
        )
        .await;
        (result, reaped_observer_tasks)
    });

    timeout(Duration::from_millis(500), hook.started.notified())
        .await
        .expect("terminal dead-letter hook should start before reaped observer fanout");
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        observer.starts(),
        0,
        "reaped observer callback should not start while terminal hook is still running"
    );

    hook.release();
    timeout(Duration::from_millis(500), observer.wait_for_starts(1))
        .await
        .expect("reaped observer fanout should start after terminal hook delivery");
    assert_eq!(hook.completions(), 1);

    let (result, mut reaped_observer_tasks) =
        timeout(Duration::from_secs(2), &mut notification_task)
            .await
            .expect("reaper notification fanout should finish after scheduling observers")
            .expect("notification task should not panic");
    assert_eq!(result, ReaperNotificationFanoutResult::Completed);
    reaped_observer_tasks.abort_for_shutdown().await;
}

#[tokio::test]
async fn notify_handlers_survives_terminal_hook_timeout() {
    let (registry, hook) = controlled_registry();

    let jobs = [terminal_lease("hook-timeout", None)];

    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let result = timeout(
        Duration::from_secs(2),
        notify_handlers_of_terminal_lease_expirations(&registry, &jobs, &mut shutdown_rx),
    )
    .await
    .expect("notification pass should return even when terminal hook hangs");

    assert_eq!(result, TerminalHookFanoutResult::Completed { started: 1 });
    assert_eq!(hook.starts(), 1);
    assert_eq!(hook.completions(), 0);
}

#[tokio::test]
async fn notify_handlers_survives_terminal_hook_panic() {
    let registry = panicking_registry(SentinelPayload::Static);

    let jobs = [terminal_lease("hook-panic", None)];

    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let result = timeout(
        Duration::from_secs(2),
        notify_handlers_of_terminal_lease_expirations(&registry, &jobs, &mut shutdown_rx),
    )
    .await
    .expect("notification pass should return when terminal hook panics");

    assert_eq!(result, TerminalHookFanoutResult::Completed { started: 1 });
}

const HOOK_COUNT: usize = 80;

fn hanging_batch(
    kind: &str,
) -> (
    JobRegistry,
    std::sync::Arc<HookGate>,
    Vec<ReapedLeaseRecord>,
) {
    let (registry, hook) = controlled_registry();
    let jobs = (0..HOOK_COUNT)
        .map(|_| terminal_lease(kind, None))
        .collect();
    (registry, hook, jobs)
}

fn assert_bounded_shutdown(result: TerminalHookFanoutResult, hook: &HookGate) {
    assert_eq!(
        result,
        TerminalHookFanoutResult::InterruptedByShutdown {
            started: 8,
            skipped: HOOK_COUNT - 8
        }
    );
    assert_eq!(
        hook.starts(),
        8,
        "shutdown must admit one hook concurrency window"
    );
}

#[tokio::test]
async fn notify_handlers_shutdown_bounds_hanging_terminal_hook_batch() {
    let (registry, hook, jobs) = hanging_batch("bounded-shutdown-hook-drain");
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    shutdown_tx
        .send(true)
        .expect("shutdown receiver should still be active");

    let result = timeout(
        Duration::from_millis(350),
        notify_handlers_of_terminal_lease_expirations(&registry, &jobs, &mut shutdown_rx),
    )
    .await
    .expect("shutdown hook fanout should not wait for every hanging hook timeout");

    assert_bounded_shutdown(result, &hook);
}

#[tokio::test]
async fn notify_handlers_shutdown_after_entry_before_first_admission_uses_bounded_window() {
    let (registry, hook, jobs) = hanging_batch("mid-fanout-shutdown-hook-drain");
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let result = timeout(
        Duration::from_millis(350),
        notify_handlers_of_terminal_lease_expirations_with_before_first_hook_admission(
            &registry,
            &jobs,
            &mut shutdown_rx,
            move || {
                shutdown_tx
                    .send(true)
                    .expect("shutdown receiver should still be active");
            },
        ),
    )
    .await
    .expect("shutdown hook fanout should not skip every committed hook");

    assert_bounded_shutdown(result, &hook);
}

#[tokio::test]
async fn reaper_side_effects_shutdown_after_committed_terminal_batch_delivers_hook() {
    let (registry, hook) = controlled_registry();
    let (observers, observer) = pending_observer();
    let mut reaped_observer_tasks = ReapedObserverTasks::owned();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    shutdown_tx
        .send(true)
        .expect("shutdown receiver should still be active");

    let reaped_leases = [terminal_lease("committed-batch-shutdown", None)];

    let mut notification_task = tokio::spawn(async move {
        notify_reaped_lease_side_effects(
            &registry,
            &observers,
            &mut reaped_observer_tasks,
            &reaped_leases,
            &mut shutdown_rx,
        )
        .await
    });

    timeout(Duration::from_millis(500), hook.started.notified())
        .await
        .expect("terminal hook should start even though shutdown is already requested");
    assert_eq!(hook.completions(), 0);
    assert!(
        timeout(Duration::from_millis(25), observer.wait_for_starts(1))
            .await
            .is_err(),
        "reaped observer should not start while shutdown is requested after terminal hook delivery"
    );

    hook.release();
    let result = timeout(Duration::from_secs(2), &mut notification_task)
        .await
        .expect("notification fanout should return after terminal hook drains")
        .expect("notification task should not panic");

    assert_eq!(
        result,
        ReaperNotificationFanoutResult::InterruptedByShutdown
    );
    assert_eq!(hook.completions(), 1);
    assert_eq!(observer.starts(), 0);
}

#[tokio::test]
async fn notify_handlers_delivers_terminal_hook_for_committed_batch() {
    let (registry, mut deliveries) = recording_registry();

    let checkpoint = json!({ "cursor": 900 });
    let jobs = [terminal_lease(
        "committed-terminal-hook",
        Some(checkpoint.clone()),
    )];

    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let result =
        notify_handlers_of_terminal_lease_expirations(&registry, &jobs, &mut shutdown_rx).await;

    assert_eq!(result, TerminalHookFanoutResult::Completed { started: 1 });
    assert_eq!(deliveries.len(), 1);
    let (context, _) = deliveries.try_recv().expect("one recorded delivery");
    assert_eq!(
        context.checkpoint,
        Some(checkpoint),
        "terminal hook must receive the checkpoint committed before lease expiry"
    );
}

#[tokio::test]
async fn reaper_side_effects_closed_shutdown_channel_does_not_start_reaped_observer() {
    let (observers, observer) = pending_observer();
    let registry = JobRegistry::new();
    let mut reaped_observer_tasks = ReapedObserverTasks::owned();
    let reaped_leases = vec![reaped_lease_record("jobs.test.reaper.closed.observer")];
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    drop(shutdown_tx);

    let result = notify_reaped_lease_side_effects(
        &registry,
        &observers,
        &mut reaped_observer_tasks,
        &reaped_leases,
        &mut shutdown_rx,
    )
    .await;

    assert_eq!(
        result,
        ReaperNotificationFanoutResult::InterruptedByShutdown
    );
    assert_eq!(reaped_observer_tasks.in_flight_count(), 0);
    assert_eq!(observer.starts(), 0);
    assert!(
        timeout(Duration::from_millis(50), observer.wait_for_starts(1))
            .await
            .is_err(),
        "reaped observer callback must not start after shutdown channel closes"
    );
}

#[tokio::test]
async fn notify_handlers_drains_controlled_terminal_hook() {
    let (registry, hook) = controlled_registry();

    let jobs = [terminal_lease("non-shutdown-watch-update", None)];

    let gate = hook.clone();
    tokio::spawn(async move {
        gate.started.notified().await;
        sleep(Duration::from_millis(20)).await;
        gate.release();
    });

    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let result =
        notify_handlers_of_terminal_lease_expirations(&registry, &jobs, &mut shutdown_rx).await;

    assert_eq!(result, TerminalHookFanoutResult::Completed { started: 1 });
    assert_eq!(hook.completions(), 1);
}

#[tokio::test]
async fn notify_handlers_reports_lease_expiration_dead_letter_reason() {
    let (registry, mut deliveries) = recording_registry();

    let jobs = [terminal_lease("lease-expired", None)];

    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let result =
        notify_handlers_of_terminal_lease_expirations(&registry, &jobs, &mut shutdown_rx).await;

    assert_eq!(result, TerminalHookFanoutResult::Completed { started: 1 });
    assert_eq!(deliveries.len(), 1);
    let (_, dead_letter) = deliveries.try_recv().expect("one recorded delivery");
    assert_eq!(dead_letter.reason, JobDeadLetterReason::LeaseExpired);
    assert_eq!(
        dead_letter.failure.kind,
        runledger_core::jobs::JobFailureKind::LeaseExpired
    );
    assert_eq!(dead_letter.max_attempts, Some(1));
}

#[tokio::test]
async fn a_dead_letter_without_a_handler_is_logged_with_its_job() {
    let job = terminal_lease("unregistered", None);
    let log = LogBuffer::default();
    let _capture = capture_logs(&log);
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let result = notify_handlers_of_terminal_lease_expirations(
        &JobRegistry::new(),
        std::slice::from_ref(&job),
        &mut shutdown_rx,
    )
    .await;

    assert_eq!(result, TerminalHookFanoutResult::Completed { started: 0 });
    let text = log.text();
    for field in [
        format!("job_id={}", job.job_id),
        format!("job_type={HOOK_JOB_TYPE}"),
        "run_number=1".to_owned(),
        "attempt=1".to_owned(),
    ] {
        assert!(text.contains(&field), "missing {field} in {text}");
    }
}
