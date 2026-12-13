use super::*;

#[tokio::test]
async fn retention_cleanup_preserves_stricter_caller_lock_timeout() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_retention_lock_timeout",
        4,
        "intent retention bounded lock wait",
    )
    .await;
    let payload = json!({"event": "retention-lock-timeout"});
    let job_id = enqueue_job(
        &pool,
        &support::keyed_test_job(JOB_TYPE, &payload, "retention-lock-timeout"),
    )
    .await
    .expect("enqueue retention lock-timeout job");

    let mut blocker_tx = pool.begin().await.expect("begin retention row blocker");
    sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(job_id)
        .fetch_one(&mut *blocker_tx)
        .await
        .expect("lock retained job from blocker transaction");

    let mut retention_tx = pool.begin().await.expect("begin bounded retention");
    sqlx::query("SET LOCAL lock_timeout = '100ms'")
        .execute(&mut *retention_tx)
        .await
        .expect("set stricter caller lock timeout");
    let started = Instant::now();
    let error = delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[job_id])
        .await
        .expect_err("retention must stop waiting at the caller lock timeout");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "retention exceeded its bounded lock wait: {:?}",
        started.elapsed()
    );
    assert_lock_timeout(&error);

    retention_tx
        .rollback()
        .await
        .expect("rollback timed-out retention");
    blocker_tx
        .rollback()
        .await
        .expect("release retention row blocker");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn retention_delete_wait_is_bounded_while_holding_fence() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_retention_delete_timeout",
        6,
        "intent retention bounded delete wait",
    )
    .await;
    let payload = json!({"event": "retention-delete-timeout"});
    let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "retention-delete-timeout");
    let recorded = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("record intent before promotion");
    let report = promote_intents(&pool, 1).await;
    assert_eq!(report.total_promoted, 1);
    let promoted = require_intent(&pool, None, recorded.intent_id).await;
    let promoted_job_id = promoted.promoted_job_id().expect("promoted intent job id");

    let mut recorder_tx = pool.begin().await.expect("begin duplicate recorder");
    let duplicate = record_job_enqueue_intent_tx(&mut recorder_tx, &intent)
        .await
        .expect("record duplicate while retaining its intent row lock");
    assert_eq!(duplicate.disposition, JobEnqueueIntentDisposition::Existing);
    assert_eq!(duplicate.status(), JobEnqueueIntentStatus::Promoted);

    let mut retention_tx = pool.begin().await.expect("begin bounded retention delete");
    let started = Instant::now();
    let error = timeout(
        Duration::from_secs(7),
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[promoted_job_id]),
    )
    .await
    .expect("retention delete must honor its five-second lock timeout")
    .expect_err("retention delete must time out behind the duplicate recorder");
    assert!(
        started.elapsed() >= Duration::from_secs(4) && started.elapsed() < Duration::from_secs(7),
        "retention delete wait was not bounded near five seconds: {:?}",
        started.elapsed()
    );
    assert_lock_timeout(&error);

    retention_tx
        .rollback()
        .await
        .expect("rollback timed-out retention delete");
    recorder_tx
        .rollback()
        .await
        .expect("release duplicate recorder intent lock");
    assert_eq!(
        require_intent(&pool, None, recorded.intent_id)
            .await
            .status(),
        JobEnqueueIntentStatus::Promoted
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn intent_first_recorder_and_retention_share_one_lock_order() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_recorder_retention_deadlock", 6).await;
    record_postgres_server_version(&pool, "intent recorder/retention deadlock characterization")
        .await;
    register_test_job_definition(&pool, JOB_TYPE.as_str()).await;
    let payload = json!({"event": "recorder-retention-deadlock"});
    let intent = JobEnqueueIntent::new(JOB_TYPE, &payload, "recorder-retention-deadlock");
    let recorded = record_job_enqueue_intent(&pool, &intent)
        .await
        .expect("record intent before deadlock characterization");
    let report = promote_intents(&pool, 1).await;
    assert_eq!(report.total_promoted, 1);
    let promoted_job_id = require_intent(&pool, None, recorded.intent_id)
        .await
        .promoted_job_id()
        .expect("promoted intent has a job id");

    let mut recorder_tx = pool.begin().await.expect("begin duplicate recorder");
    let duplicate = record_job_enqueue_intent_tx(&mut recorder_tx, &intent)
        .await
        .expect("duplicate recorder holds the promoted intent row");
    assert_eq!(duplicate.status(), JobEnqueueIntentStatus::Promoted);

    let retention_pool = pool.clone();
    let retention = tokio::spawn(async move {
        let mut retention_tx = retention_pool
            .begin()
            .await
            .expect("begin canonical-order retention");
        match delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[promoted_job_id])
            .await
        {
            Ok(deleted) => {
                assert_eq!(deleted, 1);
                retention_tx
                    .commit()
                    .await
                    .expect("commit canonical-order retention");
                Ok(())
            }
            Err(error) => {
                let _ = retention_tx.rollback().await;
                Err(error)
            }
        }
    });

    wait_for_lock(
        &pool,
        &[
            "%DELETE FROM job_enqueue_intents%",
            "%promoted_job_id = ANY%",
        ],
        "retention must wait on the duplicate recorder before locking the job",
    )
    .await;

    timeout(
        Duration::from_secs(3),
        sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
            .bind(promoted_job_id)
            .fetch_one(&mut *recorder_tx),
    )
    .await
    .expect("recorder job lock must not deadlock with retention")
    .expect("recorder must lock the promoted job before retention");
    recorder_tx
        .rollback()
        .await
        .expect("release recorder intent and job locks");

    timeout(Duration::from_secs(3), retention)
        .await
        .expect("retention must finish after the recorder releases its locks")
        .expect("retention task must not panic")
        .expect("retention must commit without a deadlock victim");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn exact_retention_rejects_stale_transaction_snapshots_before_locking() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_retention_isolation", 2).await;
    record_postgres_server_version(&pool, "intent retention isolation regression").await;

    let mut retention_tx = pool.begin().await.expect("begin exact retention");
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *retention_tx)
        .await
        .expect("set stale-snapshot isolation");

    let error =
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[Uuid::now_v7()])
            .await
            .expect_err("exact retention must reject stale transaction snapshots");
    let runledger_postgres::Error::QueryError(query_error) = error else {
        panic!("expected exact retention isolation query error");
    };
    assert_eq!(
        query_error.code(),
        "job.intent_retention_unsupported_isolation"
    );
    assert_eq!(
        query_error.client_message(),
        "Job enqueue intent retention requires READ COMMITTED transaction isolation."
    );
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&mut *retention_tx)
            .await
            .expect("isolation rejection must leave the caller transaction usable"),
        1
    );

    retention_tx
        .rollback()
        .await
        .expect("rollback rejected exact retention");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn exact_retention_validates_its_domain_batch_limit() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_enqueue_intent_retention_batch_limit", 2).await;
    record_postgres_server_version(&pool, "intent retention batch validation").await;
    let job_ids = (0..=1_000).map(|_| Uuid::now_v7()).collect::<Vec<_>>();

    let mut boundary_tx = pool.begin().await.expect("begin boundary retention");
    assert_eq!(
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut boundary_tx, &job_ids[..1_000])
            .await
            .expect("one thousand retention IDs must be accepted"),
        0
    );
    boundary_tx
        .rollback()
        .await
        .expect("rollback boundary retention");

    let mut oversized_tx = pool.begin().await.expect("begin oversized retention");
    let error = delete_promoted_job_enqueue_intents_for_jobs_tx(&mut oversized_tx, &job_ids)
        .await
        .expect_err("one thousand and one retention IDs must be rejected");
    let runledger_postgres::Error::QueryError(query_error) = error else {
        panic!("expected retention batch validation query error");
    };
    assert_eq!(query_error.code(), "job.intent_retention_batch_too_large");
    assert_eq!(
        query_error.client_message(),
        "Job enqueue intent retention batch must contain at most 1,000 job IDs."
    );
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&mut *oversized_tx)
            .await
            .expect("local validation must leave caller transaction usable"),
        1
    );
    oversized_tx
        .rollback()
        .await
        .expect("rollback oversized retention");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn retention_cleanup_serializes_concurrent_promotion() {
    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_retention_promotion_race",
        6,
        "intent retention/promotion lock regression",
    )
    .await;

    let payload = json!({"event": "retention-promotion-race"});
    let recorded = record_intent(&pool, &payload, "retention-race-key").await;
    let old_job_id = enqueue_job(
        &pool,
        &support::keyed_test_job(JOB_TYPE, &payload, "retention-race-key"),
    )
    .await
    .expect("enqueue existing job before retention race");

    let mut retention_tx = pool.begin().await.expect("begin retention transaction");
    assert_eq!(
        delete_promoted_job_enqueue_intents_for_jobs_tx(&mut retention_tx, &[old_job_id])
            .await
            .expect("clean promoted intents and lock retained job"),
        0
    );

    let promotion = spawn_promotion(&pool, 1);

    wait_for_lock(
        &pool,
        &["%runledger:lock_job_enqueue_intent_promotion%"],
        "promotion should wait on the retention fence",
    )
    .await;

    assert_eq!(
        sqlx::query("DELETE FROM job_queue WHERE id = $1")
            .bind(old_job_id)
            .execute(&mut *retention_tx)
            .await
            .expect("delete pre-locked existing job")
            .rows_affected(),
        1
    );
    retention_tx
        .commit()
        .await
        .expect("commit retention transaction");

    let report = timeout(Duration::from_secs(2), promotion)
        .await
        .expect("promotion must not deadlock with retention")
        .expect("promotion task must not panic")
        .expect("promotion should resume after retention");
    assert_eq!(report.inserted_jobs, 1);
    assert_eq!(report.retry_deferred, 0);
    assert_eq!(report.total_promoted, 1);

    let promoted = require_intent(&pool, None, recorded.intent_id).await;
    assert_eq!(promoted.status(), JobEnqueueIntentStatus::Promoted);
    assert_ne!(
        promoted.promoted_job_id().expect("replacement job id"),
        old_job_id
    );

    teardown_ephemeral_pool(pool, database).await;
}

async fn prepare_inverse_retention_order(pool: &PgPool, payload: &Value) -> (Uuid, Uuid) {
    let job_a = enqueue_job(
        pool,
        &support::keyed_test_job(JOB_TYPE, payload, "inverse-order-a"),
    )
    .await
    .expect("enqueue first inverse-order job");
    let job_b = enqueue_job(
        pool,
        &support::keyed_test_job(JOB_TYPE, payload, "inverse-order-b"),
    )
    .await
    .expect("enqueue second inverse-order job");
    let (low_job_id, low_key, high_job_id, high_key) = if job_a < job_b {
        (job_a, "inverse-order-a", job_b, "inverse-order-b")
    } else {
        (job_b, "inverse-order-b", job_a, "inverse-order-a")
    };

    let high_intent = record_intent(pool, payload, high_key).await;
    let low_intent = record_intent(pool, payload, low_key).await;
    sqlx::query(
        "UPDATE job_enqueue_intents
         SET created_at = CASE
             WHEN id = $1 THEN now() - interval '2 seconds'
             ELSE now() - interval '1 second'
         END
         WHERE id = ANY($2::uuid[])",
    )
    .bind(high_intent.intent_id)
    .bind([high_intent.intent_id, low_intent.intent_id])
    .execute(pool)
    .await
    .expect("force inverse intent promotion order");

    sqlx::query(
        "CREATE FUNCTION block_inverse_intent_promotion() RETURNS trigger
         LANGUAGE plpgsql AS $function$
         BEGIN
             IF NEW.status = 'PROMOTED' THEN
                 PERFORM pg_advisory_xact_lock(8247619704687260532);
             END IF;
             RETURN NEW;
         END
         $function$",
    )
    .execute(pool)
    .await
    .expect("create inverse-order promotion blocker function");
    sqlx::query(
        "CREATE TRIGGER trg_block_inverse_intent_promotion
         BEFORE UPDATE ON job_enqueue_intents
         FOR EACH ROW
         EXECUTE FUNCTION block_inverse_intent_promotion()",
    )
    .execute(pool)
    .await
    .expect("create inverse-order promotion blocker trigger");

    (low_job_id, high_job_id)
}

#[tokio::test]
async fn inverse_existing_job_order_is_serialized_with_retention() {
    const PROMOTION_BLOCKER_LOCK: i64 = 0x7275_6e6c_7465_7374;

    let (pool, database) = setup_job_pool(
        "postgres_enqueue_intent_inverse_retention_order",
        8,
        "inverse intent retention lock characterization",
    )
    .await;
    let payload = json!({"event": "inverse-retention-order"});
    let (low_job_id, high_job_id) = prepare_inverse_retention_order(&pool, &payload).await;

    let mut blocker_tx = pool.begin().await.expect("begin promotion blocker");
    let blocker_pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker_tx)
        .await
        .expect("load promotion blocker pid");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(PROMOTION_BLOCKER_LOCK)
        .execute(&mut *blocker_tx)
        .await
        .expect("lock promotion trigger blocker");

    let promotion = spawn_promotion(&pool, 2);

    wait_for_activity(
        "promotion must hold the high job while blocked by the trigger",
        || {
            sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1
                    FROM pg_stat_activity activity
                    WHERE $1 = ANY(pg_blocking_pids(activity.pid))
                      AND activity.query LIKE '%UPDATE job_enqueue_intents%'
                 )",
            )
            .bind(blocker_pid)
            .fetch_one(&pool)
        },
    )
    .await;

    let retention_pool = pool.clone();
    let (retention_pid_tx, retention_pid_rx) = tokio::sync::oneshot::channel();
    let retention = tokio::spawn(async move {
        let mut retention_tx = retention_pool
            .begin()
            .await
            .expect("begin inverse-order retention");
        let retention_pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
            .fetch_one(&mut *retention_tx)
            .await
            .expect("load inverse-order retention pid");
        retention_pid_tx
            .send(retention_pid)
            .expect("publish inverse-order retention pid");

        delete_promoted_job_enqueue_intents_for_jobs_tx(
            &mut retention_tx,
            &[low_job_id, high_job_id],
        )
        .await?;
        sqlx::query("DELETE FROM job_queue WHERE id = ANY($1::uuid[])")
            .bind([low_job_id, high_job_id])
            .execute(&mut *retention_tx)
            .await
            .expect("delete inverse-order retained jobs");
        retention_tx
            .commit()
            .await
            .expect("commit inverse-order retention");
        Ok::<(), runledger_postgres::Error>(())
    });
    let retention_pid = timeout(Duration::from_secs(2), retention_pid_rx)
        .await
        .expect("retention must publish its backend pid")
        .expect("retention pid sender must remain alive");

    wait_for_activity(
        "retention must wait on promotion before locking either job",
        || {
            sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1
                    FROM pg_stat_activity
                    WHERE pid = $1
                      AND wait_event_type = 'Lock'
                      AND query LIKE '%runledger:lock_job_enqueue_intent_retention%'
                 )",
            )
            .bind(retention_pid)
            .fetch_one(&pool)
        },
    )
    .await;

    blocker_tx
        .rollback()
        .await
        .expect("release promotion trigger blocker");
    let (promotion_result, retention_result) = tokio::join!(
        timeout(Duration::from_secs(5), promotion),
        timeout(Duration::from_secs(5), retention),
    );
    let promotion_result = promotion_result
        .expect("promotion must finish after the trigger blocker is released")
        .expect("promotion task must not panic");
    let retention_result = retention_result
        .expect("retention must finish after promotion")
        .expect("retention task must not panic");
    let report = promotion_result.expect("inverse-order promotion should commit");
    retention_result.expect("inverse-order retention should commit");
    assert_eq!(report.existing_jobs, 2);
    assert_eq!(report.retry_deferred, 0);

    teardown_ephemeral_pool(pool, database).await;
}
