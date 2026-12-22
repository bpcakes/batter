use super::*;

#[test]
fn completion_persist_error_diagnostic_omits_internal_query_details() {
    let error =
        runledger_postgres::Error::QueryError(runledger_postgres::QueryError::from_classified(
            runledger_postgres::QueryErrorCategory::Validation,
            "job.test.persist_failed",
            "Persist failed.",
            "trusted diagnostic detail",
        ));

    let diagnostic = completion_persist_error_diagnostic(&error);

    assert!(diagnostic.contains("client_message=\"Persist failed.\""));
    assert!(diagnostic.contains("code=job.test.persist_failed"));
    assert!(!diagnostic.contains("sqlstate"));
    assert!(!diagnostic.contains("constraint"));
    assert!(!diagnostic.contains("internal_message"));
    assert!(!diagnostic.contains("trusted diagnostic detail"));
}

#[test]
fn completion_persist_error_diagnostic_preserves_unconfirmed_commit_contract() {
    let error = runledger_postgres::Error::commit_unconfirmed(
        "commit test completion",
        sqlx::Error::Protocol("private commit detail".into()),
    );

    let diagnostic = completion_persist_error_diagnostic(&error);

    assert_eq!(
        diagnostic,
        "client_message=\"Database transaction commit was not confirmed.\"; \
         code=db.transaction_commit_unconfirmed"
    );
    assert!(!diagnostic.contains("private commit detail"));
    assert!(!diagnostic.contains("commit test completion"));
}

#[tokio::test]
async fn process_claimed_job_observer_reports_success_after_commit() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_observer_success", 8).await;
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        PANIC_SUCCESSOR,
        3,
        json!({"kind":"observer-success"}),
        "worker-observer-success",
    )
    .await;
    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler::success(PANIC_SUCCESSOR, runs.clone()));
    let observer = RecordingObserver::default();
    let committed_status = Arc::new(Mutex::new(None));
    let commit_checked = Arc::new(Notify::new());
    let observers = JobLifecycleObservers::from_arc_observers(vec![
        Arc::new(observer.clone()),
        Arc::new(CommitCheckingSucceededObserver {
            pool: pool.clone(),
            committed_status: committed_status.clone(),
            checked: commit_checked.clone(),
        }),
    ]);

    process_claimed_job_with_observer(pool.clone(), Arc::new(registry), claimed_job, 30, observers)
        .await;
    wait_for_observer_count(|| observer.succeeded().len(), 1, Duration::from_millis(500)).await;
    timeout(Duration::from_millis(500), commit_checked.notified())
        .await
        .expect("success observer should verify committed state");

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Succeeded);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(observer.running().len(), 1);
    let succeeded = observer.succeeded();
    assert_eq!(succeeded.len(), 1);
    assert_eq!(succeeded[0].job.job_id, job_id);
    assert_eq!(succeeded[0].job.worker_id, "worker-observer-success");
    assert_eq!(
        *committed_status
            .lock()
            .expect("committed status lock should not be poisoned"),
        Some(JobStatus::Succeeded),
        "terminal observer must run only after success is durably committed"
    );
    assert!(observer.failed().is_empty());
    assert!(observer.persist_failed().is_empty());
    assert!(observer.lease_lost().is_empty());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn handler_continuation_reuses_the_job_with_a_fresh_attempt_budget() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_handler_continuation", 8).await;
    let (job_id, first_claim) = enqueue_and_claim_job(
        &pool,
        JobType::new("jobs.test.continue_then_success"),
        3,
        json!({"kind": "continuation"}),
        "worker-continuation-first",
    )
    .await;
    let executions = Arc::new(Mutex::new(Vec::new()));
    let mut registry = JobRegistry::new();
    registry.register(ContinueThenSuccessHandler {
        executions: executions.clone(),
    });
    let registry = Arc::new(registry);
    let observer = RecordingObserver::default();

    process_claimed_job_with_observer(
        pool.clone(),
        registry.clone(),
        first_claim,
        30,
        observer.lifecycle_observers(),
    )
    .await;
    wait_for_observer_count(|| observer.continued().len(), 1, Duration::from_millis(500)).await;

    let continued = persisted_job(&pool, job_id).await;
    assert_eq!(continued.status, JobStatus::Pending);
    assert_eq!(continued.run_number, 2);
    assert_eq!(continued.attempt, 0);
    assert_eq!(continued.progress_done, Some(1));
    assert_eq!(continued.progress_total, Some(2));
    assert_eq!(continued.checkpoint, Some(json!({"cursor": 1})));
    let continued_events = observer.continued();
    assert_eq!(continued_events.len(), 1);
    assert_eq!(continued_events[0].job.job_id, job_id);
    assert_eq!(continued_events[0].job.run_number, 1);
    assert_eq!(continued_events[0].job.attempt, 1);
    assert_eq!(continued_events[0].next_run_number, 2);
    assert_eq!(continued_events[0].progress_done, Some(1));
    assert_eq!(continued_events[0].progress_total, Some(2));
    assert_eq!(observer.running().len(), 1);
    assert!(observer.succeeded().is_empty());
    assert!(observer.failed().is_empty());
    assert!(observer.persist_failed().is_empty());

    let second_claim = claim_one_job(&pool, "worker-continuation-second").await;
    assert_eq!(second_claim.id, job_id);
    assert_eq!(second_claim.run_number, 2);
    assert_eq!(second_claim.attempt, 1);
    process_claimed_job_with_observer(
        pool.clone(),
        registry,
        second_claim,
        30,
        observer.lifecycle_observers(),
    )
    .await;
    wait_for_observer_count(|| observer.succeeded().len(), 1, Duration::from_millis(500)).await;

    let succeeded = persisted_job(&pool, job_id).await;
    assert_eq!(succeeded.status, JobStatus::Succeeded);
    assert_eq!(succeeded.run_number, 2);
    assert_eq!(succeeded.attempt, 1);
    assert_eq!(succeeded.progress_done, Some(2));
    assert_eq!(succeeded.progress_total, Some(2));
    assert_eq!(succeeded.checkpoint, Some(json!({"cursor": 1})));
    assert_eq!(
        *executions
            .lock()
            .expect("continuation executions lock should not be poisoned"),
        vec![
            ContinuationExecution {
                run_number: 1,
                attempt: 1,
                checkpoint: None,
            },
            ContinuationExecution {
                run_number: 2,
                attempt: 1,
                checkpoint: Some(json!({"cursor": 1})),
            },
        ]
    );
    assert_eq!(observer.succeeded().len(), 1);
    assert_eq!(observer.continued().len(), 1);
    assert_eq!(observer.running().len(), 2);
    assert!(observer.failed().is_empty());

    let attempts = sqlx::query_as::<_, (i32, i32, bool, Option<String>)>(
        "SELECT run_number, attempt, finished_at IS NOT NULL, outcome::text
         FROM job_attempts
         WHERE job_id = $1
         ORDER BY run_number, attempt",
    )
    .bind(job_id)
    .fetch_all(&pool)
    .await
    .expect("load continuation attempts");
    assert_eq!(attempts, vec![(1, 1, true, None), (2, 1, true, None)]);

    let events = list_job_events(&pool, None, job_id, 20, None)
        .await
        .expect("list continuation lifecycle events");
    let continuation_event = events
        .iter()
        .find(|event| event.event_type == JobEventType::Requeued)
        .expect("handler continuation should write a requeued event");
    assert_eq!(
        continuation_event
            .payload
            .get("reason")
            .and_then(Value::as_str),
        Some("HANDLER_CONTINUATION")
    );

    teardown_ephemeral_pool(pool, database).await;
}

async fn process_with_expiring_lease(
    pool: &PgPool,
    observer: &RecordingObserver,
    job_type: JobType<'static>,
    kind: &str,
    outcome: Result<JobCompletion, JobFailure>,
) -> uuid::Uuid {
    let (job_id, job) = enqueue_and_claim_job(
        pool,
        job_type,
        3,
        json!({"kind": kind}),
        &format!("worker-{kind}"),
    )
    .await;
    let mut registry = JobRegistry::new();
    registry.register(ExpireLeaseHandler {
        pool: pool.clone(),
        job_type,
        outcome,
    });
    process_claimed_job_with_observer(
        pool.clone(),
        Arc::new(registry),
        job,
        30,
        observer.lifecycle_observers(),
    )
    .await;
    job_id
}

#[tokio::test]
async fn continuation_lease_mismatch_reports_lease_loss_instead_of_persist_failure() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_continuation_lease_loss", 8).await;
    let observer = RecordingObserver::default();
    let job_id = process_with_expiring_lease(
        &pool,
        &observer,
        JobType::new("jobs.test.continuation_lease_loss"),
        "continuation-lease-loss",
        Ok(JobCompletion::continue_now()),
    )
    .await;
    wait_for_observer_count(
        || observer.lease_lost().len(),
        1,
        Duration::from_millis(500),
    )
    .await;

    let lease_lost = observer.lease_lost();
    assert_eq!(lease_lost.len(), 1);
    assert_eq!(lease_lost[0].job.job_id, job_id);
    assert_eq!(lease_lost[0].failure.kind, JobFailureKind::LeaseExpired);
    assert_eq!(lease_lost[0].failure.code, "job.lease_owner_mismatch");
    assert!(observer.persist_failed().is_empty());
    assert!(observer.continued().is_empty());

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Leased);
    assert_eq!(persisted.run_number, 1);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn success_and_failure_lease_mismatches_report_lease_loss() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_terminal_lease_loss", 8).await;
    let observer = RecordingObserver::default();

    let success_job_id = process_with_expiring_lease(
        &pool,
        &observer,
        JobType::new("jobs.test.success_lease_loss"),
        "success-lease-loss",
        Ok(JobCompletion::success()),
    )
    .await;
    let failure_job_id = process_with_expiring_lease(
        &pool,
        &observer,
        JobType::new("jobs.test.failure_lease_loss"),
        "failure-lease-loss",
        Err(JobFailure::terminal(
            "job.test.failure_after_lease_loss",
            "failure completion should observe lease loss",
        )),
    )
    .await;

    wait_for_observer_count(
        || observer.lease_lost().len(),
        2,
        Duration::from_millis(500),
    )
    .await;
    let lease_lost = observer.lease_lost();
    assert_eq!(lease_lost.len(), 2);
    assert!(
        lease_lost
            .iter()
            .any(|event| event.job.job_id == success_job_id)
    );
    assert!(
        lease_lost
            .iter()
            .any(|event| event.job.job_id == failure_job_id)
    );
    assert!(
        lease_lost
            .iter()
            .all(|event| event.failure.kind == JobFailureKind::LeaseExpired)
    );
    assert!(observer.persist_failed().is_empty());
    assert!(observer.succeeded().is_empty());
    assert!(observer.failed().is_empty());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn opted_in_workflow_managed_handler_continuation_runs_again_then_succeeds() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_workflow_continuation", 8).await;
    let job_type = JobType::new("jobs.test.continue_then_success");
    register_jobs(&pool, &[job_type], 3, 30).await;

    let payload = json!({"kind": "workflow-continuation"});
    let metadata = json!({"test": "workflow-continuation"});
    let step = WorkflowStepEnqueueBuilder::new(StepKey::new("step"), job_type, &payload)
        .allow_handler_continuation()
        .try_build()
        .expect("build workflow step");
    let workflow =
        WorkflowRunEnqueueBuilder::new(WorkflowType::new("workflow.test.continuation"), &metadata)
            .step(step)
            .try_build()
            .expect("build workflow");
    let run = enqueue_workflow_run(&pool, &workflow)
        .await
        .expect("enqueue workflow");
    let job_id = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list workflow steps")
        .into_iter()
        .next()
        .and_then(|step| step.job_id)
        .expect("workflow step job should be released");
    let claim = claim_one_job(&pool, "worker-workflow-continuation").await;
    assert_eq!(claim.id, job_id);

    let executions = Arc::new(Mutex::new(Vec::new()));
    let mut registry = JobRegistry::new();
    registry.register(ContinueThenSuccessHandler {
        executions: executions.clone(),
    });
    let registry = Arc::new(registry);
    process_claimed_job(pool.clone(), registry.clone(), claim, 30).await;

    let continued = persisted_job(&pool, job_id).await;
    assert_eq!(continued.status, JobStatus::Pending);
    assert_eq!(continued.run_number, 2);
    assert_eq!(continued.attempt, 0);
    assert_eq!(continued.progress_done, Some(1));
    assert_eq!(continued.progress_total, Some(2));
    assert_eq!(continued.checkpoint, Some(json!({"cursor": 1})));
    assert_eq!(
        *executions
            .lock()
            .expect("continuation executions lock should not be poisoned"),
        vec![ContinuationExecution {
            run_number: 1,
            attempt: 1,
            checkpoint: None,
        }]
    );
    let continued_steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list continued workflow steps");
    assert_eq!(continued_steps[0].status, WorkflowStepStatus::Enqueued);

    let second_claim = claim_one_job(&pool, "worker-workflow-continuation-final").await;
    assert_eq!(second_claim.id, job_id);
    assert_eq!(second_claim.run_number, 2);
    assert_eq!(second_claim.attempt, 1);
    process_claimed_job(pool.clone(), registry, second_claim, 30).await;

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Succeeded);
    assert_eq!(persisted.run_number, 2);
    assert_eq!(persisted.attempt, 1);
    assert_eq!(
        *executions
            .lock()
            .expect("continuation executions lock should not be poisoned"),
        vec![
            ContinuationExecution {
                run_number: 1,
                attempt: 1,
                checkpoint: None,
            },
            ContinuationExecution {
                run_number: 2,
                attempt: 1,
                checkpoint: Some(json!({"cursor": 1})),
            },
        ]
    );
    let steps = list_workflow_steps(&pool, None, run.id)
        .await
        .expect("list terminal workflow steps");
    assert_eq!(steps[0].status, WorkflowStepStatus::Succeeded);
    assert_eq!(
        list_job_events(&pool, None, job_id, 20, None)
            .await
            .expect("list workflow job events")
            .iter()
            .filter(|event| event.event_type == JobEventType::Requeued)
            .count(),
        1
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_success_observer_reports_committed_progress() {
    const JOB_TYPE: &str = "jobs.test.observer.coalesced_success_progress";

    let (pool, database) = setup_ephemeral_pool("jobs_worker_observer_success_progress", 8).await;
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        JobType::new(JOB_TYPE),
        3,
        json!({"kind":"observer-success-progress"}),
        "worker-observer-success-progress",
    )
    .await;
    let worker_id = claimed_job
        .worker_id
        .clone()
        .expect("claimed job has worker id");
    update_job_ordinary_progress(
        &pool,
        claimed_job.id,
        claimed_job.run_number,
        claimed_job.attempt,
        &worker_id,
        &JobOrdinaryProgressUpdate {
            progress_done: Some(5),
            progress_total: Some(10),
            checkpoint: None,
        },
    )
    .await
    .expect("persist existing progress before success");

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler {
        job_type: JobType::new(JOB_TYPE),
        outcome: Ok(JobCompletion::success()
            .progress(7, 10)
            .expect("observer test progress is valid")),
        runs: runs.clone(),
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
    wait_for_observer_count(|| observer.succeeded().len(), 1, Duration::from_millis(500)).await;

    let persisted = persisted_job(&pool, job_id).await;
    let succeeded = observer.succeeded();
    assert_eq!(succeeded.len(), 1);
    assert_eq!(persisted.status, JobStatus::Succeeded);
    assert_eq!(persisted.progress_done, Some(7));
    assert_eq!(persisted.progress_total, Some(10));
    assert_eq!(succeeded[0].progress_done, persisted.progress_done);
    assert_eq!(succeeded[0].progress_total, persisted.progress_total);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    teardown_ephemeral_pool(pool, database).await;
}

fn slow_running_observers(count: usize) -> (JobLifecycleObservers, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let observers = (0..count)
        .map(|_| {
            Arc::new(SlowRunningObserver {
                calls: calls.clone(),
            }) as Arc<dyn JobLifecycleObserver>
        })
        .collect();
    (JobLifecycleObservers::from_arc_observers(observers), calls)
}

#[tokio::test]
async fn process_claimed_job_does_not_block_handler_or_heartbeats_on_slow_running_observers() {
    const JOB_TYPE: &str = "jobs.test.slow_running_observer_heartbeat";
    const LEASE_TTL_SECONDS: i32 = 2;
    const SLOW_RUNNING_OBSERVERS: usize = 25;

    let (pool, database) = setup_ephemeral_pool("jobs_worker_slow_running_observer", 8).await;
    register_jobs(&pool, &[JobType::new(JOB_TYPE)], 3, 10).await;

    let job_id = enqueue_job(
        &pool,
        &queued_job(
            JobType::new(JOB_TYPE),
            &json!({"kind":"slow-running-observer-heartbeat"}),
        ),
    )
    .await
    .expect("enqueue job");
    let claimed_job =
        claim_with_lease_ttl(&pool, "worker-slow-running-observer", LEASE_TTL_SECONDS).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(SlowSuccessHandler {
        job_type_name: JOB_TYPE,
        runs: runs.clone(),
        sleep_for: Duration::from_millis(2_200),
    });

    let (observers, running_calls) = slow_running_observers(SLOW_RUNNING_OBSERVERS);

    let mut job_task = tokio::spawn(process_claimed_job_with_observer(
        pool.clone(),
        Arc::new(registry),
        claimed_job,
        LEASE_TTL_SECONDS,
        observers,
    ));

    if !wait_for_counter_at_least(&runs, 1, Duration::from_millis(500)).await {
        job_task.abort();
        let _ = job_task.await;
        teardown_ephemeral_pool(pool, database).await;
        panic!("handler should start before slow running observers serially time out");
    }

    await_spawned_task(
        &mut job_task,
        Duration::from_secs(8),
        "job processing should finish without waiting for slow running observers to time out",
        "job processing should not panic",
    )
    .await;

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::Succeeded);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(
        running_calls.load(Ordering::SeqCst) >= 1,
        "running observer fanout should have started"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn process_claimed_job_dead_letter_hook_is_not_delayed_by_slow_running_observers() {
    const JOB_TYPE: &str = "jobs.test.dead_letter_not_delayed_by_running_observer";
    const SLOW_RUNNING_OBSERVERS: usize = 8;

    let (pool, database) = setup_ephemeral_pool("jobs_worker_dead_letter_observer_order", 8).await;
    let (job_id, claimed_job) = enqueue_and_claim_job(
        &pool,
        JobType::new(JOB_TYPE),
        3,
        json!({"kind":"dead-letter-observer-order"}),
        "worker-dead-letter-observer-order",
    )
    .await;

    let runs = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let dead_letter_notified = Arc::new(Notify::new());
    let mut registry = JobRegistry::new();
    registry.register(ControlledDeadLetterFailureHandler {
        job_type_name: JOB_TYPE,
        runs: runs.clone(),
        release: release.clone(),
        dead_letter_notified: dead_letter_notified.clone(),
    });

    let (observers, running_calls) = slow_running_observers(SLOW_RUNNING_OBSERVERS);

    let mut job_task = tokio::spawn(process_claimed_job_with_observer(
        pool.clone(),
        Arc::new(registry),
        claimed_job,
        30,
        observers,
    ));

    assert!(
        wait_for_counter_at_least(&runs, 1, Duration::from_millis(500)).await,
        "handler should start"
    );
    assert!(
        wait_for_counter_at_least(&running_calls, 1, Duration::from_millis(500)).await,
        "running observer should start"
    );

    release.notify_waiters();
    timeout(Duration::from_millis(500), dead_letter_notified.notified())
        .await
        .expect("dead-letter hook should not wait for running observer timeouts");
    await_spawned_task(
        &mut job_task,
        Duration::from_millis(500),
        "worker task should complete after terminal dead-letter hook",
        "worker task should not panic",
    )
    .await;

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn failed_queue_calls_log_the_sqlstate_without_server_text() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_redacted_cause", 8).await;
    let (_, claimed_job) =
        enqueue_and_claim_job(&pool, PRE_RUN_JOB, 1, json!({}), "worker-redacted-cause").await;
    let log = crate::test_logs::LogBuffer::default();
    let _capture = crate::test_logs::capture_logs(&log);

    let observer = RecordingObserver::default();
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler {
        job_type: PRE_RUN_JOB,
        outcome: Ok(JobCompletion::success()),
        runs: Arc::default(),
    });
    sqlx::query("ALTER TABLE job_attempts RENAME COLUMN finished_at TO private_finished_at")
        .execute(&pool)
        .await
        .expect("break the completion write");
    process_claimed_job_with_observer(
        pool.clone(),
        Arc::new(registry.clone()),
        claimed_job,
        30,
        observer.lifecycle_observers(),
    )
    .await;

    sqlx::query("ALTER TABLE job_queue RENAME COLUMN execution_resource_key TO private_column")
        .execute(&pool)
        .await
        .expect("break the claim query");
    let (_shutdown_tx, shutdown) = watch::channel(false);
    let worker = super::super::WorkerLoop::new(
        pool.clone(),
        registry,
        worker_config("worker-redacted-cause"),
        shutdown,
        JobLifecycleObservers::empty(),
    );
    assert!(worker.claim(1).await.is_none());

    let text = log.text();
    for (message, sqlstate, forbidden) in [
        (
            "failed to mark job success",
            "42703",
            ["private", "finished_at", "job_attempts", "does not exist"],
        ),
        (
            "worker claim failed",
            "42703",
            [
                "private",
                "execution_resource_key",
                "job_queue",
                "does not exist",
            ],
        ),
    ] {
        let event = text
            .lines()
            .find(|line| line.contains(message))
            .unwrap_or_else(|| panic!("missing {message:?} in {text}"));
        let cause =
            format!("cause=db.query_failed: Database operation failed. (sqlstate={sqlstate})");
        assert!(event.contains(&cause), "{event}");
        for leaked in forbidden {
            assert!(!event.contains(leaked), "{leaked:?} leaked in {event}");
        }
    }
    wait_for_observer_count(
        || observer.persist_failed().len(),
        1,
        Duration::from_secs(1),
    )
    .await;
    assert_eq!(
        observer.persist_failed()[0].error,
        "client_message=\"Database operation failed.\"; code=db.query_failed; sqlstate=42703"
    );

    teardown_ephemeral_pool(pool, database).await;
}
