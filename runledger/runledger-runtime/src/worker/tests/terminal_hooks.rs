use runledger_core::jobs::JobDeadLetterOrigin;
use tracing::instrument::WithSubscriber;

use super::*;

#[derive(Clone, Copy)]
enum HookCase {
    Panic,
    Timeout,
    AbortParent,
}

struct TerminalHookHandler {
    case: HookCase,
    runs: AtomicUsize,
    calls: AtomicUsize,
    started: Notify,
    drops: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl JobHandler for TerminalHookHandler {
    fn job_type(&self) -> JobType<'static> {
        JobType::new("jobs.test.terminal_hook")
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Err(JobFailure::terminal(
            "job.test.terminal_failure",
            "terminal failure for hook isolation",
        ))
    }

    async fn on_dead_letter(
        &self,
        _context: JobContext,
        _payload: Value,
        _dead_letter: JobDeadLetterInfo,
    ) {
        let _drop_notify = DropNotify {
            drops: self.drops.clone(),
        };
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        match self.case {
            HookCase::Panic => panic!("panic from worker terminal failure hook"),
            HookCase::Timeout | HookCase::AbortParent => pending().await,
        }
    }
}

async fn assert_terminal_hook_isolated(label: &str, case: HookCase) {
    let (pool, database) = setup_ephemeral_pool(label, 8).await;
    record_postgres_server_version(&pool, label).await;

    let handler = Arc::new(TerminalHookHandler {
        case,
        runs: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        started: Notify::new(),
        drops: Arc::default(),
    });
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        handler.job_type(),
        1,
        json!({"kind": label}),
        "worker-terminal-hook",
    )
    .await;
    let mut registry = JobRegistry::new();
    registry
        .try_register_boxed(handler.clone())
        .expect("unique terminal hook");
    let job_task = tokio::spawn(process_claimed_job(
        pool.clone(),
        Arc::new(registry),
        claimed_job,
        30,
    ));

    // The worker persists the dead letter before starting its hook timeout.
    timeout(Duration::from_secs(10), handler.started.notified())
        .await
        .expect("dead-letter hook should start");
    match case {
        HookCase::AbortParent => {
            assert_eq!(handler.drops.load(Ordering::SeqCst), 0);
            job_task.abort();
            assert!(
                job_task
                    .await
                    .expect_err("parent must be aborted")
                    .is_cancelled()
            );
        }
        HookCase::Panic | HookCase::Timeout => {
            timeout(Duration::from_secs(2), job_task)
                .await
                .expect("terminal hook must not stall the worker")
                .expect("terminal hook must not unwind the worker");
        }
    }
    assert_eq!(handler.runs.load(Ordering::SeqCst), 1);
    assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
    assert_eq!(handler.drops.load(Ordering::SeqCst), 1);
    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_survives_terminal_failure_hook_panic() {
    assert_terminal_hook_isolated("jobs_worker_terminal_hook_panic", HookCase::Panic).await;
}

#[tokio::test]
async fn process_claimed_job_survives_terminal_failure_hook_timeout() {
    assert_terminal_hook_isolated("jobs_worker_terminal_hook_hang", HookCase::Timeout).await;
}

#[tokio::test]
async fn process_claimed_job_cancels_inflight_dead_letter_hook_when_parent_is_aborted() {
    assert_terminal_hook_isolated("jobs_worker_dead_letter_hook_cancel", HookCase::AbortParent)
        .await;
}

#[tokio::test]
async fn process_claimed_job_reports_attempt_exhaustion_to_dead_letter_hook() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_dead_letter_attempts", 8).await;

    let job_type = JobType::new("jobs.test.dead_letter_attempts");
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        1,
        json!({"kind":"dead-letter-attempts"}),
        "worker-dead-letter-attempts",
    )
    .await;

    let dead_letter = process_and_capture_dead_letter(&pool, job_type, claimed_job, || {
        Err(JobFailure::retryable(
            "job.test.retryable_exhausted",
            "retryable failure should exhaust attempts",
        )
        .retry_not_before_delay(Duration::ZERO))
    })
    .await;
    assert_eq!(dead_letter.reason, JobDeadLetterReason::AttemptsExhausted);
    assert_eq!(
        dead_letter.origin,
        JobDeadLetterOrigin::Worker,
        "worker-delivered dead letters must identify their origin by type"
    );
    assert_eq!(dead_letter.failure.kind, JobFailureKind::Retryable);
    assert_eq!(dead_letter.max_attempts, Some(1));

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn worker_dead_letter_hook_receives_latest_committed_checkpoint() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_dead_letter_checkpoint", 8).await;
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        JobType::new("jobs.test.dead_letter_latest_checkpoint"),
        3,
        json!({"kind": "dead-letter-checkpoint"}),
        "worker-dead-letter-checkpoint",
    )
    .await;
    assert!(claimed_job.checkpoint.is_none());

    let dead_letter_contexts = Arc::new(Mutex::new(Vec::new()));
    let mut registry = JobRegistry::new();
    registry.register(CheckpointingDeadLetterHandler {
        pool: pool.clone(),
        dead_letter_contexts: dead_letter_contexts.clone(),
    });

    process_claimed_job(pool.clone(), Arc::new(registry), claimed_job, 30).await;

    {
        let contexts = dead_letter_contexts
            .lock()
            .expect("dead-letter contexts lock should not be poisoned");
        assert_eq!(contexts.len(), 1);
        assert_eq!(
            contexts[0].checkpoint,
            Some(json!({"cursor": "persisted-during-handler"}))
        );
    }

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);
    assert_eq!(
        persisted.checkpoint,
        Some(json!({"cursor": "persisted-during-handler"}))
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_reports_non_retryable_failure_to_dead_letter_hook() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_dead_letter_non_retryable", 8).await;

    let job_type = JobType::new("jobs.test.dead_letter_non_retryable");
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"dead-letter-non-retryable"}),
        "worker-dead-letter-non-retryable",
    )
    .await;

    let dead_letter = process_and_capture_dead_letter(&pool, job_type, claimed_job, || {
        Err(JobFailure::terminal(
            "job.test.non_retryable",
            "terminal failure should remain non-retryable",
        )
        .retry_not_before_delay(Duration::ZERO))
    })
    .await;
    assert_eq!(
        dead_letter.reason,
        JobDeadLetterReason::FailureKindNonRetryable
    );
    assert_eq!(dead_letter.failure.kind, JobFailureKind::Terminal);
    assert_eq!(dead_letter.max_attempts, Some(3));

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_persists_handler_failure_with_reserved_lease_code() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_reserved_lease_code", 8).await;

    let job_type = JobType::new("jobs.test.reserved_lease_code");
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"reserved-lease-code"}),
        "worker-reserved-lease-code",
    )
    .await;

    let dead_letter = process_and_capture_dead_letter(&pool, job_type, claimed_job, || {
        Err(JobFailure::terminal(
            "job.lease_owner_mismatch",
            "handler failure should not be treated as internal lease loss",
        ))
    })
    .await;
    assert_eq!(
        dead_letter.reason,
        JobDeadLetterReason::FailureKindNonRetryable
    );
    assert_eq!(dead_letter.failure.kind, JobFailureKind::Terminal);
    assert_eq!(dead_letter.failure.code, "job.lease_owner_mismatch");

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);
    assert_eq!(
        persisted.last_error_code.as_deref(),
        Some("job.lease_owner_mismatch")
    );
    assert!(persisted.worker_id.is_none());
    assert!(persisted.lease_expires_at.is_none());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_catches_main_handler_panic() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_handler_panic", 8).await;
    record_postgres_server_version(&pool, "handler panic redaction").await;
    let expected_message = "Job handler panicked.";
    let secret = "handler-panic-secret";

    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        JobType::new("jobs.test.handler_panic"),
        3,
        json!({"kind":"handler-panic"}),
        "worker-handler-panic",
    )
    .await;

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(PanickingHandler { runs: runs.clone() });

    let logs = crate::test_logs::LogBuffer::default();
    let (shutdown, _) = crate::shutdown::ShutdownSignal::channel();
    let settlement = crate::settlement::TaskRegistry::supervised(shutdown.clone());
    shutdown.request();
    super::super::process_claimed_job_with_terminal_observers(
        pool.clone(),
        Arc::new(registry),
        claimed_job,
        30,
        JobLifecycleObservers::empty(),
        TerminalObserverTasks::with_registry(settlement.clone()),
    )
    .with_subscriber(logs.dispatch(tracing::Level::INFO))
    .await;
    settlement.wait().await;

    assert_eq!(runs.load(Ordering::SeqCst), 1);

    assert_handler_panic_records(&pool, job_id, expected_message, secret).await;

    let logs = logs.text();
    let dead_letter_log = logs
        .lines()
        .find(|line| line.contains("job dead lettered after handler failure"))
        .expect("dead-letter warning was captured");
    assert!(dead_letter_log.contains("WARN"));
    assert!(dead_letter_log.contains("failure_kind=Panicked"));
    assert!(dead_letter_log.contains("failure_code=\"job.handler_panic\""));
    assert!(dead_letter_log.contains(expected_message));
    assert!(!logs.contains(secret));

    let (callbacks, prior_interruptions) = settlement.callback_snapshot();
    assert_eq!(prior_interruptions, 0);
    assert!(
        matches!(callbacks.as_slice(), [crate::RuntimeCallbackFailure::Panicked { callback: "job_handler", message }]
        if message == expected_message)
    );

    teardown_ephemeral_pool(pool, database).await;
}

async fn assert_handler_panic_records(
    pool: &PgPool,
    job_id: uuid::Uuid,
    expected_message: &str,
    secret: &str,
) {
    let persisted = persisted_job(pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);
    assert_eq!(persisted.status_reason.as_deref(), Some("PANICKED"));
    assert_eq!(
        persisted.last_error_code.as_deref(),
        Some("job.handler_panic")
    );

    assert_eq!(
        persisted.last_error_message.as_deref(),
        Some(expected_message)
    );
    assert_eq!(
        persisted.max_attempts, 3,
        "panic is terminal even with attempts left"
    );

    let attempt = sqlx::query_as::<_, (String, String, String)>(
        "SELECT outcome::text, error_code, error_message
         FROM job_attempts
         WHERE job_id = $1
           AND run_number = 1
           AND attempt = 1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .expect("fetch attempt outcome");
    assert_eq!(
        attempt,
        (
            "PANICKED".into(),
            "job.handler_panic".into(),
            expected_message.into()
        )
    );

    let dead_letter = sqlx::query_as::<_, (String, String)>(
        "SELECT error_code, error_message FROM job_dead_letters WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .expect("fetch dead letter");
    assert_eq!(
        dead_letter,
        ("job.handler_panic".into(), expected_message.into())
    );

    let events = list_job_events(pool, None, job_id, 50, None)
        .await
        .expect("list job events");
    let failed = events
        .iter()
        .find(|event| event.event_type == runledger_core::jobs::JobEventType::Failed)
        .expect("failed event should exist");
    assert_eq!(failed.payload.get("kind"), Some(&json!("PANICKED")));
    assert_eq!(
        failed.payload.get("error_code"),
        Some(&json!("job.handler_panic"))
    );
    let dead_lettered = events
        .iter()
        .find(|event| event.event_type == runledger_core::jobs::JobEventType::DeadLettered)
        .expect("dead-lettered event should exist");
    assert_eq!(dead_lettered.payload.get("kind"), Some(&json!("PANICKED")));

    for event in &events {
        assert!(!event.payload.to_string().contains(secret));
    }
    assert_eq!(
        failed.payload.get("error_message"),
        Some(&json!(expected_message))
    );
    assert_eq!(
        dead_lettered.payload.get("error_code"),
        Some(&json!("job.handler_panic"))
    );
}

#[tokio::test]
async fn run_worker_loop_continues_processing_after_handler_panic() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_handler_panic_loop", 8).await;

    register_jobs(
        &pool,
        &[JobType::new("jobs.test.handler_panic"), PANIC_SUCCESSOR],
        1,
        30,
    )
    .await;

    let panic_job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            priority: Some(200),
            ..queued_job(
                JobType::new("jobs.test.handler_panic"),
                &json!({"kind":"loop-panic"}),
            )
        },
    )
    .await
    .expect("enqueue panic job");
    let success_job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            priority: Some(100),
            ..queued_job(PANIC_SUCCESSOR, &json!({"kind":"loop-success"}))
        },
    )
    .await
    .expect("enqueue success job");

    let panic_runs = Arc::new(AtomicUsize::new(0));
    let success_runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(PanickingHandler {
        runs: panic_runs.clone(),
    });
    registry.register(FixedHandler::success(PANIC_SUCCESSOR, success_runs.clone()));

    let config = worker_config("handler-panic-loop-worker");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker_task = tokio::spawn(run_worker_loop(pool.clone(), registry, config, shutdown_rx));

    let panic_job = wait_for_status(
        &pool,
        panic_job_id,
        JobStatus::DeadLettered,
        Duration::from_secs(5),
    )
    .await;
    let success_job = wait_for_status(
        &pool,
        success_job_id,
        JobStatus::Succeeded,
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(panic_job.status_reason.as_deref(), Some("PANICKED"));
    assert_eq!(
        panic_job.last_error_code.as_deref(),
        Some("job.handler_panic")
    );
    assert_eq!(success_job.last_error_code, None);
    assert_eq!(panic_runs.load(Ordering::SeqCst), 1);
    assert_eq!(success_runs.load(Ordering::SeqCst), 1);

    let _ = shutdown_tx.send(true);
    worker_task
        .await
        .expect("worker loop should shut down cleanly");

    teardown_ephemeral_pool(pool, database).await;
}
