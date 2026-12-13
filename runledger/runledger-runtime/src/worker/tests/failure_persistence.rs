use runledger_postgres::jobs::JobQueueRecord;

use super::*;

const OVERRIDE_JOB: JobType<'static> = JobType::new("jobs.test.retry_override");
const REFRESH_CODE: &str = "job.test.waiting_for_external_refresh";
const OVERRIDE_MS: i32 = 120_000;

struct FailureObservation {
    status: JobStatus,
    next_run_at: DateTime<Utc>,
    retry_event_delay_ms: Option<i64>,
    retry_event_requested_retry_at: Option<DateTime<Utc>>,
    retry_event_count: usize,
    failed_event_error_code: Option<String>,
    attempt_outcome: Option<String>,
    attempt_retry_delay_ms: Option<i32>,
    default_retry_delay_ms: i32,
    db_now_before: DateTime<Utc>,
    db_now_after: DateTime<Utc>,
}

impl FailureObservation {
    fn assert_retry(&self, delay_ms: i32) {
        assert_eq!(self.status, JobStatus::Pending);
        assert_eq!(self.retry_event_count, 1);
        assert_eq!(self.retry_event_delay_ms, Some(i64::from(delay_ms)));
        assert_eq!(self.attempt_retry_delay_ms, Some(delay_ms));
    }

    fn assert_default_retry(&self) {
        self.assert_retry(self.default_retry_delay_ms);
        assert_ne!(self.retry_event_delay_ms, Some(i64::from(OVERRIDE_MS)));
    }

    fn assert_override_schedule(&self) {
        self.assert_retry(OVERRIDE_MS);
        let delay = ChronoDuration::milliseconds(i64::from(OVERRIDE_MS));
        let lower_bound = self.db_now_before + delay;
        let upper_bound = self.db_now_after + delay + ChronoDuration::seconds(1);
        assert!(
            (lower_bound..=upper_bound).contains(&self.next_run_at),
            "expected next_run_at {} to be between {lower_bound} and {upper_bound}",
            self.next_run_at
        );
    }

    fn assert_dead_letter(&self, code: &str) {
        assert_eq!(self.status, JobStatus::DeadLettered);
        assert_eq!(self.failed_event_error_code.as_deref(), Some(code));
        assert_eq!(self.retry_event_count, 0);
        assert_eq!(self.retry_event_delay_ms, None);
        assert_eq!(self.retry_event_requested_retry_at, None);
        assert_eq!(self.attempt_retry_delay_ms, None);
    }
}

async fn persist_failure(
    database_name: &str,
    job_type: JobType<'static>,
    override_for: Option<JobType<'static>>,
    failure: impl FnOnce(DateTime<Utc>) -> JobFailure,
) -> FailureObservation {
    let (pool, database) = setup_ephemeral_pool(database_name, 8).await;
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"retry-delay-override"}),
        "worker-retry-delay-override",
    )
    .await;

    let default_retry_delay_ms = compute_retry_delay_ms(claimed_job.attempt, claimed_job.id);
    let db_now_before = database_now(&pool).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler {
        job_type,
        outcome: Err(failure(db_now_before)),
        runs: runs.clone(),
    });
    if let Some(registered) = override_for {
        registry.register_retry_delay_override(registered, REFRESH_CODE, OVERRIDE_MS);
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

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let observation = FailureObservation {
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
    };

    teardown_ephemeral_pool(pool, database).await;
    observation
}

fn waiting_for_refresh() -> JobFailure {
    JobFailure::retryable(REFRESH_CODE, "waiting for external refresh")
}

async fn observe_override(
    database_name: &str,
    failure: impl FnOnce(DateTime<Utc>) -> JobFailure,
) -> FailureObservation {
    persist_failure(database_name, OVERRIDE_JOB, Some(OVERRIDE_JOB), failure).await
}

#[tokio::test]
async fn worker_persists_timeout_and_lease_expired_as_distinct_attempt_outcomes() {
    for (failure, expected_outcome) in [
        (JobFailure::timeout("test.timeout", "timed out"), "TIMEOUT"),
        (
            JobFailure::lease_expired("test.lease_expired", "handler reported lease expiry"),
            "LEASE_EXPIRED",
        ),
    ] {
        let observation = persist_failure(
            "worker_attempt_kind",
            JobType::new("jobs.test.attempt_kind"),
            None,
            |_| failure,
        )
        .await;

        assert_eq!(
            observation.attempt_outcome.as_deref(),
            Some(expected_outcome)
        );
        assert_eq!(observation.status, JobStatus::Pending);
        assert_eq!(observation.retry_event_count, 1);
    }
}

#[tokio::test]
async fn worker_dead_letters_an_oversized_handler_retry_delay_with_attempts_remaining() {
    let observation = persist_failure(
        "worker_oversized_delay",
        JobType::new("jobs.test.oversized_delay"),
        None,
        |_| {
            JobFailure::retryable("test.retry_later", "provider requested a retry")
                .retry_not_before_delay(Duration::from_millis(i32::MAX as u64 + 1))
        },
    )
    .await;

    observation.assert_dead_letter("job.invalid_retry_timing");
    assert_eq!(observation.attempt_outcome.as_deref(), Some("TERMINAL"));
}

#[tokio::test]
async fn process_claimed_job_uses_registered_retry_delay_override() {
    let observation =
        observe_override("jobs_worker_retry_override", |_| waiting_for_refresh()).await;
    observation.assert_override_schedule();
}

#[tokio::test]
async fn process_claimed_job_handler_retry_after_cannot_shorten_registered_override() {
    let observation = observe_override("jobs_worker_handler_retry_after", |_| {
        waiting_for_refresh().retry_not_before_delay(Duration::from_secs(45))
    })
    .await;

    observation.assert_override_schedule();
    assert!(observation.retry_event_requested_retry_at.is_some());
}

#[tokio::test]
async fn process_claimed_job_handler_not_before_sets_effective_schedule_beyond_override() {
    let observation = observe_override("jobs_worker_handler_retry_at", |now| {
        waiting_for_refresh().retry_not_before(now + ChronoDuration::minutes(5))
    })
    .await;

    observation.assert_retry(OVERRIDE_MS);
    let requested_retry_at = observation.db_now_before + ChronoDuration::minutes(5);
    assert_eq!(
        observation.retry_event_requested_retry_at,
        Some(requested_retry_at)
    );
    assert_eq!(observation.next_run_at, requested_retry_at);
}

#[tokio::test]
async fn process_claimed_job_zero_handler_retry_bound_falls_back_to_override() {
    let observation = observe_override("jobs_worker_invalid_handler_retry_timing", |_| {
        waiting_for_refresh().retry_not_before_delay(Duration::ZERO)
    })
    .await;

    observation.assert_retry(OVERRIDE_MS);
    assert_eq!(observation.retry_event_requested_retry_at, None);
    assert_eq!(
        observation.failed_event_error_code.as_deref(),
        Some(REFRESH_CODE)
    );
}

#[tokio::test]
async fn process_claimed_job_does_not_apply_override_to_other_job_type() {
    let observation = persist_failure(
        "jobs_worker_retry_override_type",
        JobType::new("jobs.test.retry_override.other"),
        Some(OVERRIDE_JOB),
        |_| waiting_for_refresh(),
    )
    .await;

    observation.assert_default_retry();
}

#[tokio::test]
async fn process_claimed_job_does_not_apply_override_to_other_failure_code() {
    let observation = observe_override("jobs_worker_retry_override_code", |_| {
        JobFailure::retryable(
            "job.test.other_waiting_reason",
            "waiting for a different reason",
        )
    })
    .await;

    observation.assert_default_retry();
}

#[tokio::test]
async fn process_claimed_job_ignores_retry_delay_override_for_terminal_failure() {
    let observation = observe_override("jobs_worker_retry_override_terminal", |_| {
        JobFailure::terminal(REFRESH_CODE, "terminal failure with matching code")
            .retry_not_before_delay(Duration::ZERO)
    })
    .await;

    observation.assert_dead_letter(REFRESH_CODE);
}

async fn observe_failure_event<H: JobHandler + 'static>(
    pool: &PgPool,
    job: JobQueueRecord,
    handler: impl FnOnce(Arc<AtomicUsize>) -> H,
) -> (JobQueueRecord, JobFailedEvent) {
    let job_id = job.id;
    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(handler(runs.clone()));
    let observer = RecordingObserver::default();
    process_claimed_job_with_observer(
        pool.clone(),
        Arc::new(registry),
        job,
        30,
        observer.lifecycle_observers(),
    )
    .await;
    wait_for_observer_count(|| observer.failed().len(), 1, Duration::from_millis(500)).await;
    wait_for_observer_count(|| observer.running().len(), 1, Duration::from_millis(500)).await;

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(observer.running().len(), 1);
    let [failed] = observer.failed().try_into().expect("one failure per job");
    assert_eq!(failed.job.job_id, job_id);
    assert!(observer.succeeded().is_empty());
    assert!(observer.persist_failed().is_empty());
    assert!(observer.lease_lost().is_empty());
    (persisted_job(pool, job_id).await, failed)
}

#[tokio::test]
async fn process_claimed_job_observer_reports_retryable_failure_after_commit() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_observer_retry_failure", 8).await;
    let job_type = JobType::new("jobs.test.observer.retry_failure");
    let (_, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"observer-retry-failure"}),
        "worker-observer-retry-failure",
    )
    .await;
    let (persisted, failed) = observe_failure_event(&pool, claimed_job, |runs| FixedHandler {
        job_type,
        outcome: Err(JobFailure::retryable("job.test.retry", "retryable failure")),
        runs,
    })
    .await;

    assert_eq!(persisted.status, JobStatus::Pending);
    assert_eq!(failed.failure.kind, JobFailureKind::Retryable);
    assert_eq!(failed.failure.code, "job.test.retry");
    assert!(matches!(
        failed.disposition,
        JobFailureDisposition::RetryScheduled { .. }
    ));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_observer_reports_absolute_retry_time_after_commit() {
    let (pool, database) =
        setup_ephemeral_pool("jobs_worker_observer_absolute_retry_failure", 8).await;
    let job_type = JobType::new("jobs.test.observer.absolute_retry_failure");
    let (_, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"observer-absolute-retry-failure"}),
        "worker-observer-absolute-retry-failure",
    )
    .await;
    let requested_retry_at = database_now(&pool).await + ChronoDuration::minutes(5);
    let (persisted, failed) = observe_failure_event(&pool, claimed_job, |runs| FixedHandler {
        job_type,
        outcome: Err(JobFailure::retryable(
            "job.test.provider_rate_limited",
            "provider supplied an absolute reset time",
        )
        .retry_not_before(requested_retry_at)),
        runs,
    })
    .await;

    assert_eq!(persisted.status, JobStatus::Pending);
    assert_eq!(persisted.next_run_at, requested_retry_at);
    assert_eq!(failed.failure.kind, JobFailureKind::Retryable);
    assert_eq!(failed.failure.code, "job.test.provider_rate_limited");
    assert_eq!(
        failed.disposition,
        JobFailureDisposition::RetryScheduledAt {
            requested_retry_at,
            next_run_at: requested_retry_at,
        }
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_observer_reports_dead_letter_failure_from_completion_outcome() {
    let (pool, database) =
        setup_ephemeral_pool("jobs_worker_observer_dead_letter_failure", 8).await;
    let job_type = JobType::new("jobs.test.observer.dead_letter_failure");
    let (_, mut claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        1,
        json!({"kind":"observer-dead-letter-failure"}),
        "worker-observer-dead-letter-failure",
    )
    .await;
    claimed_job.max_attempts = 99;

    let (persisted, failed) = observe_failure_event(&pool, claimed_job, |runs| FixedHandler {
        job_type,
        outcome: Err(JobFailure::retryable(
            "job.test.retryable_exhausted",
            "retryable failure should exhaust attempts",
        )
        .retry_not_before_delay(Duration::ZERO)),
        runs,
    })
    .await;

    assert_eq!(persisted.status, JobStatus::DeadLettered);
    assert_eq!(failed.job.max_attempts, 1);
    assert_eq!(failed.failure.kind, JobFailureKind::Retryable);
    assert_eq!(failed.failure.code, "job.test.retryable_exhausted");
    assert_eq!(
        failed.disposition,
        JobFailureDisposition::DeadLettered {
            reason: JobDeadLetterReason::AttemptsExhausted,
        }
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_observer_reports_timeout_failure_after_commit() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_observer_timeout_failure", 8).await;
    let job_type = JobType::new("jobs.test.observer.timeout");
    register_jobs(&pool, &[job_type], 3, 1).await;

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            timeout_seconds: Some(1),
            ..queued_job(job_type, &json!({"kind":"observer-timeout"}))
        },
    )
    .await
    .expect("enqueue job");
    let claimed_job = claim_one_job(&pool, "worker-observer-timeout").await;
    assert_eq!(claimed_job.id, job_id);
    let (persisted, failed) = observe_failure_event(&pool, claimed_job, |runs| HangingHandler {
        job_type_name: "jobs.test.observer.timeout",
        runs,
    })
    .await;

    assert_eq!(persisted.status, JobStatus::Pending);
    assert_eq!(failed.failure.kind, JobFailureKind::Timeout);
    assert_eq!(failed.failure.code, "job.timeout_exceeded");
    assert!(matches!(
        failed.disposition,
        JobFailureDisposition::RetryScheduled { .. }
    ));

    teardown_ephemeral_pool(pool, database).await;
}
