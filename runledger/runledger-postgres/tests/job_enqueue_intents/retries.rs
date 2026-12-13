use super::*;

#[tokio::test]
async fn concurrent_promoters_create_one_job() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_concurrent", 4).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let payload = json!({"event": "concurrent"});
    let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "concurrent-key");
    let recorded = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("record concurrent intent");

    let first_pool = pool.clone();
    let second_pool = pool.clone();
    let (first, second) = tokio::join!(
        async move { promote_job_enqueue_intents_for_types(&first_pool, &[JOB_TYPE], 1).await },
        async move { promote_job_enqueue_intents_for_types(&second_pool, &[JOB_TYPE], 1).await }
    );
    let first = first.expect("first promoter");
    let second = second.expect("second promoter");
    assert_eq!(first.total_promoted + second.total_promoted, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM job_queue WHERE idempotency_key = 'concurrent-key'"
        )
        .fetch_one(&pool)
        .await
        .expect("count concurrently promoted jobs"),
        1
    );
    assert_eq!(
        require_intent(&pool, None, recorded.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Promoted
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn invalid_persisted_stage_conflicts_without_starving_valid_intent() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_action_conflict",
        4,
        "intent promotion failure action conflict",
    )
    .await;

    let invalid_payload = json!({"event": "invalid-persisted-stage"});
    let invalid = record_intent(&pool, &invalid_payload, "invalid-persisted-stage").await;
    let healthy_payload = json!({"event": "healthy-after-invalid-stage"});
    let healthy = record_intent(&pool, &healthy_payload, "healthy-after-invalid-stage").await;

    sqlx::query("UPDATE job_enqueue_intents SET stage = 'future_stage' WHERE id = $1")
        .bind(invalid.intent_id)
        .execute(&pool)
        .await
        .expect("simulate an unsupported persisted stage");

    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.conflicted, 1);
    assert_eq!(report.retry_deferred, 0);
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.total_promoted, 1);

    let invalid =
        sqlx::query_as::<_, (String, i32, Option<String>, Option<chrono::DateTime<Utc>>)>(
            "SELECT status, promotion_attempts, last_error_code, conflicted_at
         FROM job_enqueue_intents
         WHERE id = $1",
        )
        .bind(invalid.intent_id)
        .fetch_one(&pool)
        .await
        .expect("load raw conflicted intent without decoding its invalid stage");
    assert_eq!(invalid.0, "CONFLICTED");
    assert_eq!(invalid.1, 1);
    assert_eq!(invalid.2.as_deref(), Some("job.invalid_stage"));
    assert!(invalid.3.is_some());
    use runledger_postgres::{IntentCorrelationState, IntentReconciliation, jobs::JobScope};
    let profiled = support::profiled_database(&pool).await;
    let evidence = runledger_postgres::run_atomic(&profiled, async |mut scope| {
        scope
            .reconcile_job_enqueue_intent(JobScope::Global, healthy.intent_id)
            .await
    })
    .await
    .expect("read healthy intent independently of invalid peer");
    assert!(matches!(evidence, IntentReconciliation::Retained(row)
        if matches!(row.state(), IntentCorrelationState::Promoted(_))));
    profiled.pool().close().await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn snapshot_drift_defers_without_starving_and_promotes_after_repair() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_poison_row",
        4,
        "intent promotion failure action defer",
    )
    .await;
    let poison_payload = json!({"event": "poison"});
    let healthy_payload = json!({"event": "healthy"});
    let poison = record_intent(&pool, &poison_payload, "poison-key").await;
    let healthy = record_intent(&pool, &healthy_payload, "healthy-key").await;
    let original_snapshot = sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT enqueue_request FROM job_enqueue_intents WHERE id = $1",
    )
    .bind(poison.intent_id)
    .fetch_one(&pool)
    .await
    .expect("load canonical snapshot before simulating drift");
    sqlx::query("UPDATE job_enqueue_intents SET enqueue_request = '{}'::jsonb WHERE id = $1")
        .bind(poison.intent_id)
        .execute(&pool)
        .await
        .expect("corrupt canonical snapshot for poison-row regression");

    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.retry_deferred, 1);
    assert_eq!(report.conflicted, 0);
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.total_promoted, 1);

    let poison = require_intent(&pool, None, poison.intent_id).await;
    assert_eq!(poison.status(), JobEnqueueIntentStatus::Pending);
    assert!(matches!(
        &poison.state,
        JobEnqueueIntentState::RetryPending {
            promotion_attempts: 1,
            ..
        }
    ));
    assert_eq!(poison.promotion_attempts(), 1);
    assert!(poison.last_attempted_at().is_some());
    assert_eq!(
        poison.promotion_error().map(|error| error.code()),
        Some("job.intent_snapshot_mismatch")
    );
    let healthy = require_intent(&pool, None, healthy.intent_id).await;
    assert_eq!(healthy.status(), JobEnqueueIntentStatus::Promoted);
    assert!(poison.next_promotion_at > poison.last_attempted_at().expect("attempt timestamp"));

    sqlx::query(
        "UPDATE job_enqueue_intents
         SET enqueue_request = $2,
             next_promotion_at = now()
         WHERE id = $1",
    )
    .bind(poison.id)
    .bind(original_snapshot)
    .execute(&pool)
    .await
    .expect("repair canonical snapshot and make intent eligible");

    let recovered = promote_intents(&pool, 10).await;
    assert_eq!(recovered.inserted_jobs, 1);
    let poison = require_intent(&pool, None, poison.id).await;
    assert_eq!(poison.status(), JobEnqueueIntentStatus::Promoted);
    assert_eq!(poison.promotion_attempts(), 2);
    assert!(poison.promotion_error().is_none());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn deferred_intent_retries_are_jittered_within_the_backoff_cap() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_retry_jitter",
        4,
        "intent retry jitter regression",
    )
    .await;
    let payload = json!({"event": "retry-jitter"});
    let mut intent_ids = Vec::new();
    for index in 0..8 {
        let idempotency_key = format!("retry-jitter-{index}");
        let recorded = record_intent(&pool, &payload, &idempotency_key).await;
        intent_ids.push(recorded.intent_id);
    }
    sqlx::query(
        "UPDATE job_enqueue_intents
         SET enqueue_request = '{}'::jsonb
         WHERE id = ANY($1::uuid[])",
    )
    .bind(&intent_ids)
    .execute(&pool)
    .await
    .expect("create retryable snapshot drift for jitter regression");

    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.retry_deferred, intent_ids.len() as u64);

    let mut retry_delays_us = sqlx::query_scalar::<_, i64>(
        "SELECT (
            extract(epoch FROM (next_promotion_at - last_attempted_at)) * 1000000
         )::bigint
         FROM job_enqueue_intents
         WHERE id = ANY($1::uuid[])
         ORDER BY id",
    )
    .bind(&intent_ids)
    .fetch_all(&pool)
    .await
    .expect("load jittered retry delays");
    assert!(
        retry_delays_us
            .iter()
            .all(|delay_us| (1_000_000..=1_250_000).contains(delay_us)),
        "first retry delays must remain between one and 1.25 seconds: {retry_delays_us:?}"
    );
    retry_delays_us.sort_unstable();
    retry_delays_us.dedup();
    assert!(
        retry_delays_us.len() > 1,
        "retry jitter must spread rows selected in one transaction"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn worker_version_skips_newer_snapshot_versions_without_mutating_them() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_newer_version", 4).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let newer_payload = json!({"event": "newer-version"});
    let healthy_payload = json!({"event": "current-version"});
    let newer = record_intent(&pool, &newer_payload, "newer-version").await;
    let healthy = record_intent(&pool, &healthy_payload, "current-version").await;

    sqlx::query(
        "ALTER TABLE job_enqueue_intents
         DROP CONSTRAINT chk_job_enqueue_intents_enqueue_request_version",
    )
    .execute(&pool)
    .await
    .expect("simulate a migration that introduces a newer snapshot version");
    sqlx::query("UPDATE job_enqueue_intents SET enqueue_request_version = 2 WHERE id = $1")
        .bind(newer.intent_id)
        .execute(&pool)
        .await
        .expect("mark intent as written by a newer producer");

    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.conflicted, 0);
    let newer = require_intent(&pool, None, newer.intent_id).await;
    assert_eq!(newer.status(), JobEnqueueIntentStatus::Pending);
    assert_eq!(newer.promotion_attempts(), 0);
    assert_eq!(
        require_intent(&pool, None, healthy.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Promoted
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn promotion_caps_savepoint_batch_below_postgres_subtransaction_cache() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_batch_cap", 4).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let payload = json!({"event": "bounded-promotion"});

    for index in 0..25 {
        let key = format!("bounded-promotion-{index}");
        let outcome = record_intent(&pool, &payload, &key).await;
        assert_eq!(outcome.status(), JobEnqueueIntentStatus::Pending);
    }

    sqlx::query("UPDATE job_enqueue_intents SET enqueue_request = '{}'::jsonb")
        .execute(&pool)
        .await
        .expect("drift snapshots so every row rolls back to its savepoint");

    let first = promote_intents(&pool, 1_000).await;
    assert!(first.batch_was_full());
    assert_eq!(first.retry_deferred, 24);
    assert_eq!(first.conflicted, 0);
    assert_eq!(first.total_promoted, 0);
    let metrics = get_job_enqueue_intent_metrics(
        &pool,
        &JobEnqueueIntentMetricsFilter::new(10, 0).with_job_type(JOB_TYPE),
    )
    .await
    .expect("read state after capped batch");
    assert_eq!(metrics[0].pending_count, 25);
    assert_eq!(metrics[0].retrying_count, 24);
    assert_eq!(metrics[0].max_promotion_attempts, 1);
    assert_eq!(metrics[0].conflicted_24h, 0);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn definition_disabled_after_eligibility_leaves_intent_pending() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_disable_race", 6).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let payload = json!({"event": "definition-disable-race"});
    let recorded = record_intent(&pool, &payload, "disable-race-key").await;

    let mut disable_tx = pool.begin().await.expect("begin definition disable");
    sqlx::query("UPDATE job_definitions SET is_enabled = false WHERE job_type = $1")
        .bind(JOB_TYPE.as_str())
        .execute(&mut *disable_tx)
        .await
        .expect("hold uncommitted definition disable");

    let promotion = spawn_promotion(&pool, 1);

    wait_for_lock(
        &pool,
        &["%INSERT INTO job_queue%"],
        "promotion should reach definition lock after eligibility selection",
    )
    .await;

    disable_tx
        .commit()
        .await
        .expect("commit definition disable");
    let report = promotion
        .await
        .expect("promotion task must not panic")
        .expect("promotion should classify disabled definition");
    assert_eq!(report.definition_became_unavailable, 1);
    assert_eq!(report.total_promoted, 0);
    assert_eq!(
        require_intent(&pool, None, recorded.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Pending
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn enqueue_event_failure_defers_only_failed_intent_and_rolls_back_its_job() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_event_rollback",
        4,
        "intent promotion savepoint rollback",
    )
    .await;
    let failing_payload = json!({"event": "rollback-enqueued-event"});
    let failing_intent = JobEnqueueIntent::new(JOB_TYPE, &failing_payload, "event-rollback-key");
    let failing = record_job_enqueue_intent(&pool, &failing_intent)
        .await
        .expect("record intent before forced event failure");
    let healthy_payload = json!({"event": "healthy-enqueued-event"});
    let healthy_intent = JobEnqueueIntent::new(JOB_TYPE, &healthy_payload, "event-healthy-key");
    let healthy = record_job_enqueue_intent(&pool, &healthy_intent)
        .await
        .expect("record healthy intent after forced event failure candidate");

    sqlx::query(
        "CREATE FUNCTION fail_enqueue_event_for_intent_test()
         RETURNS trigger
         LANGUAGE plpgsql
         AS $$
         BEGIN
             IF NEW.event_type = 'ENQUEUED'::job_event_type
                AND (
                    SELECT payload ->> 'event'
                    FROM job_queue
                    WHERE id = NEW.job_id
                ) = 'rollback-enqueued-event'
             THEN
                 RAISE EXCEPTION 'forced enqueue event failure';
             END IF;
             RETURN NEW;
         END;
         $$",
    )
    .execute(&pool)
    .await
    .expect("create failing enqueue event function");
    sqlx::query(
        "CREATE TRIGGER trg_fail_enqueue_event_for_intent_test
         BEFORE INSERT ON job_events
         FOR EACH ROW
         EXECUTE FUNCTION fail_enqueue_event_for_intent_test()",
    )
    .execute(&pool)
    .await
    .expect("create failing enqueue event trigger");

    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.retry_deferred, 1);
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.total_promoted, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM job_queue WHERE idempotency_key = 'event-rollback-key'"
        )
        .fetch_one(&pool)
        .await
        .expect("count rolled-back queue rows"),
        0
    );
    let failing = require_intent(&pool, None, failing.intent_id).await;
    assert_eq!(failing.status(), JobEnqueueIntentStatus::Pending);
    assert_eq!(failing.promotion_attempts(), 1);
    assert!(
        failing.next_promotion_at
            > failing
                .last_attempted_at()
                .expect("deferred intent records its attempt time")
    );
    assert!(failing.promotion_error().is_some());
    let metrics = get_job_enqueue_intent_metrics(
        &pool,
        &JobEnqueueIntentMetricsFilter::new(10, 0).with_job_type(JOB_TYPE),
    )
    .await
    .expect("read retrying intent metrics");
    assert_eq!(metrics[0].retrying_count, 1);
    assert_eq!(metrics[0].max_promotion_attempts, 1);
    assert_eq!(
        require_intent(&pool, None, healthy.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Promoted
    );

    assert_eq!(promote_intents(&pool, 10).await, Default::default());

    sqlx::query("DROP TRIGGER trg_fail_enqueue_event_for_intent_test ON job_events")
        .execute(&pool)
        .await
        .expect("drop failing enqueue event trigger");
    sqlx::query("UPDATE job_enqueue_intents SET next_promotion_at = now() WHERE id = $1")
        .bind(failing.id)
        .execute(&pool)
        .await
        .expect("make deferred intent eligible after fixing database failure");
    let recovered = promote_intents(&pool, 10).await;
    assert_eq!(recovered.inserted_jobs, 1);
    let failing = require_intent(&pool, None, failing.id).await;
    assert_eq!(failing.status(), JobEnqueueIntentStatus::Promoted);
    assert_eq!(failing.promotion_attempts(), 2);
    assert!(failing.promotion_error().is_none());

    teardown_ephemeral_pool(pool, database).await;
}
