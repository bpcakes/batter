use super::*;

#[tokio::test]
async fn promotion_retention_fence_wait_is_bounded() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_promotion_fence_timeout",
        4,
        "intent promotion bounded fence wait",
    )
    .await;
    let payload = json!({"event": "promotion-fence-timeout"});
    let recorded = record_intent(&pool, &payload, "promotion-fence-timeout").await;

    let mut retention_tx = pool.begin().await.expect("begin retention fence holder");
    delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[Uuid::now_v7()])
        .await
        .expect("acquire exclusive retention fence");

    let started = Instant::now();
    let error = promote_job_enqueue_intents_for_types(&pool, &[JOB_TYPE], 1)
        .await
        .expect_err("promotion must stop waiting at the retention fence timeout");
    assert!(
        started.elapsed() >= Duration::from_secs(4) && started.elapsed() < Duration::from_secs(7),
        "promotion fence wait was not bounded near five seconds: {:?}",
        started.elapsed()
    );
    assert_lock_timeout(&error);

    retention_tx
        .rollback()
        .await
        .expect("release exclusive retention fence");
    assert_eq!(
        require_intent(&pool, None, recorded.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Pending
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn idle_promotion_skips_the_retention_fence() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_idle_fence_skip",
        4,
        "idle intent promotion fence skip",
    )
    .await;

    let mut retention_tx = pool.begin().await.expect("begin retention fence holder");
    assert_eq!(
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[Uuid::now_v7()],)
            .await
            .expect("acquire exclusive retention fence"),
        0
    );

    let report = timeout(
        Duration::from_secs(1),
        promote_job_enqueue_intents_for_types(&pool, &[JOB_TYPE], 1),
    )
    .await
    .expect("idle promotion must not wait on the retention fence")
    .expect("idle eligibility query must succeed");
    assert_eq!(report, Default::default());

    retention_tx
        .rollback()
        .await
        .expect("release exclusive retention fence");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn retention_fence_budget_covers_total_promotion_critical_section() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_total_promotion_timeout",
        6,
        "intent total promotion timeout regression",
    )
    .await;
    let payload = json!({"event": "total-promotion-timeout"});
    let recorded = record_intent(&pool, &payload, "total-promotion-timeout").await;
    assert_eq!(recorded.status(), JobEnqueueIntentStatus::Pending);

    sqlx::query(
        "CREATE TABLE intent_promotion_timeout_observations (
             transaction_timeout text NOT NULL
         )",
    )
    .execute(&pool)
    .await
    .expect("create promotion timeout observation table");
    sqlx::query(
        "CREATE FUNCTION observe_and_delay_intent_promotion()
         RETURNS trigger
         LANGUAGE plpgsql
         AS $$
         BEGIN
             IF OLD.status = 'PENDING' AND NEW.status = 'PROMOTED' THEN
                 INSERT INTO intent_promotion_timeout_observations
                     (transaction_timeout)
                 VALUES (current_setting('transaction_timeout'));
                 PERFORM pg_sleep(6);
             END IF;
             RETURN NEW;
         END;
         $$",
    )
    .execute(&pool)
    .await
    .expect("create delayed promotion trigger function");
    sqlx::query(
        "CREATE TRIGGER trg_observe_and_delay_intent_promotion
         BEFORE UPDATE ON job_enqueue_intents
         FOR EACH ROW
         EXECUTE FUNCTION observe_and_delay_intent_promotion()",
    )
    .execute(&pool)
    .await
    .expect("create delayed promotion trigger");

    let promotion = spawn_promotion(&pool, 1);

    wait_for_activity(
        "promotion should sleep while holding the shared retention fence",
        || {
            sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1
                    FROM pg_stat_activity
                    WHERE datname = current_database()
                      AND wait_event_type = 'Timeout'
                      AND wait_event = 'PgSleep'
                      AND query LIKE '%UPDATE job_enqueue_intents%'
                 )",
            )
            .fetch_one(&pool)
        },
    )
    .await;

    let mut retention_tx = pool.begin().await.expect("begin waiting retention");
    let started = Instant::now();
    assert_eq!(
        timeout(
            Duration::from_secs(10),
            delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[Uuid::now_v7()],),
        )
        .await
        .expect("retention fence wait must remain below ten seconds")
        .expect("retention must outwait a valid promotion critical section"),
        0
    );
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "retention did not wait beyond its former five-second fence budget: {:?}",
        started.elapsed()
    );
    retention_tx
        .commit()
        .await
        .expect("commit retention after delayed promotion");

    let report = promotion
        .await
        .expect("promotion task must not panic")
        .expect("delayed promotion must complete within its total budget");
    assert_eq!(report.total_promoted, 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT transaction_timeout
             FROM intent_promotion_timeout_observations",
        )
        .fetch_one(&pool)
        .await
        .expect("read observed promotion transaction timeout"),
        "25s"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
#[ignore = "slow PostgreSQL 18 transaction-timeout regression (~25 seconds)"]
async fn promotion_transaction_timeout_terminates_and_rolls_back_the_session() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_transaction_timeout_fires",
        1,
        "intent promotion transaction timeout firing",
    )
    .await;
    let payload = json!({"event": "promotion-transaction-timeout-fires"});
    let recorded = record_intent(&pool, &payload, "promotion-transaction-timeout-fires").await;

    sqlx::query("SET SESSION transaction_timeout = '1min'")
        .execute(&pool)
        .await
        .expect("set looser active transaction timeout before promotion");

    sqlx::query(
        "CREATE FUNCTION delay_intent_promotion_past_transaction_timeout()
         RETURNS trigger
         LANGUAGE plpgsql
         AS $$
         BEGIN
             IF OLD.status = 'PENDING' AND NEW.status = 'PROMOTED' THEN
                 PERFORM pg_sleep(30);
             END IF;
             RETURN NEW;
         END;
         $$",
    )
    .execute(&pool)
    .await
    .expect("create transaction-timeout trigger function");
    sqlx::query(
        "CREATE TRIGGER trg_delay_intent_promotion_past_transaction_timeout
         BEFORE UPDATE ON job_enqueue_intents
         FOR EACH ROW
         EXECUTE FUNCTION delay_intent_promotion_past_transaction_timeout()",
    )
    .execute(&pool)
    .await
    .expect("create transaction-timeout trigger");

    let started = Instant::now();
    let error = timeout(
        Duration::from_secs(35),
        promote_job_enqueue_intents_for_types(&pool, &[JOB_TYPE], 1),
    )
    .await
    .expect("promotion must stop at its transaction timeout")
    .expect_err("PostgreSQL must terminate the over-budget promotion session");
    assert!(
        started.elapsed() >= Duration::from_secs(24),
        "promotion transaction timeout fired too early: {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(32),
        "promotion transaction timeout fired too late: {:?}",
        started.elapsed()
    );
    let runledger_postgres::Error::QueryError(query_error) = error else {
        panic!("expected transaction-timeout query error");
    };
    assert!(
        query_error.source_arc().is_some(),
        "transaction-timeout query error must preserve its SQLx source"
    );

    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM job_queue")
            .fetch_one(&pool)
            .await
            .expect("count queue rows after transaction timeout"),
        0
    );
    assert_eq!(
        require_intent(&pool, None, recorded.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Pending
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn promotion_row_lock_wait_is_bounded_while_holding_retention_fence() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_promotion_row_timeout",
        6,
        "intent promotion bounded row-lock wait",
    )
    .await;
    let payload = json!({"event": "promotion-row-timeout"});
    let recorded = record_intent(&pool, &payload, "promotion-row-timeout").await;
    let existing_job_id = enqueue_job(
        &pool,
        &support::keyed_test_job(JOB_TYPE, &payload, "promotion-row-timeout"),
    )
    .await
    .expect("enqueue existing job before blocking promotion");

    let mut blocker_tx = pool.begin().await.expect("begin existing-job blocker");
    sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(existing_job_id)
        .fetch_one(&mut *blocker_tx)
        .await
        .expect("lock existing job before promotion");

    let promotion = spawn_promotion(&pool, 1);

    wait_for_lock(
        &pool,
        &["%FROM job_queue%", "%FOR NO KEY UPDATE%"],
        "promotion should wait on the existing job row",
    )
    .await;

    sleep(Duration::from_millis(250)).await;
    let mut retention_tx = pool.begin().await.expect("begin waiting retention");
    let started = Instant::now();
    assert_eq!(
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[Uuid::now_v7()],)
            .await
            .expect("retention must proceed after bounded promotion row wait"),
        0
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "retention fence remained blocked too long: {:?}",
        started.elapsed()
    );
    retention_tx
        .commit()
        .await
        .expect("commit retention after promotion timeout");

    let report = timeout(Duration::from_secs(2), promotion)
        .await
        .expect("promotion must finish after its row-lock timeout")
        .expect("promotion task must not panic")
        .expect("row-lock timeout should defer only the blocked intent");
    assert_eq!(report.retry_deferred, 1);
    assert_eq!(report.total_promoted, 0);
    let pending = require_intent(&pool, None, recorded.intent_id).await;
    assert_eq!(pending.status(), JobEnqueueIntentStatus::Pending);
    assert_eq!(pending.promotion_attempts(), 1);

    blocker_tx
        .rollback()
        .await
        .expect("release existing-job blocker");
    teardown_ephemeral_pool(pool, database).await;
}
