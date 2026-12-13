use super::*;

async fn assert_pending_intent_metrics(pool: &PgPool, organization_id: Uuid) {
    let metrics = get_job_enqueue_intent_metrics(
        pool,
        &JobEnqueueIntentMetricsFilter::new(10, 0).with_organization_id(organization_id),
    )
    .await
    .expect("read pending metrics");
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].pending_count, 1);
    assert_eq!(metrics[0].retrying_count, 0);
    assert_eq!(metrics[0].max_promotion_attempts, 0);
    assert_eq!(metrics[0].conflicted_24h, 0);
    assert!(metrics[0].oldest_pending_at.is_some());
}

#[tokio::test]
async fn promotion_creates_ordinary_job_event_metrics_and_cleanup_state() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_promote", 4).await;
    let payload = json!({"event": "analytics.capture", "account_id": "acct_1"});
    let organization_id = Uuid::from_u128(42);
    let requested_next_run_at =
        chrono::DateTime::parse_from_rfc3339("2035-04-03T02:01:00.123456789Z")
            .expect("valid nanosecond timestamp")
            .with_timezone(&Utc);
    let persisted_next_run_at = chrono::DateTime::parse_from_rfc3339("2035-04-03T02:01:00.123456Z")
        .expect("valid microsecond timestamp")
        .with_timezone(&Utc);
    let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "analytics:acct_1")
        .with_organization_id(organization_id)
        .with_priority(250)
        .with_max_attempts(5)
        .with_timeout_seconds(45)
        .with_next_run_at(requested_next_run_at)
        .with_stage(JobStage::Scheduled)
        .with_execution_resource("analytics:account:acct_1");
    let recorded = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("record intent");
    assert_eq!(
        require_intent(&pool, Some(organization_id), recorded.intent_id)
            .await
            .next_run_at,
        Some(persisted_next_run_at)
    );

    assert_pending_intent_metrics(&pool, organization_id).await;

    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.existing_jobs, 0);
    assert_eq!(report.total_promoted, 1);

    let promoted = require_intent(&pool, Some(organization_id), recorded.intent_id).await;
    assert_eq!(promoted.status(), JobEnqueueIntentStatus::Promoted);
    assert!(matches!(
        &promoted.state,
        JobEnqueueIntentState::Promoted {
            promotion_attempts: 1,
            ..
        }
    ));
    assert_eq!(promoted.enqueue_request_version, 1);
    assert_eq!(promoted.promotion_attempts(), 1);
    assert!(promoted.last_attempted_at().is_some());
    let job_id = promoted.promoted_job_id().expect("promoted job id");
    let job = get_job_by_id(&pool, Some(organization_id), job_id)
        .await
        .expect("load promoted job")
        .expect("promoted job exists");
    assert_eq!(job.status, JobStatus::Pending);
    assert_eq!(job.priority, 250);
    assert_eq!(job.max_attempts, 5);
    assert_eq!(job.timeout_seconds, 45);
    assert_eq!(job.next_run_at, persisted_next_run_at);
    assert_eq!(job.stage, JobStage::Scheduled);
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT execution_resource_key FROM job_queue WHERE id = $1"
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("read promoted execution resource"),
        Some("analytics:account:acct_1".to_owned())
    );
    assert_eq!(
        list_job_events(&pool, Some(organization_id), job_id, 10, None)
            .await
            .expect("list enqueue events")
            .len(),
        1
    );

    let metrics = get_job_enqueue_intent_metrics(
        &pool,
        &JobEnqueueIntentMetricsFilter::new(10, 0).with_organization_id(organization_id),
    )
    .await
    .expect("read promoted metrics");
    assert_eq!(metrics[0].pending_count, 0);
    assert_eq!(metrics[0].retrying_count, 0);
    assert_eq!(metrics[0].max_promotion_attempts, 0);
    assert_eq!(metrics[0].promoted_24h, 1);
    assert_eq!(metrics[0].oldest_pending_at, None);

    sqlx::query(
        "UPDATE job_enqueue_intents
         SET promoted_at = now() - interval '25 hours'
         WHERE id = $1",
    )
    .bind(recorded.intent_id)
    .execute(&pool)
    .await
    .expect("age promoted intent beyond the metrics window");
    assert!(
        get_job_enqueue_intent_metrics(
            &pool,
            &JobEnqueueIntentMetricsFilter::new(10, 0).with_organization_id(organization_id),
        )
        .await
        .expect("read metrics after recent-promotion window")
        .is_empty(),
        "retained promoted history outside the metrics window must not create zero-valued groups"
    );

    let listed = list_job_enqueue_intents(
        &pool,
        &JobEnqueueIntentListFilter::new(10, 0)
            .with_organization_id(organization_id)
            .with_status(JobEnqueueIntentStatus::Promoted)
            .with_job_type_query("enqueue_intent"),
    )
    .await
    .expect("list promoted intents");
    assert_eq!(listed.len(), 1);

    assert_eq!(
        delete_promoted_job_enqueue_intents_before(
            &pool,
            Utc::now() + ChronoDuration::seconds(1),
            10,
        )
        .await
        .expect("delete promoted intent"),
        1
    );
    assert!(
        inspect_intent(&pool, None, recorded.intent_id)
            .await
            .expect("lookup deleted intent")
            .is_none()
    );
    assert!(
        get_job_by_id(&pool, None, job_id)
            .await
            .expect("load job")
            .is_some()
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn global_and_organization_scopes_keep_the_same_key_independent() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_scope", 4).await;
    let payload = json!({"event": "same-key-different-scope"});
    let organization_id = Uuid::from_u128(77);
    let global = JobEnqueueIntent::new(JOB_TYPE, &payload, "shared-key");
    let organization = JobEnqueueIntent::new(JOB_TYPE, &payload, "shared-key")
        .with_organization_id(organization_id);

    let global_outcome = record_job_enqueue_intent(&pool, &global)
        .await
        .expect("record global intent");
    let organization_outcome = record_job_enqueue_intent(&pool, &organization)
        .await
        .expect("record organization intent");
    assert_ne!(global_outcome.intent_id, organization_outcome.intent_id);
    assert_eq!(
        record_job_enqueue_intent(&pool, &global)
            .await
            .expect("retry global intent")
            .intent_id,
        global_outcome.intent_id
    );
    assert_eq!(
        record_job_enqueue_intent(&pool, &organization)
            .await
            .expect("retry organization intent")
            .intent_id,
        organization_outcome.intent_id
    );
    assert!(
        inspect_intent(&pool, Some(organization_id), global_outcome.intent_id)
            .await
            .expect("scope global lookup")
            .is_none()
    );
    assert_eq!(
        list_job_enqueue_intents(
            &pool,
            &JobEnqueueIntentListFilter::new(10, 0).with_organization_id(organization_id),
        )
        .await
        .expect("list organization intents")
        .into_iter()
        .map(|record| record.id)
        .collect::<Vec<_>>(),
        vec![organization_outcome.intent_id]
    );

    teardown_ephemeral_pool(pool, database).await;
}

async fn assert_disabled_definition_keeps_intent_pending(pool: &PgPool) {
    update_job_definition(
        pool,
        JOB_TYPE,
        &JobDefinitionUpdate {
            max_attempts: None,
            default_timeout_seconds: None,
            default_priority: None,
            is_enabled: Some(false),
        },
    )
    .await
    .expect("disable definition");

    let pending_payload = json!({"event": "pending"});
    let pending_intent = JobEnqueueIntent::new(JOB_TYPE, &pending_payload, "pending-key");
    let pending = record_job_enqueue_intent(pool, &pending_intent)
        .await
        .expect("record pending intent");
    assert_eq!(promote_intents(pool, 10).await, Default::default());
    assert_eq!(
        require_intent(pool, None, pending.intent_id).await.status(),
        JobEnqueueIntentStatus::Pending
    );

    update_job_definition(
        pool,
        JOB_TYPE,
        &JobDefinitionUpdate {
            max_attempts: None,
            default_timeout_seconds: None,
            default_priority: None,
            is_enabled: Some(true),
        },
    )
    .await
    .expect("enable definition");
}

async fn assert_exact_retention_cleanup(pool: &PgPool, intent_id: Uuid, job_id: Uuid) {
    let mut tx = pool
        .begin()
        .await
        .expect("begin exact retention transaction");
    assert_eq!(
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut tx, &[])
            .await
            .expect("empty exact retention cleanup"),
        0
    );
    sqlx::query("SET LOCAL lock_timeout = '11s'")
        .execute(&mut *tx)
        .await
        .expect("set caller retention lock timeout");
    sqlx::query("SET LOCAL statement_timeout = '41s'")
        .execute(&mut *tx)
        .await
        .expect("set caller retention statement timeout");
    let timeouts_before = sqlx::query_as::<_, (String, String)>(
        "SELECT current_setting('lock_timeout'), current_setting('statement_timeout')",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("read caller retention timeouts");
    assert_eq!(
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut tx, &[job_id])
            .await
            .expect("delete intent linked to existing job"),
        1
    );
    let timeouts_after = sqlx::query_as::<_, (String, String)>(
        "SELECT current_setting('lock_timeout'), current_setting('statement_timeout')",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("read restored retention timeouts");
    assert_eq!(timeouts_after, timeouts_before);
    assert_eq!(
        sqlx::query("DELETE FROM job_queue WHERE id = $1")
            .bind(job_id)
            .execute(&mut *tx)
            .await
            .expect("delete linked job after exact intent cleanup")
            .rows_affected(),
        1
    );
    tx.commit()
        .await
        .expect("commit exact retention transaction");
    assert!(
        inspect_intent(pool, None, intent_id)
            .await
            .expect("check exact retention cleanup")
            .is_none()
    );
}

async fn assert_promoted_intent_retention_fence(pool: &PgPool, intent_id: Uuid, job_id: Uuid) {
    let equivalent = require_intent(pool, None, intent_id).await;
    assert_eq!(equivalent.status(), JobEnqueueIntentStatus::Promoted);
    assert_eq!(equivalent.promoted_job_id(), Some(job_id));
    let delete_error = sqlx::query("DELETE FROM job_queue WHERE id = $1")
        .bind(job_id)
        .execute(pool)
        .await
        .expect_err("promoted intent must retain its linked job");
    let database_error = delete_error
        .as_database_error()
        .expect("retention fence must be a database error");
    assert_eq!(database_error.code().as_deref(), Some("23001"));
    assert_eq!(
        database_error.constraint(),
        Some("fk_job_enqueue_intents_promoted_job")
    );
    assert_eq!(
        delete_promoted_job_enqueue_intents_before(pool, Utc::now() - ChronoDuration::days(1), 10,)
            .await
            .expect("time-based cleanup must retain the new intent"),
        0
    );

    assert_exact_retention_cleanup(pool, intent_id, job_id).await;
}

#[tokio::test]
async fn unavailable_definitions_stay_pending_and_direct_enqueues_converge_or_conflict() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_intent_conflicts", 4).await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    assert_disabled_definition_keeps_intent_pending(&pool).await;

    let equivalent_payload = json!({"event": "equivalent"});
    let equivalent_intent = JobEnqueueIntent::new(JOB_TYPE, &equivalent_payload, "equivalent-key");
    let equivalent = record_job_enqueue_intent(&pool, &equivalent_intent)
        .await
        .expect("record equivalent intent");
    let existing_job_id = enqueue_job(
        &pool,
        &support::keyed_test_job(JOB_TYPE, &equivalent_payload, "equivalent-key"),
    )
    .await
    .expect("direct equivalent enqueue");
    sqlx::query("UPDATE job_queue SET created_at = now() - interval '1 year' WHERE id = $1")
        .bind(existing_job_id)
        .execute(&pool)
        .await
        .expect("age existing job beyond a typical queue retention cutoff");

    let conflicting_intent_payload = json!({"event": "intent-version"});
    let conflicting_intent =
        JobEnqueueIntent::new(JOB_TYPE, &conflicting_intent_payload, "conflicting-key");
    let conflicting = record_job_enqueue_intent(&pool, &conflicting_intent)
        .await
        .expect("record conflicting intent");
    let direct_payload = json!({"event": "direct-version"});
    enqueue_job(
        &pool,
        &support::keyed_test_job(JOB_TYPE, &direct_payload, "conflicting-key"),
    )
    .await
    .expect("direct conflicting enqueue");

    let report = promote_intents(&pool, 10).await;
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.existing_jobs, 1);
    assert_eq!(report.conflicted, 1);
    assert_eq!(report.total_promoted, 2);

    assert_promoted_intent_retention_fence(&pool, equivalent.intent_id, existing_job_id).await;
    let conflicted = require_intent(&pool, None, conflicting.intent_id).await;
    assert_eq!(conflicted.status(), JobEnqueueIntentStatus::Conflicted);
    assert!(matches!(
        &conflicted.state,
        JobEnqueueIntentState::Conflicted {
            promotion_attempts: 1,
            ..
        }
    ));
    assert_eq!(
        conflicted.promotion_error().map(|error| error.code()),
        Some("job.idempotency_conflict")
    );

    teardown_ephemeral_pool(pool, database).await;
}
