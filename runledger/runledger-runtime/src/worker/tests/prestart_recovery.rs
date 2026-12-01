use super::*;

#[tokio::test]
async fn malformed_leased_row_without_owner_fails_decode_and_is_deferred_by_the_reaper() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_missing_lease_owner", 8).await;
    record_postgres_server_version(&pool, "missing claimed-job lease owner regression").await;

    let mut tx = pool.begin().await.expect("begin tx");
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type: JobType::new("jobs.test.persistence_failure"),
            version: 1,
            max_attempts: 1,
            default_timeout_seconds: 30,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    tx.commit().await.expect("commit tx");

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new("jobs.test.persistence_failure"),
            organization_id: None,
            payload: &json!({"kind":"missing-lease-owner"}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(runledger_core::jobs::JobStage::Queued),
        },
    )
    .await
    .expect("enqueue job");

    let claimed = claim_one_job(&pool, "worker-missing-lease-owner").await;
    assert_eq!(claimed.id, job_id);

    sqlx::query("UPDATE job_queue SET worker_id = NULL WHERE id = $1")
        .bind(job_id)
        .execute(&pool)
        .await
        .expect("simulate a malformed claimed row without its lease owner");

    let read_error = get_job_by_id(&pool, None, job_id)
        .await
        .expect_err("malformed leased row without owner must fail decode");
    let runledger_postgres::Error::QueryError(read_error) = read_error else {
        panic!("expected query decode error");
    };
    assert_eq!(
        read_error.lease_decode_error(),
        Some(runledger_postgres::JobLeaseDecodeError::LeasedMissingOwner)
    );

    expire_job_lease(&pool, job_id).await;
    let reaped = runledger_postgres::jobs::reap_expired_leases_with_diagnostics(&pool, 1, 1_000)
        .await
        .expect("reaper must isolate malformed leased row without aborting the batch");
    assert_eq!(reaped.summary.processed, 0);
    assert_eq!(reaped.deferred_row_error_count, 1);
    assert_eq!(reaped.deferred_row_errors.len(), 1);
    assert_eq!(reaped.deferred_row_errors[0].job_id, job_id);
    assert_eq!(
        reaped.deferred_row_errors[0].lease_decode_error,
        Some(runledger_postgres::JobLeaseDecodeError::LeasedMissingOwner)
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_aborts_when_running_progress_cannot_be_persisted() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_progress_persist_fail", 8).await;

    let mut tx = pool.begin().await.expect("begin tx");
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type: JobType::new("jobs.test.persistence_failure"),
            version: 1,
            max_attempts: 3,
            default_timeout_seconds: 30,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    tx.commit().await.expect("commit tx");

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new("jobs.test.persistence_failure"),
            organization_id: None,
            payload: &json!({"kind":"running-progress-persistence-failure"}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(runledger_core::jobs::JobStage::Queued),
        },
    )
    .await
    .expect("enqueue job");

    let claimed_job = claim_one_job(&pool, "worker-persistence-failure").await;
    let worker_pool = connect_closed_pool(database.url()).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(PersistenceFailureHandler { runs: runs.clone() });

    process_claimed_job(worker_pool, Arc::new(registry), claimed_job, 30).await;

    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "handler must not execute once the worker can no longer persist running state"
    );

    let persisted = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load job")
        .expect("job exists");
    assert_eq!(persisted.status(), JobStatus::Leased);
    assert_eq!(
        persisted.stage,
        runledger_core::jobs::JobStage::Queued,
        "job should remain queued because running state was never durably recorded"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn expired_prestart_release_warns_only_that_release_did_not_apply() {
    use crate::test_logs::{LogBuffer, capture_logs};

    let (pool, database) = setup_ephemeral_pool("worker_expired_release_warning", 4).await;
    // Fail the real running write once the database clock reaches this claim's
    // expiry. Rollback leaves the prestart attempt intact for recovery.
    sqlx::raw_sql(
        "CREATE FUNCTION fail_running_at_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_sleep_until(OLD.lease_expires_at);
             RAISE EXCEPTION 'injected running write failure';
         END $$;
         CREATE TRIGGER fail_running BEFORE UPDATE OF stage ON job_queue
         FOR EACH ROW WHEN (NEW.stage = 'running') EXECUTE FUNCTION fail_running_at_expiry()",
    )
    .execute(&pool)
    .await
    .expect("install running-write failure");

    let runs = Arc::new(AtomicUsize::new(0));
    let handler = CountingHandler { runs: runs.clone() };
    let (id, claim) =
        enqueue_and_claim_job_with_lease_ttl(&pool, handler.job_type(), 3, json!({}), "worker", 3)
            .await;
    let mut registry = JobRegistry::new();
    registry.register(handler);
    let log = LogBuffer::default();
    {
        let _capture = capture_logs(&log);
        process_claimed_job(pool.clone(), Arc::new(registry), claim, 3).await;
    }
    let text = log.text();
    let warning = text
        .lines()
        .find(|line| line.contains("release_error="))
        .unwrap_or_else(|| panic!("missing release refusal in {text}"));
    assert!(warning.trim_start().starts_with("WARN "), "{warning}");
    assert!(
        warning.contains(
            "Running progress could not be persisted. Unstarted claim release did not apply. error="
        ),
        "{warning}"
    );
    assert!(
        warning.contains(&format!("job_id={id} attempt=1")),
        "{warning}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        reap_expired_leases(&pool, 1, 1000)
            .await
            .expect("reap expired claim"),
        1
    );
    let recovered = get_job_by_id(&pool, None, id)
        .await
        .expect("read job")
        .expect("present");
    assert_eq!(
        (recovered.status(), recovered.attempt()),
        (JobStatus::Pending, 0)
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn release_unstarted_claim_reports_not_applicable_after_running_persists() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_release_not_applicable", 8).await;
    record_postgres_server_version(&pool, "unstarted-claim release after running persists").await;

    let mut tx = pool.begin().await.expect("begin tx");
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type: JobType::new("jobs.test.persistence_failure"),
            version: 1,
            max_attempts: 3,
            default_timeout_seconds: 30,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    tx.commit().await.expect("commit tx");

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new("jobs.test.persistence_failure"),
            organization_id: None,
            payload: &json!({"kind":"release-not-applicable"}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(runledger_core::jobs::JobStage::Queued),
        },
    )
    .await
    .expect("enqueue job");

    let claimed_job = claim_one_job(&pool, "worker-release-not-applicable").await;
    assert_eq!(claimed_job.id, job_id);
    mark_job_running_for_lease(
        &pool,
        claimed_job.identity(),
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        },
    )
    .await
    .expect("persist running stage");

    let error =
        release_unstarted_job_claim(&pool, claimed_job.identity(), "TEST_NOT_APPLICABLE", 0)
            .await
            .expect_err("release should no longer apply once running persists");

    assert_eq!(
        query_error_code(&error),
        Some("job.unstarted_claim_release_not_applicable")
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn strict_unstarted_claim_release_reports_identity_mismatch() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_release_owner_mismatch", 8).await;
    record_postgres_server_version(&pool, "strict unstarted-claim identity mismatch").await;

    let mut tx = pool.begin().await.expect("begin tx");
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type: JobType::new("jobs.test.persistence_failure"),
            version: 1,
            max_attempts: 3,
            default_timeout_seconds: 30,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    tx.commit().await.expect("commit tx");

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new("jobs.test.persistence_failure"),
            organization_id: None,
            payload: &json!({"kind":"release-owner-mismatch"}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(runledger_core::jobs::JobStage::Queued),
        },
    )
    .await
    .expect("enqueue job");

    let claimed_job = claim_one_job(&pool, "worker-release-owner-a").await;
    sqlx::query(
        "UPDATE job_queue
         SET worker_id = 'worker-release-owner-b'
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(&pool)
    .await
    .expect("switch lease ownership");

    let error =
        release_unstarted_job_claim(&pool, claimed_job.identity(), "TEST_OWNER_MISMATCH", 0)
            .await
            .expect_err("release should fail when another worker owns the lease");

    assert_eq!(query_error_code(&error), Some("job.lease_owner_mismatch"));
    let persisted = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load identity-mismatched job")
        .expect("identity-mismatched job exists");
    assert_eq!(persisted.status(), JobStatus::Leased);
    assert_eq!(persisted.attempt(), claimed_job.attempt());
    assert_eq!(persisted.owner(), Some("worker-release-owner-b"));
    assert!(
        list_job_events(&pool, None, job_id, 20, None)
            .await
            .expect("list identity-mismatched job events")
            .iter()
            .all(|event| event.event_type != JobEventType::Requeued),
        "a rejected strict release must not write a requeue audit event"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn strict_unstarted_claim_release_rejects_a_stale_attempt_identity() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_release_stale_attempt", 8).await;
    record_postgres_server_version(&pool, "strict unstarted-claim stale attempt").await;

    let (job_id, first_claim) = enqueue_and_claim_job(
        &pool,
        JobType::new("jobs.test.release_stale_attempt"),
        3,
        json!({"kind": "release-stale-attempt"}),
        "worker-release-stale-attempt",
    )
    .await;
    let stale_identity = first_claim.identity();

    complete_job_failure_for_lease(
        &pool,
        stale_identity,
        &JobFailureUpdate::new(
            JobFailureKind::Retryable,
            "job.test.release_stale_attempt",
            "create a newer lease attempt",
            Some(1),
        ),
    )
    .await
    .expect("complete first attempt with a retry");
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    let current_claim = claim_one_job(&pool, "worker-release-stale-attempt").await;
    assert_eq!(current_claim.id, job_id);
    assert_eq!(current_claim.attempt(), stale_identity.attempt() + 1);

    let error = release_unstarted_job_claim(&pool, stale_identity, "TEST_STALE_ATTEMPT", 0)
        .await
        .expect_err("a stale lease identity must not release the newer attempt");

    assert_eq!(
        query_error_code(&error),
        Some("job.unstarted_claim_release_not_applicable")
    );
    let persisted = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load newer lease attempt")
        .expect("newer lease attempt exists");
    assert_eq!(persisted.status(), JobStatus::Leased);
    assert_eq!(persisted.attempt(), current_claim.attempt());
    assert_eq!(persisted.owner(), Some("worker-release-stale-attempt"));
    assert!(
        list_job_events(&pool, None, job_id, 20, None)
            .await
            .expect("list stale-attempt job events")
            .iter()
            .all(|event| event.event_type != JobEventType::Requeued),
        "a stale strict release must not write a requeue audit event"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_requeues_unstarted_claim_when_running_progress_never_persisted() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_progress_reaper_requeue", 8).await;

    let mut tx = pool.begin().await.expect("begin tx");
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type: JobType::new("jobs.test.persistence_failure"),
            version: 1,
            max_attempts: 1,
            default_timeout_seconds: 30,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    tx.commit().await.expect("commit tx");

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new("jobs.test.persistence_failure"),
            organization_id: None,
            payload: &json!({"kind":"running-progress-reaper-requeue"}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(runledger_core::jobs::JobStage::Queued),
        },
    )
    .await
    .expect("enqueue job");

    let claimed_job = claim_one_job(&pool, "worker-persistence-failure").await;
    let worker_pool = connect_closed_pool(database.url()).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(PersistenceFailureHandler { runs: runs.clone() });

    process_claimed_job(worker_pool, Arc::new(registry), claimed_job, 30).await;

    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "handler must not execute before the job can durably enter RUNNING"
    );

    expire_job_lease(&pool, job_id).await;

    let reaped = reap_expired_leases(&pool, 1, 1_000)
        .await
        .expect("reap expired leases");
    assert_eq!(reaped, 1, "reaper should reclaim the stranded lease");

    let recovered = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load recovered job")
        .expect("job exists");
    assert_eq!(recovered.status(), JobStatus::Pending);
    assert_eq!(
        recovered.attempt(),
        0,
        "reaper must return the unstarted claim without consuming an attempt"
    );

    let recovered_job = claim_one_job(&pool, "worker-persistence-retry").await;
    let runs_after_recovery = Arc::new(AtomicUsize::new(0));
    let mut recovery_registry = JobRegistry::new();
    recovery_registry.register(PersistenceFailureHandler {
        runs: runs_after_recovery.clone(),
    });

    process_claimed_job(pool.clone(), Arc::new(recovery_registry), recovered_job, 30).await;

    assert_eq!(
        runs_after_recovery.load(Ordering::SeqCst),
        1,
        "job should still be executable after reaper recovery"
    );

    let completed = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load completed job")
        .expect("job exists");
    assert_eq!(completed.status(), JobStatus::Succeeded);
    assert_eq!(
        completed.attempt(),
        1,
        "successful execution should use the first real attempt after recovery"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn reaper_does_not_burn_retry_attempt_when_later_attempt_never_started() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_retry_attempt_not_burned", 8).await;

    let mut tx = pool.begin().await.expect("begin tx");
    upsert_job_definition_tx(
        &mut tx,
        &JobDefinitionUpsert {
            job_type: JobType::new("jobs.test.retry_then_success"),
            version: 1,
            max_attempts: 2,
            default_timeout_seconds: 30,
            default_priority: 100,
            is_enabled: true,
        },
    )
    .await
    .expect("upsert job definition");
    tx.commit().await.expect("commit tx");

    let job_id = enqueue_job(
        &pool,
        &JobEnqueue {
            job_type: JobType::new("jobs.test.retry_then_success"),
            organization_id: None,
            payload: &json!({"kind":"retry-attempt-pre-run-failure"}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(runledger_core::jobs::JobStage::Queued),
        },
    )
    .await
    .expect("enqueue job");

    let first_runs = Arc::new(AtomicUsize::new(0));
    let mut first_registry = JobRegistry::new();
    first_registry.register(RetryThenSuccessHandler {
        runs: first_runs.clone(),
    });

    let first_claimed_job = claim_one_job(&pool, "worker-retry-1").await;
    process_claimed_job(
        pool.clone(),
        Arc::new(first_registry),
        first_claimed_job,
        30,
    )
    .await;

    assert_eq!(
        first_runs.load(Ordering::SeqCst),
        1,
        "first attempt should execute and fail retryably"
    );

    let after_first_attempt = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load job after first attempt")
        .expect("job exists");
    assert_eq!(after_first_attempt.status(), JobStatus::Pending);
    assert_eq!(after_first_attempt.attempt(), 1);

    sqlx::query(
        "UPDATE job_queue
         SET next_run_at = now()
         WHERE id = $1",
    )
    .bind(job_id)
    .execute(&pool)
    .await
    .expect("make second attempt claimable immediately");

    let second_claimed_job = claim_one_job(&pool, "worker-retry-2").await;
    let failing_worker_pool = connect_closed_pool(database.url()).await;

    let second_runs = Arc::new(AtomicUsize::new(0));
    let mut second_registry = JobRegistry::new();
    second_registry.register(RetryThenSuccessHandler {
        runs: second_runs.clone(),
    });

    process_claimed_job(
        failing_worker_pool,
        Arc::new(second_registry),
        second_claimed_job,
        30,
    )
    .await;

    assert_eq!(
        second_runs.load(Ordering::SeqCst),
        0,
        "second attempt must fail before handler execution"
    );

    expire_job_lease(&pool, job_id).await;

    let reaped = reap_expired_leases(&pool, 1, 1_000)
        .await
        .expect("reap expired lease");
    assert_eq!(reaped, 1);

    let after_reap = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load job after reap")
        .expect("job exists");
    assert_eq!(
        after_reap.status(),
        JobStatus::Pending,
        "later attempt that never started should be released back to pending"
    );
    assert_eq!(
        after_reap.attempt(),
        1,
        "reaper should preserve the earlier consumed attempt count"
    );

    let recovery_runs = Arc::new(AtomicUsize::new(1));
    let mut recovery_registry = JobRegistry::new();
    recovery_registry.register(RetryThenSuccessHandler {
        runs: recovery_runs.clone(),
    });

    let recovered_job = claim_one_job(&pool, "worker-retry-3").await;
    process_claimed_job(pool.clone(), Arc::new(recovery_registry), recovered_job, 30).await;

    let completed = get_job_by_id(&pool, None, job_id)
        .await
        .expect("load completed recovered job")
        .expect("job exists");
    assert_eq!(completed.status(), JobStatus::Succeeded);
    assert_eq!(completed.attempt(), 2);

    teardown_ephemeral_pool(pool, database).await;
}
