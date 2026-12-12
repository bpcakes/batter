mod support;

use std::time::Duration;

use runledger_core::jobs::JobFailureKind;
use runledger_postgres::jobs::{
    JobContinuationUpdate, JobFailureUpdate, claim_prestart_jobs,
    complete_job_continuation_for_lease, complete_job_failure_for_lease,
    complete_job_success_for_lease, release_unstarted_job_claim,
};
use runledger_postgres::{Error, QueryErrorCategory, QueryErrorKind};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::time::{Instant, timeout};

use support::{claim_one_job, enqueue_test_job, register_test_job_definition};

const JOB_TYPE: &str = "jobs.test.lifecycle_completion_timeout";

fn assert_lock_timeout_error(error: Error) {
    match error {
        Error::QueryError(query_error) => {
            assert_eq!(query_error.category(), QueryErrorCategory::Internal);
            assert_eq!(
                query_error.kind(),
                Some(QueryErrorKind::PostgresLockNotAvailable)
            );
            assert_eq!(query_error.sqlstate(), Some("55P03"));
        }
        other => panic!("expected lock-timeout query error, got {other:?}"),
    }
}

async fn enqueue_and_claim(pool: &PgPool, worker_id: &str) -> runledger_postgres::jobs::ClaimedJob {
    enqueue_test_job(pool, JOB_TYPE, None, &json!({"worker_id": worker_id})).await;
    claim_one_job(pool, worker_id).await
}

async fn lock_job_row<'a>(
    pool: &'a PgPool,
    job_id: sqlx::types::Uuid,
) -> sqlx::Transaction<'a, sqlx::Postgres> {
    let mut blocker = pool.begin().await.expect("begin job-row blocker");
    sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(job_id)
        .fetch_one(&mut *blocker)
        .await
        .expect("hold job row lock");
    blocker
}

#[tokio::test]
async fn unstarted_claim_release_row_lock_wait_preserves_stricter_database_timeout() {
    let (pool, database) = setup_ephemeral_pool("postgres_unstarted_release_timeout", 4).await;
    let server_version = sqlx::query_scalar::<_, String>("SHOW server_version")
        .fetch_one(&pool)
        .await
        .expect("read PostgreSQL server_version");
    let server_version_num =
        sqlx::query_scalar::<_, i32>("SELECT current_setting('server_version_num')::int")
            .fetch_one(&pool)
            .await
            .expect("read PostgreSQL server_version_num");
    eprintln!(
        "unstarted release timeout regression PostgreSQL server_version={server_version}, \
         server_version_num={server_version_num}"
    );
    register_test_job_definition(&pool, JOB_TYPE).await;

    enqueue_test_job(
        &pool,
        JOB_TYPE,
        None,
        &json!({"worker_id": "worker-unstarted-release-timeout"}),
    )
    .await;
    let claimed = claim_prestart_jobs(&pool, "worker-unstarted-release-timeout", 30, 1)
        .await
        .expect("claim unstarted job")
        .pop()
        .expect("one unstarted job should be claimable");
    let release_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("connect unstarted release pool");
    sqlx::query("SET SESSION lock_timeout = '100ms'")
        .execute(&release_pool)
        .await
        .expect("set strict unstarted release lock timeout");

    let blocker = lock_job_row(&pool, claimed.id).await;
    let error = timeout(
        Duration::from_secs(2),
        release_unstarted_job_claim(
            &release_pool,
            claimed.identity(),
            "TEST_RELEASE_LOCK_TIMEOUT",
            0,
        ),
    )
    .await
    .expect("unstarted claim release lock wait should be bounded")
    .expect_err("unstarted claim release should report lock timeout");
    assert_lock_timeout_error(error);

    blocker
        .rollback()
        .await
        .expect("release unstarted claim blocker");
    release_pool.close().await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn completion_row_lock_wait_uses_default_five_second_cap() {
    let (pool, database) = setup_ephemeral_pool("postgres_default_completion_timeout", 4).await;
    let server_version = sqlx::query_scalar::<_, String>("SHOW server_version")
        .fetch_one(&pool)
        .await
        .expect("read PostgreSQL server_version");
    let server_version_num =
        sqlx::query_scalar::<_, i32>("SELECT current_setting('server_version_num')::int")
            .fetch_one(&pool)
            .await
            .expect("read PostgreSQL server_version_num");
    eprintln!(
        "default completion timeout regression PostgreSQL server_version={server_version}, \
         server_version_num={server_version_num}"
    );
    register_test_job_definition(&pool, JOB_TYPE).await;

    let claimed = enqueue_and_claim(&pool, "worker-default-completion-timeout").await;
    let completion_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("connect default completion pool");
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW lock_timeout")
            .fetch_one(&completion_pool)
            .await
            .expect("read default completion lock timeout"),
        "0"
    );

    let blocker = lock_job_row(&pool, claimed.id).await;
    let started = Instant::now();
    let error = timeout(
        Duration::from_secs(7),
        complete_job_success_for_lease(&completion_pool, claimed.identity(), None),
    )
    .await
    .expect("default completion lock cap must beat the test guard")
    .expect_err("blocked completion should report the default lock timeout");
    let elapsed = started.elapsed();
    assert_lock_timeout_error(error);
    assert!(
        elapsed >= Duration::from_millis(4_500),
        "default completion lock timeout fired too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(7),
        "default completion lock timeout did not cap the wait: {elapsed:?}"
    );

    blocker
        .rollback()
        .await
        .expect("release default completion blocker");
    completion_pool.close().await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn completion_row_lock_waits_preserve_stricter_database_timeout() {
    let (pool, database) = setup_ephemeral_pool("postgres_completion_timeouts", 4).await;
    let server_version = sqlx::query_scalar::<_, String>("SHOW server_version")
        .fetch_one(&pool)
        .await
        .expect("read PostgreSQL server_version");
    let server_version_num =
        sqlx::query_scalar::<_, i32>("SELECT current_setting('server_version_num')::int")
            .fetch_one(&pool)
            .await
            .expect("read PostgreSQL server_version_num");
    eprintln!(
        "completion timeout regression PostgreSQL server_version={server_version}, \
         server_version_num={server_version_num}"
    );
    register_test_job_definition(&pool, JOB_TYPE).await;

    let success = enqueue_and_claim(&pool, "worker-completion-timeout-success").await;
    let failure = enqueue_and_claim(&pool, "worker-completion-timeout-failure").await;
    let continuation = enqueue_and_claim(&pool, "worker-completion-timeout-continuation").await;

    let completion_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("connect completion pool");
    sqlx::query("SET SESSION lock_timeout = '100ms'")
        .execute(&completion_pool)
        .await
        .expect("set strict completion lock timeout");

    let success_blocker = lock_job_row(&pool, success.id).await;
    let success_error = timeout(
        Duration::from_secs(2),
        complete_job_success_for_lease(&completion_pool, success.identity(), None),
    )
    .await
    .expect("success completion lock wait should be bounded")
    .expect_err("success completion should report lock timeout");
    assert_lock_timeout_error(success_error);
    success_blocker
        .rollback()
        .await
        .expect("release success blocker");

    let failure_blocker = lock_job_row(&pool, failure.id).await;
    let failure_update = JobFailureUpdate::new(
        JobFailureKind::Retryable,
        "job.test.completion_timeout",
        "completion timeout regression",
        Some(1_000),
    );
    let failure_error = timeout(
        Duration::from_secs(2),
        complete_job_failure_for_lease(&completion_pool, failure.identity(), &failure_update),
    )
    .await
    .expect("failure completion lock wait should be bounded")
    .expect_err("failure completion should report lock timeout");
    assert_lock_timeout_error(failure_error);
    failure_blocker
        .rollback()
        .await
        .expect("release failure blocker");

    let continuation_blocker = lock_job_row(&pool, continuation.id).await;
    let continuation_error = timeout(
        Duration::from_secs(2),
        complete_job_continuation_for_lease(
            &completion_pool,
            continuation.identity(),
            &JobContinuationUpdate {
                delay: Duration::ZERO,
                progress_done: None,
                progress_total: None,
                checkpoint: None,
            },
        ),
    )
    .await
    .expect("continuation completion lock wait should be bounded")
    .expect_err("continuation completion should report lock timeout");
    assert_lock_timeout_error(continuation_error);
    continuation_blocker
        .rollback()
        .await
        .expect("release continuation blocker");

    completion_pool.close().await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn completion_restores_caller_timeouts_after_job_row_acquisition() {
    let (pool, database) = setup_ephemeral_pool("postgres_completion_timeout_scope", 4).await;
    let server_version = sqlx::query_scalar::<_, String>("SHOW server_version")
        .fetch_one(&pool)
        .await
        .expect("read PostgreSQL server_version");
    let server_version_num =
        sqlx::query_scalar::<_, i32>("SELECT current_setting('server_version_num')::int")
            .fetch_one(&pool)
            .await
            .expect("read PostgreSQL server_version_num");
    eprintln!(
        "completion timeout scope regression PostgreSQL server_version={server_version}, \
         server_version_num={server_version_num}"
    );
    register_test_job_definition(&pool, JOB_TYPE).await;

    for statement in [
        "CREATE TABLE runledger_test_completion_timeout_observations (
            lock_timeout text NOT NULL,
            transaction_timeout text NOT NULL
         )",
        "CREATE FUNCTION runledger_test_observe_completion_timeouts()
         RETURNS trigger
         LANGUAGE plpgsql
         AS $$
         BEGIN
             INSERT INTO runledger_test_completion_timeout_observations (
                 lock_timeout,
                 transaction_timeout
             )
             VALUES (
                 current_setting('lock_timeout'),
                 current_setting('transaction_timeout')
             );
             RETURN NEW;
         END;
         $$",
        "CREATE TRIGGER runledger_test_observe_completion_timeouts
         AFTER UPDATE OF finished_at ON job_attempts
         FOR EACH ROW
         WHEN (NEW.finished_at IS NOT NULL)
         EXECUTE FUNCTION runledger_test_observe_completion_timeouts()",
    ] {
        sqlx::query(statement)
            .execute(&pool)
            .await
            .expect("install completion timeout observation trigger");
    }

    let success = enqueue_and_claim(&pool, "worker-completion-timeout-scope-success").await;
    let failure = enqueue_and_claim(&pool, "worker-completion-timeout-scope-failure").await;
    let continuation =
        enqueue_and_claim(&pool, "worker-completion-timeout-scope-continuation").await;
    let completion_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("connect timeout-scope completion pool");
    sqlx::query(
        "SELECT
            set_config('lock_timeout', '1min', false),
            set_config('transaction_timeout', '2min', false)",
    )
    .execute(&completion_pool)
    .await
    .expect("set caller completion timeouts");

    complete_job_success_for_lease(&completion_pool, success.identity(), None)
        .await
        .expect("complete job after scoped row-lock timeout");

    let failure_update = JobFailureUpdate::new(
        JobFailureKind::Retryable,
        "job.test.completion_timeout_scope",
        "completion timeout scope regression",
        Some(1_000),
    );
    complete_job_failure_for_lease(&completion_pool, failure.identity(), &failure_update)
        .await
        .expect("fail job after scoped row-lock timeout");

    complete_job_continuation_for_lease(
        &completion_pool,
        continuation.identity(),
        &JobContinuationUpdate {
            delay: Duration::ZERO,
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        },
    )
    .await
    .expect("continue job after scoped row-lock timeout");

    let (observed, unexpected) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT
            count(*) FILTER (
                WHERE lock_timeout = '1min'
                  AND transaction_timeout = '2min'
            ),
            count(*) FILTER (
                WHERE lock_timeout <> '1min'
                   OR transaction_timeout <> '2min'
            )
         FROM runledger_test_completion_timeout_observations",
    )
    .fetch_one(&pool)
    .await
    .expect("read downstream completion timeout settings");
    assert_eq!(observed, 3);
    assert_eq!(unexpected, 0);

    completion_pool.close().await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn release_timeout_bounds_resource_and_workflow_locks_through_rollback() {
    let (pool, database) = setup_ephemeral_pool("release_resource_wait", 3).await;
    register_test_job_definition(&pool, JOB_TYPE).await;
    let id = enqueue_test_job(&pool, JOB_TYPE, None, &json!({})).await;
    sqlx::query("UPDATE job_queue SET execution_resource_key = 'shared' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .expect("set job resource");
    sqlx::query(
        "WITH run AS (INSERT INTO workflow_runs (workflow_type) VALUES ('flow') RETURNING id)
         INSERT INTO workflow_steps (workflow_run_id, step_key, status, job_type, job_id,
                                     priority, max_attempts, timeout_seconds, stage)
         SELECT id, 'step', 'ENQUEUED', $2, $1, 100, 3, 300, 'queued' FROM run",
    )
    .bind(id)
    .bind(JOB_TYPE)
    .execute(&pool)
    .await
    .expect("link job to an enqueued workflow step");
    let claim = claim_prestart_jobs(&pool, "worker", 60, 1)
        .await
        .expect("claim job")
        .remove(0);
    let release_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database.url())
        .await
        .expect("release pool");
    sqlx::query("SET lock_timeout = 0")
        .execute(&release_pool)
        .await
        .expect("disable caller cap");
    for blocker in [
        "SELECT job_id FROM job_execution_resource_claims WHERE job_id = $1 FOR UPDATE",
        "SELECT job_id FROM workflow_steps WHERE job_id = $1 AND status = 'RUNNING' FOR UPDATE",
    ] {
        let mut holder = pool.begin().await.expect("begin blocker");
        sqlx::query(blocker)
            .bind(id)
            .fetch_one(&mut *holder)
            .await
            .expect("hold release dependency");
        let result = timeout(
            Duration::from_secs(10),
            release_unstarted_job_claim(&release_pool, claim.identity(), "LOCK_WAIT", 0),
        )
        .await;
        holder.rollback().await.expect("release blocker");
        assert_lock_timeout_error(
            result
                .expect("release must cap each lock wait")
                .expect_err("held lock"),
        );
        let restored: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM job_execution_resource_claims WHERE job_id = $1)",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("read resource reservation after rollback");
        assert!(restored, "rollback preserves the resource reservation");
    }
    release_unstarted_job_claim(&release_pool, claim.identity(), "RESOURCE_FREE", 0)
        .await
        .expect("rollback preserved the claim for release");
    release_pool.close().await;
    teardown_ephemeral_pool(pool, database).await;
}
