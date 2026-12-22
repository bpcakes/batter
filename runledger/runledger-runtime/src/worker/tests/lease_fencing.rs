use super::*;

#[tokio::test]
async fn expired_lease_rejects_worker_lifecycle_updates() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_expired_lifecycle", 8).await;
    let job_type = JobType::new("jobs.test.expired_lifecycle");

    let (heartbeat_job_id, heartbeat_claim) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"expired-heartbeat"}),
        "worker-expired-heartbeat",
    )
    .await;
    expire_job_lease(&pool, heartbeat_job_id).await;
    let heartbeat_error = heartbeat_job(
        &pool,
        heartbeat_claim.id,
        heartbeat_claim.run_number,
        heartbeat_claim.attempt,
        heartbeat_claim
            .worker_id
            .as_deref()
            .expect("claimed job has worker id"),
        30,
    )
    .await
    .expect_err("expired lease heartbeat should fail");
    assert_eq!(
        query_error_code(&heartbeat_error),
        Some("job.lease_owner_mismatch")
    );

    let (progress_job_id, progress_claim) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"expired-progress"}),
        "worker-expired-progress",
    )
    .await;
    expire_job_lease(&pool, progress_job_id).await;
    let progress_error = mark_job_running(
        &pool,
        progress_claim.id,
        progress_claim.run_number,
        progress_claim.attempt,
        progress_claim
            .worker_id
            .as_deref()
            .expect("claimed job has worker id"),
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        },
    )
    .await
    .expect_err("expired lease progress update should fail");
    assert_eq!(
        query_error_code(&progress_error),
        Some("job.lease_owner_mismatch")
    );

    let (success_job_id, success_claim) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"expired-success"}),
        "worker-expired-success",
    )
    .await;
    expire_job_lease(&pool, success_job_id).await;
    let success_error = complete_job_success(
        &pool,
        success_claim.id,
        success_claim.run_number,
        success_claim.attempt,
        success_claim
            .worker_id
            .as_deref()
            .expect("claimed job has worker id"),
        None,
    )
    .await
    .expect_err("expired lease success completion should fail");
    assert_eq!(
        query_error_code(&success_error),
        Some("job.lease_owner_mismatch")
    );

    let (failure_job_id, failure_claim) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"expired-failure"}),
        "worker-expired-failure",
    )
    .await;
    expire_job_lease(&pool, failure_job_id).await;
    let failure_error = complete_job_failure_with_outcome_for_lease(
        &pool,
        JobLeaseIdentity::new(
            failure_claim.id,
            failure_claim.run_number,
            failure_claim.attempt,
            failure_claim
                .worker_id
                .as_deref()
                .expect("claimed job has worker id"),
        ),
        &JobFailureUpdate {
            kind: JobFailureUpdateKind::Retryable(
                JobFailureRetry::new(
                    1_000,
                    Some(JobRetryTiming::After(Duration::from_millis(1_000))),
                )
                .expect("valid policy delay"),
            ),
            code: "job.test.expired_failure",
            message: "expired failure should not persist",
        },
    )
    .await
    .expect_err("expired lease failure completion should fail");
    assert_eq!(
        query_error_code(&failure_error),
        Some("job.lease_owner_mismatch")
    );

    for job_id in [
        heartbeat_job_id,
        progress_job_id,
        success_job_id,
        failure_job_id,
    ] {
        let job = persisted_job(&pool, job_id).await;
        assert_eq!(job.status, JobStatus::Leased);
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn heartbeat_rejects_lease_that_expires_while_waiting_for_job_lock() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_heartbeat_clock_expiry", 8).await;
    let job_type = JobType::new("jobs.test.heartbeat_clock_expiry");
    let (job_id, claim) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"heartbeat-clock-expiry"}),
        "worker-heartbeat-clock-expiry",
    )
    .await;
    let worker_id = claim.worker_id.clone().expect("claimed job has worker id");

    sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = clock_timestamp() + interval '1 second'
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(&pool)
    .await
    .expect("shorten lease before blocking heartbeat");

    let mut lock_tx = pool.begin().await.expect("begin job lock transaction");
    sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(job_id)
        .execute(&mut *lock_tx)
        .await
        .expect("hold job row lock");

    let heartbeat_pool = pool.clone();
    let mut heartbeat_task = tokio::spawn(async move {
        heartbeat_job(
            &heartbeat_pool,
            claim.id,
            claim.run_number,
            claim.attempt,
            &worker_id,
            30,
        )
        .await
    });

    wait_for_blocked_heartbeats(&pool, 1).await;
    sleep(Duration::from_millis(1_200)).await;
    lock_tx.rollback().await.expect("release job row lock");

    let error = await_spawned_task(
        &mut heartbeat_task,
        Duration::from_secs(5),
        "heartbeat should finish after row lock release",
        "heartbeat task should not panic",
    )
    .await
    .expect_err("heartbeat should reject lease expired during lock wait");
    assert_eq!(query_error_code(&error), Some("job.lease_owner_mismatch"));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn successful_completion_persists_completion_update() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_success_completion_update", 8).await;
    let job_type = JobType::new("jobs.test.success_completion_update");
    let (job_id, claim) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"success-completion-update"}),
        "worker-success-completion-update",
    )
    .await;

    let checkpoint = json!({"cursor": "next"});
    let output = json!({"result_id": "result_123"});
    complete_job_success(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt,
        claim
            .worker_id
            .as_deref()
            .expect("claimed job has worker id"),
        Some(&JobCompletionUpdate {
            progress_done: Some(2),
            progress_total: Some(3),
            checkpoint: Some(&checkpoint),
            output: Some(&output),
        }),
    )
    .await
    .expect("success completion should persist completion update");

    let job = persisted_job(&pool, job_id).await;
    assert_eq!(job.status, JobStatus::Succeeded);
    assert_eq!(job.stage, runledger_core::jobs::JobStage::Completed);
    assert_eq!(job.progress_done, Some(2));
    assert_eq!(job.progress_total, Some(3));
    assert_eq!(job.checkpoint, Some(checkpoint));
    assert_eq!(job.output, Some(output));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn standalone_success_completion_allows_non_read_committed_session() {
    // The session-level isolation setting must apply to the same connection
    // complete_job_success borrows from the pool.
    let (pool, database) = setup_ephemeral_pool("jobs_worker_success_repeatable_read", 1).await;
    let job_type = JobType::new("jobs.test.success_repeatable_read");
    let (job_id, claim) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"standalone-repeatable-read-success"}),
        "worker-standalone-repeatable-read",
    )
    .await;
    let worker_id = claim.worker_id.clone().expect("claimed job has worker id");

    sqlx::query("SET default_transaction_isolation = 'repeatable read'")
        .execute(&pool)
        .await
        .expect("set default isolation to repeatable read");
    let result = complete_job_success(
        &pool,
        claim.id,
        claim.run_number,
        claim.attempt,
        &worker_id,
        None,
    )
    .await;
    sqlx::query("SET default_transaction_isolation = 'read committed'")
        .execute(&pool)
        .await
        .expect("reset default isolation to read committed");
    result.expect("standalone job completion does not require workflow isolation");

    let job = persisted_job(&pool, job_id).await;
    assert_eq!(job.status, JobStatus::Succeeded);

    teardown_ephemeral_pool(pool, database).await;
}

async fn persist_partial_progress(pool: &PgPool, job: &runledger_postgres::jobs::JobQueueRecord) {
    update_job_ordinary_progress(
        pool,
        job.id,
        job.run_number,
        job.attempt,
        job.worker_id.as_deref().expect("claimed job has worker id"),
        &JobOrdinaryProgressUpdate {
            progress_done: Some(5),
            progress_total: Some(10),
            checkpoint: None,
        },
    )
    .await
    .expect("persist prior progress");
}

async fn assert_terminal_without_replay(
    pool: &PgPool,
    job_id: uuid::Uuid,
    dead_letter: &JobDeadLetterInfo,
    error_code: &str,
    replay_worker: &str,
) {
    assert_eq!(
        dead_letter.reason,
        JobDeadLetterReason::FailureKindNonRetryable
    );
    assert_eq!(dead_letter.failure.kind, JobFailureKind::Terminal);
    assert_eq!(dead_letter.failure.code, error_code);
    assert_eq!(dead_letter.max_attempts, Some(3));

    let persisted = persisted_job(pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);
    assert_eq!(persisted.status_reason.as_deref(), Some("TERMINAL"));
    assert_eq!(persisted.last_error_code.as_deref(), Some(error_code));
    assert!(persisted.worker_id.is_none());
    assert!(persisted.lease_expires_at.is_none());

    let events = list_job_events(pool, None, job_id, 50, None)
        .await
        .expect("list job events");
    assert!(
        events.iter().all(|event| !matches!(
            event.event_type,
            JobEventType::Requeued | JobEventType::RetryScheduled | JobEventType::Succeeded
        )),
        "{error_code} must not continue, retry, or succeed"
    );
    let failed = events
        .iter()
        .find(|event| event.event_type == JobEventType::Failed)
        .expect("failed event should exist");
    assert_eq!(failed.payload.get("kind"), Some(&json!("TERMINAL")));
    assert_eq!(failed.payload.get("error_code"), Some(&json!(error_code)));

    reap_expired_leases(pool, 10, 1_000)
        .await
        .expect("reap expired leases");
    let replay_claims = claim_prestart_jobs(pool, replay_worker, 30, 1)
        .await
        .expect("look for replayed jobs");
    assert!(replay_claims.is_empty());
}

fn invalid_progress(
    completion: JobCompletion,
    done: i64,
    total: i64,
    path: &str,
) -> Result<JobCompletion, JobFailure> {
    completion.progress(done, total).map_err(|error| {
        JobFailure::terminal(
            "job.invalid_completion_progress",
            format!("Handler returned invalid {path} progress: {error}"),
        )
    })
}

#[tokio::test]
async fn process_claimed_job_terminally_fails_invalid_continuation_delay_without_replay() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_invalid_continuation_delay", 8).await;

    let job_type = JobType::new("jobs.test.invalid_continuation_delay");
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"invalid-continuation-delay"}),
        "worker-invalid-continuation-delay",
    )
    .await;

    let dead_letter = process_and_capture_dead_letter(&pool, job_type, claimed_job, || {
        Ok(JobCompletion::continue_after(Duration::from_micros(
            i64::MAX as u64,
        )))
    })
    .await;
    assert_terminal_without_replay(
        &pool,
        job_id,
        &dead_letter,
        "job.invalid_continuation_delay",
        "worker-invalid-continuation-replay",
    )
    .await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_terminally_fails_unstorable_completion_json_without_replay() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_invalid_json", 8).await;
    let job_type = JobType::new("jobs.test.invalid_json");
    type CompletionOutcome = fn() -> Result<JobCompletion, JobFailure>;
    let outcomes: [(CompletionOutcome, &str); 2] = [
        (
            || Ok(JobCompletion::with_output(json!({"text": "a\u{0}b"}))),
            "invalid success checkpoint or output:",
        ),
        (
            || {
                Ok(JobCompletion::continue_now()
                    .checkpoint((0..128).fold(json!(1), |inner, _| json!([inner]))))
            },
            "invalid continuation checkpoint:",
        ),
    ];

    for (outcome, expected_message) in outcomes {
        let (job_id, claimed_job) =
            enqueue_and_claim_job(&pool, job_type, 3, json!({}), "worker-invalid-json").await;
        let dead_letter =
            process_and_capture_dead_letter(&pool, job_type, claimed_job, outcome).await;
        assert!(
            dead_letter.failure.message.contains(expected_message),
            "unexpected message: {}",
            dead_letter.failure.message
        );
        assert_terminal_without_replay(
            &pool,
            job_id,
            &dead_letter,
            "job.invalid_json",
            "worker-invalid-json-replay",
        )
        .await;
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn handler_failure_message_with_nul_delivers_sanitized_message_to_observers_and_dead_letter()
{
    struct NulFailureHandler {
        job_type: JobType<'static>,
        dead_letters: Arc<Mutex<Vec<JobDeadLetterInfo>>>,
    }

    #[async_trait::async_trait]
    impl JobHandler for NulFailureHandler {
        fn job_type(&self) -> JobType<'static> {
            self.job_type
        }

        async fn execute(&self, _: JobContext, _: Value) -> Result<JobCompletion, JobFailure> {
            Err(JobFailure::terminal(
                "jobs.nul_message",
                "upstream said a\0b",
            ))
        }

        async fn on_dead_letter(&self, _: JobContext, _: Value, info: JobDeadLetterInfo) {
            self.dead_letters
                .lock()
                .expect("lock dead letters")
                .push(info);
        }
    }

    let (pool, database) = setup_ephemeral_pool("jobs_worker_nul_failure_message", 8).await;
    let job_type = JobType::new("jobs.test.nul_failure_message");
    let (job_id, claimed_job) =
        enqueue_and_claim_job(&pool, job_type, 3, json!({}), "worker-nul-failure").await;

    let dead_letters = Arc::new(Mutex::new(Vec::new()));
    let mut registry = JobRegistry::new();
    registry.register(NulFailureHandler {
        job_type,
        dead_letters: Arc::clone(&dead_letters),
    });
    let observer = RecordingObserver::default();
    process_claimed_job_with_observer(
        pool.clone(),
        Arc::new(registry),
        claimed_job,
        30,
        observer.lifecycle_observers(),
    )
    .await;
    wait_for_observer_count(|| observer.failed().len(), 1, Duration::from_secs(1)).await;

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);
    assert_eq!(
        persisted.last_error_message.as_deref(),
        Some("upstream said a\u{fffd}b")
    );
    assert_eq!(
        observer.failed()[0].failure.message.as_ref(),
        "upstream said a\u{fffd}b"
    );
    {
        let dead_letters = dead_letters.lock().expect("lock dead letters");
        assert_eq!(dead_letters.len(), 1);
        assert_eq!(
            dead_letters[0].failure.message.as_ref(),
            "upstream said a\u{fffd}b"
        );
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn handler_validation_terminally_fails_invalid_success_progress_without_replay() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_invalid_success_progress", 8).await;

    let job_type = JobType::new("jobs.test.invalid_completion_progress");
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"invalid-success-progress"}),
        "worker-invalid-success-progress",
    )
    .await;

    let dead_letter = process_and_capture_dead_letter(&pool, job_type, claimed_job, || {
        invalid_progress(JobCompletion::success(), 2, 1, "success")
    })
    .await;
    assert!(
        dead_letter
            .failure
            .message
            .contains("Handler returned invalid success progress:")
    );
    assert!(!dead_letter.failure.message.contains("stored progress"));
    assert_terminal_without_replay(
        &pool,
        job_id,
        &dead_letter,
        "job.invalid_completion_progress",
        "worker-invalid-success-replay",
    )
    .await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn handler_validation_terminally_fails_progress_exceeding_stored_total_without_replay() {
    let (pool, database) =
        setup_ephemeral_pool("jobs_worker_stale_partial_success_progress", 8).await;

    let job_type = JobType::new("jobs.test.partial_invalid_completion_progress");
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"stale-partial-success-progress"}),
        "worker-stale-partial-success-progress",
    )
    .await;

    persist_partial_progress(&pool, &claimed_job).await;

    let dead_letter = process_and_capture_dead_letter(&pool, job_type, claimed_job, || {
        invalid_progress(JobCompletion::success(), 20, 10, "success")
    })
    .await;
    assert_terminal_without_replay(
        &pool,
        job_id,
        &dead_letter,
        "job.invalid_completion_progress",
        "worker-stale-partial-replay",
    )
    .await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn handler_validation_reports_the_continuation_path() {
    let (pool, database) =
        setup_ephemeral_pool("jobs_worker_stale_partial_continuation_progress", 8).await;
    let job_type = JobType::new("jobs.test.partial_invalid_continuation_progress");
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        job_type,
        3,
        json!({"kind":"stale-partial-continuation-progress"}),
        "worker-stale-partial-continuation-progress",
    )
    .await;
    persist_partial_progress(&pool, &claimed_job).await;

    let dead_letter = process_and_capture_dead_letter(&pool, job_type, claimed_job, || {
        invalid_progress(JobCompletion::continue_now(), 20, 10, "continuation")
    })
    .await;
    assert!(
        dead_letter
            .failure
            .message
            .contains("invalid continuation progress:")
    );
    assert!(!dead_letter.failure.message.contains("stored progress"));
    assert!(!dead_letter.failure.message.contains("invalid success"));
    assert_terminal_without_replay(
        &pool,
        job_id,
        &dead_letter,
        "job.invalid_completion_progress",
        "worker-invalid-continuation-progress-replay",
    )
    .await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_aborts_before_handler_when_lease_owner_changes_pre_run() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_pre_run_lease", 8).await;

    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        PRE_RUN_JOB,
        3,
        json!({"kind":"pre-run-mismatch"}),
        "worker-1",
    )
    .await;

    sqlx::query(
        "UPDATE job_queue
         SET worker_id = 'worker-2'
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(&pool)
    .await
    .expect("switch lease ownership");

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler::success(PRE_RUN_JOB, runs.clone()));

    process_claimed_job(pool.clone(), Arc::new(registry), claimed_job, 30).await;

    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "handler must not execute if lease ownership is lost before starting"
    );

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Leased);
    assert_eq!(persisted.worker_id.as_deref(), Some("worker-2"));

    teardown_ephemeral_pool(pool, database).await;
}
