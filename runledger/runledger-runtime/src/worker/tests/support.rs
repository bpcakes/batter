use super::*;

pub(super) async fn enqueue_and_claim_job(
    pool: &PgPool,
    job_type: JobType<'static>,
    max_attempts: i32,
    payload: Value,
    worker_id: &str,
) -> (uuid::Uuid, runledger_postgres::jobs::JobQueueRecord) {
    enqueue_and_claim_job_with_lease_ttl(pool, job_type, max_attempts, payload, worker_id, 30).await
}

pub(super) async fn enqueue_and_claim_job_with_lease_ttl(
    pool: &PgPool,
    job_type: JobType<'static>,
    max_attempts: i32,
    payload: Value,
    worker_id: &str,
    lease_ttl_seconds: i32,
) -> (uuid::Uuid, runledger_postgres::jobs::JobQueueRecord) {
    register_jobs(pool, &[job_type], max_attempts, 30).await;

    let job_id = enqueue_job(pool, &queued_job(job_type, &payload))
        .await
        .expect("enqueue job");

    let claimed = claim_with_lease_ttl(pool, worker_id, lease_ttl_seconds).await;
    assert_eq!(claimed.id, job_id);
    (job_id, claimed)
}

pub(super) async fn claim_with_lease_ttl(
    pool: &PgPool,
    worker_id: &str,
    lease_ttl_seconds: i32,
) -> runledger_postgres::jobs::JobQueueRecord {
    claim_prestart_jobs(pool, worker_id, lease_ttl_seconds, 1)
        .await
        .expect("claim jobs with requested lease TTL")
        .pop()
        .expect("expected one claimed job")
}

pub(super) async fn connect_closed_pool(database_url: &str) -> PgPool {
    let worker_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(database_url)
        .await
        .expect("connect worker pool");
    worker_pool.close().await;
    worker_pool
}

pub(super) async fn expire_job_lease(pool: &PgPool, job_id: uuid::Uuid) {
    sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = now() - interval '10 seconds'
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .expect("expire leased job");
}

pub(super) async fn wait_for_blocked_heartbeats(pool: &PgPool, expected: usize) {
    let mut last_start = None;
    let mut observed = 0;
    for _ in 0..100 {
        let started = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT query_start FROM pg_stat_activity
             WHERE datname = current_database()
               AND pid <> pg_backend_pid()
               AND wait_event_type = 'Lock'
               AND query LIKE '%UPDATE job_queue%'
               AND query LIKE '%make_interval%'
               AND query NOT LIKE '%pg_stat_activity%'",
        )
        .fetch_optional(pool)
        .await
        .expect("query waiting heartbeat activity");

        // A retry on the same connection has a new query_start but keeps the same PID.
        if started.is_some() && started != last_start {
            last_start = started;
            observed += 1;
            if observed == expected {
                return;
            }
        }
        sleep(Duration::from_millis(50)).await;
    }

    panic!("observed {observed} of {expected} expected heartbeat waits on the job-row lock");
}

pub(super) async fn wait_for_status(
    pool: &PgPool,
    job_id: uuid::Uuid,
    expected: JobStatus,
    timeout_after: Duration,
) -> runledger_postgres::jobs::JobQueueRecord {
    let deadline = Instant::now() + timeout_after;

    loop {
        let job = persisted_job(pool, job_id).await;
        if job.status == expected {
            return job;
        }

        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected:?}; last observed status was {:?}",
            job.status
        );
        sleep(Duration::from_millis(25)).await;
    }
}

pub(super) async fn wait_for_counter_at_least(
    counter: &AtomicUsize,
    expected: usize,
    timeout_after: Duration,
) -> bool {
    let deadline = Instant::now() + timeout_after;

    loop {
        if counter.load(Ordering::SeqCst) >= expected {
            return true;
        }

        if Instant::now() >= deadline {
            return false;
        }

        sleep(Duration::from_millis(10)).await;
    }
}

pub(super) async fn wait_for_observer_count(
    mut count_events: impl FnMut() -> usize,
    expected: usize,
    timeout_after: Duration,
) {
    let deadline = Instant::now() + timeout_after;

    loop {
        let observed = count_events();
        if observed >= expected {
            return;
        }

        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected} observer event(s); last observed count was {observed}"
        );
        sleep(Duration::from_millis(10)).await;
    }
}

pub(super) fn query_error_code(error: &runledger_postgres::Error) -> Option<&str> {
    match error {
        runledger_postgres::Error::QueryError(query_error) => Some(query_error.code()),
        _ => None,
    }
}

struct RecordingDeadLetterHandler {
    job_type: JobType<'static>,
    complete: fn() -> Result<JobCompletion, JobFailure>,
    runs: Arc<AtomicUsize>,
    dead_letters: Arc<Mutex<Vec<JobDeadLetterInfo>>>,
}

#[async_trait::async_trait]
impl JobHandler for RecordingDeadLetterHandler {
    fn job_type(&self) -> JobType<'static> {
        self.job_type
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        (self.complete)()
    }

    async fn on_dead_letter(
        &self,
        _context: JobContext,
        _payload: Value,
        dead_letter: JobDeadLetterInfo,
    ) {
        self.dead_letters
            .lock()
            .expect("dead-letter list lock should not be poisoned")
            .push(dead_letter);
    }
}

pub(super) async fn process_and_capture_dead_letter(
    pool: &PgPool,
    job_type: JobType<'static>,
    claimed_job: runledger_postgres::jobs::JobQueueRecord,
    complete: fn() -> Result<JobCompletion, JobFailure>,
) -> JobDeadLetterInfo {
    let runs = Arc::new(AtomicUsize::new(0));
    let dead_letters = Arc::new(Mutex::new(Vec::new()));
    let mut registry = JobRegistry::new();
    registry.register(RecordingDeadLetterHandler {
        job_type,
        complete,
        runs: runs.clone(),
        dead_letters: dead_letters.clone(),
    });
    process_claimed_job(pool.clone(), Arc::new(registry), claimed_job, 30).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let mut letters = dead_letters.lock().expect("dead-letter list lock");
    assert_eq!(letters.len(), 1);
    letters.pop().expect("one dead letter")
}

pub(super) async fn database_now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar::<_, DateTime<Utc>>("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await
        .expect("fetch database now")
}

pub(super) async fn observe_retry_delay_override_failure<F>(
    database_name: &str,
    handler_job_type: &'static str,
    failure: F,
    max_attempts: i32,
    override_registration: Option<(JobType<'static>, &'static str, i32)>,
) -> RetryDelayOverrideObservation
where
    F: FnOnce(DateTime<Utc>) -> JobFailure,
{
    let (pool, database) = setup_ephemeral_pool(database_name, 8).await;
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        JobType::new(handler_job_type),
        max_attempts,
        json!({"kind":"retry-delay-override"}),
        "worker-retry-delay-override",
    )
    .await;

    let default_retry_delay_ms = compute_retry_delay_ms(claimed_job.attempt, claimed_job.id);
    let db_now_before = database_now(&pool).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler {
        job_type: JobType::new(handler_job_type),
        outcome: Err(failure(db_now_before)),
        runs: runs.clone(),
    });
    if let Some((job_type, failure_code, retry_delay_ms)) = override_registration {
        registry.register_retry_delay_override(job_type, failure_code, retry_delay_ms);
    }

    process_claimed_job(pool.clone(), Arc::new(registry), claimed_job, 30).await;
    let db_now_after = database_now(&pool).await;

    let persisted = persisted_job(&pool, job_id).await;
    let events = list_job_events(&pool, None, job_id, 50, None)
        .await
        .expect("list job events");
    let retry_events = events
        .iter()
        .filter(|event| event.event_type == JobEventType::RetryScheduled)
        .collect::<Vec<_>>();
    let retry_event_delay_ms = retry_events
        .first()
        .and_then(|event| event.payload.get("retry_delay_ms"))
        .and_then(Value::as_i64);
    let retry_event_requested_retry_at = retry_events
        .first()
        .and_then(|event| event.payload.get("requested_retry_not_before"))
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<DateTime<Utc>>().ok());
    let failed_event_error_code = events
        .iter()
        .find(|event| event.event_type == JobEventType::Failed)
        .and_then(|event| event.payload.get("error_code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let (attempt_outcome, attempt_retry_delay_ms): (Option<String>, Option<i32>) = sqlx::query_as(
        "SELECT outcome::text, retry_delay_ms
         FROM job_attempts
         WHERE job_id = $1
           AND run_number = 1
           AND attempt = 1",
    )
    .bind(job_id)
    .fetch_one(&pool)
    .await
    .expect("fetch attempt outcome and retry delay");

    let observation = RetryDelayOverrideObservation {
        status: persisted.status,
        next_run_at: persisted.next_run_at,
        retry_event_delay_ms,
        retry_event_requested_retry_at,
        retry_event_count: retry_events.len(),
        failed_event_error_code,
        attempt_outcome,
        attempt_retry_delay_ms,
        default_retry_delay_ms,
        db_now_before,
        db_now_after,
        runs: runs.load(Ordering::SeqCst),
    };

    teardown_ephemeral_pool(pool, database).await;
    observation
}

pub(super) fn success_event(job: ObservedJob, duration: Duration) -> TerminalJobObserverEvent {
    TerminalJobObserverEvent::Succeeded(JobSucceededEvent {
        job,
        duration,
        progress_done: None,
        progress_total: None,
    })
}

pub(super) async fn notify_success(
    running: &mut JobRunningNotification,
    tasks: &TerminalObserverTasks,
    observers: JobLifecycleObservers,
    job: ObservedJob,
) {
    running
        .spawn_terminal_observer(
            tasks,
            observers,
            success_event(job, Duration::from_millis(1)),
        )
        .await;
}

pub(super) async fn occupy_terminal_slots(
    tasks: &TerminalObserverTasks,
    count: usize,
) -> watch::Sender<bool> {
    let started = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = watch::channel(false);
    let job = observer_task_test_job();
    for _ in 0..count {
        let started = started.clone();
        let mut release_rx = release_rx.clone();
        let admitted = tasks
            .spawn_terminal(
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let _ = release_rx.wait_for(|released| *released).await;
                },
                &job,
            )
            .await;
        assert!(admitted, "terminal observer should be admitted");
    }
    assert!(
        wait_for_counter_at_least(&started, count, Duration::from_millis(500)).await,
        "terminal observers should start"
    );
    assert_eq!(tasks.in_flight_count().await, count);
    release_tx
}
