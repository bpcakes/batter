//! A claim's identity is refused once the same worker has claimed the job again.
//!
//! Releasing a claim before it starts lowers its attempt. A reclaim by the same
//! worker then repeats the job, run, attempt and worker, and only the claim
//! generation differs. Every function that takes an identity must refuse the
//! earlier one and change nothing. Each refusal has a control: the same call
//! succeeds with the current identity. The control also fails if a statement
//! compares the generation with the wrong parameter.

use std::time::Duration;

use runledger_core::jobs::JobFailureKind;
use runledger_postgres::jobs::{
    ClaimedJob, JobCompletionUpdate, JobContinuationUpdate, JobFailureUpdate, JobLeaseIdentity,
    JobOrdinaryProgressUpdate, JobRunningUpdate, claim_prestart_jobs,
    complete_job_continuation_for_lease, complete_job_continuation_with_outcome_for_lease,
    complete_job_failure_for_lease, complete_job_failure_with_outcome_for_lease,
    complete_job_success_for_lease, complete_job_success_with_outcome_for_lease,
    heartbeat_job_for_lease, mark_job_running_for_lease, reap_expired_leases_with_diagnostics,
    release_unstarted_job_claim, update_job_ordinary_progress_for_lease,
};
#[allow(
    deprecated,
    reason = "the remaining deprecated entry point must refuse a stale identity too"
)]
use runledger_postgres::jobs::{JobProgressUpdate, update_job_progress_for_lease};
use runledger_postgres::{DbPool, Error, Result};
use runledger_test_support::{setup_ephemeral_pool, teardown_ephemeral_pool};
use serde_json::{Value, json};
use sqlx::types::Uuid;

mod support;

const JOB_TYPE: &str = "jobs.test.claim_identity";
const WORKER: &str = "stable-worker-id";
const OWNER_MISMATCH: &str = "job.lease_owner_mismatch";
const RELEASE_NOT_APPLICABLE: &str = "job.unstarted_claim_release_not_applicable";

/// How the first claim returned to the queue before it started.
#[derive(Clone, Copy, Debug)]
enum ReleasedBy {
    Reaper,
    Worker,
}

/// Every public lifecycle write that takes a lease identity. Failure appears
/// with each disposition because each has its own settlement statement.
#[derive(Clone, Copy, Debug)]
enum Write {
    Heartbeat,
    MarkRunning,
    OrdinaryProgress,
    StageProgress,
    Success,
    SuccessWithOutcome,
    RetryableFailure,
    TerminalFailure,
    FailureWithOutcome,
    Continuation,
    ContinuationWithOutcome,
    ReleaseUnstarted,
}

impl Write {
    const ALL: [Self; 12] = [
        Self::Heartbeat,
        Self::MarkRunning,
        Self::OrdinaryProgress,
        Self::StageProgress,
        Self::Success,
        Self::SuccessWithOutcome,
        Self::RetryableFailure,
        Self::TerminalFailure,
        Self::FailureWithOutcome,
        Self::Continuation,
        Self::ContinuationWithOutcome,
        Self::ReleaseUnstarted,
    ];

    const fn refusal(self) -> &'static str {
        match self {
            Self::ReleaseUnstarted => RELEASE_NOT_APPLICABLE,
            _ => OWNER_MISMATCH,
        }
    }

    /// The job's status after the write succeeds. A changed row elsewhere is
    /// not enough: dead-lettering ignores its UPDATE's row count, so it can
    /// write its audit rows and still leave the job `LEASED`.
    const fn settled_status(self) -> &'static str {
        match self {
            Self::Heartbeat | Self::MarkRunning | Self::OrdinaryProgress | Self::StageProgress => {
                "LEASED"
            }
            Self::Success | Self::SuccessWithOutcome => "SUCCEEDED",
            Self::TerminalFailure => "DEAD_LETTERED",
            Self::RetryableFailure
            | Self::FailureWithOutcome
            | Self::Continuation
            | Self::ContinuationWithOutcome
            | Self::ReleaseUnstarted => "PENDING",
        }
    }

    #[allow(
        deprecated,
        reason = "the remaining deprecated entry point must refuse a stale identity too"
    )]
    async fn call(self, pool: &DbPool, lease: JobLeaseIdentity<'_>) -> Result<()> {
        let failure =
            |kind| JobFailureUpdate::new(kind, "job.test.claim_identity", "test failure", Some(1));
        let completion = JobCompletionUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
            output: None,
        };
        let continuation = JobContinuationUpdate {
            delay: Duration::ZERO,
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        };
        match self {
            Self::Heartbeat => heartbeat_job_for_lease(pool, lease, 60).await,
            Self::MarkRunning => {
                let update = JobRunningUpdate {
                    progress_done: None,
                    progress_total: None,
                    checkpoint: None,
                };
                mark_job_running_for_lease(pool, lease, &update).await
            }
            Self::OrdinaryProgress => {
                let update = JobOrdinaryProgressUpdate {
                    progress_done: Some(1),
                    progress_total: Some(2),
                    checkpoint: None,
                };
                update_job_ordinary_progress_for_lease(pool, lease, &update).await
            }
            Self::StageProgress => {
                let update = JobProgressUpdate {
                    stage: None,
                    progress_done: Some(1),
                    progress_total: Some(2),
                    checkpoint: None,
                };
                update_job_progress_for_lease(pool, lease, &update).await
            }
            Self::Success => complete_job_success_for_lease(pool, lease, Some(&completion)).await,
            Self::SuccessWithOutcome => {
                complete_job_success_with_outcome_for_lease(pool, lease, Some(&completion))
                    .await
                    .map(|_| ())
            }
            Self::RetryableFailure => {
                complete_job_failure_for_lease(pool, lease, &failure(JobFailureKind::Retryable))
                    .await
            }
            Self::TerminalFailure => {
                complete_job_failure_for_lease(pool, lease, &failure(JobFailureKind::Terminal))
                    .await
            }
            Self::FailureWithOutcome => complete_job_failure_with_outcome_for_lease(
                pool,
                lease,
                &failure(JobFailureKind::Retryable),
            )
            .await
            .map(|_| ()),
            Self::Continuation => {
                complete_job_continuation_for_lease(pool, lease, &continuation).await
            }
            Self::ContinuationWithOutcome => {
                complete_job_continuation_with_outcome_for_lease(pool, lease, &continuation)
                    .await
                    .map(|_| ())
            }
            Self::ReleaseUnstarted => {
                release_unstarted_job_claim(pool, lease, "TEST_CLAIM_IDENTITY", 0).await
            }
        }
    }
}

async fn claim(pool: &DbPool) -> ClaimedJob {
    let mut claimed = claim_prestart_jobs(pool, WORKER, 60, 10)
        .await
        .expect("claim prestart job");
    assert_eq!(claimed.len(), 1, "exactly one job is claimable");
    claimed.remove(0)
}

async fn expire_lease(pool: &DbPool, job_id: Uuid) {
    sqlx::query(
        "UPDATE job_queue SET lease_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .expect("expire lease");
}

/// Claims a job, returns it unstarted, then claims it again with the same
/// worker. Returns the stale claim and the current one.
async fn reclaim(pool: &DbPool, released_by: ReleasedBy) -> (ClaimedJob, ClaimedJob) {
    let job_id = support::enqueue_test_job(pool, JOB_TYPE, None, &json!({})).await;
    let stale = claim(pool).await;
    assert_eq!(stale.id, job_id);
    match released_by {
        ReleasedBy::Reaper => {
            expire_lease(pool, job_id).await;
            let reaped = reap_expired_leases_with_diagnostics(pool, 1, 1_000)
                .await
                .expect("reap the unstarted lease");
            assert_eq!(reaped.summary.processed, 1);
            assert_eq!(reaped.deferred_row_error_count, 0);
        }
        ReleasedBy::Worker => {
            release_unstarted_job_claim(pool, stale.identity(), "TEST_RELEASE", 0)
                .await
                .expect("the worker releases its own unstarted claim");
        }
    }
    let current = claim(pool).await;
    assert_only_generation_differs(stale.identity(), current.identity());
    (stale, current)
}

/// Without this, a test could pass because another field happened to differ.
fn assert_only_generation_differs(stale: JobLeaseIdentity<'_>, current: JobLeaseIdentity<'_>) {
    assert_eq!(stale.job_id(), current.job_id());
    assert_eq!(stale.run_number(), current.run_number());
    assert_eq!(stale.attempt(), current.attempt());
    assert_eq!(stale.worker_id(), current.worker_id());
    assert_ne!(stale, current, "the claim generation must differ");
}

/// Every persisted row a lifecycle write could change.
async fn durable_state(pool: &DbPool, job_id: Uuid) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'job', (SELECT to_jsonb(q) FROM job_queue q WHERE q.id = $1),
            'attempts', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.id)
                         FROM job_attempts a WHERE a.job_id = $1),
            'events', (SELECT jsonb_agg(to_jsonb(e) ORDER BY e.id)
                       FROM job_events e WHERE e.job_id = $1),
            'dead_letters', (SELECT jsonb_agg(to_jsonb(d)) FROM job_dead_letters d
                             WHERE d.job_id = $1)
         )",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .expect("read durable state")
}

fn assert_refused(result: Result<()>, code: &str, context: &str) {
    match result {
        Err(Error::QueryError(error)) => assert_eq!(error.code(), code, "{context}"),
        other => panic!("{context}: expected {code}, got {other:?}"),
    }
}

async fn assert_every_write_refuses_the_stale_claim(database_name: &str, released_by: ReleasedBy) {
    let (pool, database) = setup_ephemeral_pool(database_name, 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;

    for write in Write::ALL {
        let context = format!("{write:?} after release by {released_by:?}");
        let (stale, current) = reclaim(&pool, released_by).await;
        let before = durable_state(&pool, current.id).await;

        assert_refused(
            write.call(&pool, stale.identity()).await,
            write.refusal(),
            &context,
        );
        assert_eq!(
            durable_state(&pool, current.id).await,
            before,
            "{context}: a refused write must not change durable state"
        );

        write
            .call(&pool, current.identity())
            .await
            .unwrap_or_else(|error| panic!("{context}: the current claim failed: {error:?}"));
        let after = durable_state(&pool, current.id).await;
        assert_ne!(
            after["job"], before["job"],
            "{context}: the control must change the job row"
        );
        assert_eq!(
            after["job"]["status"],
            write.settled_status(),
            "{context}: the control must leave the job in its settled status"
        );
        sqlx::query("DELETE FROM job_queue WHERE id = $1")
            .bind(current.id)
            .execute(&pool)
            .await
            .expect("remove the job before the next write");
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn every_write_refuses_a_stale_claim_after_a_reaper_release() {
    assert_every_write_refuses_the_stale_claim("claim_identity_reaper", ReleasedBy::Reaper).await;
}

#[tokio::test]
async fn every_write_refuses_a_stale_claim_after_a_worker_release() {
    assert_every_write_refuses_the_stale_claim("claim_identity_worker", ReleasedBy::Worker).await;
}

/// READ COMMITTED rechecks only the locked row after a lock wait, and reads
/// other tables from the statement's original snapshot. The generation is on
/// the job row, so a heartbeat that waited through a release and reclaim still
/// sees the new value.
#[tokio::test]
async fn a_heartbeat_that_waits_through_a_reclaim_sees_the_new_generation() {
    let (pool, database) = setup_ephemeral_pool("claim_identity_lock_wait", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let job_id = support::enqueue_test_job(&pool, JOB_TYPE, None, &json!({})).await;
    let stale = claim(&pool).await;
    let generation = support::claim_generation(&pool, job_id).await;

    let mut holder = pool.begin().await.expect("begin lock holder");
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .expect("read lock holder PID");
    sqlx::query("SELECT 1 FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(job_id)
        .execute(&mut *holder)
        .await
        .expect("hold the job row");

    let heartbeat = {
        let (pool, stale) = (pool.clone(), stale.clone());
        tokio::spawn(async move { heartbeat_job_for_lease(&pool, stale.identity(), 60).await })
    };
    let mut blocked = false;
    for _ in 0..200 {
        blocked = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                            WHERE $1 = ANY(pg_blocking_pids(pid)))",
        )
        .bind(holder_pid)
        .fetch_one(&pool)
        .await
        .expect("inspect blocked sessions");
        if blocked {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(blocked, "the heartbeat must wait for the job row");

    // Release and reclaim commit together, so the waiting heartbeat's first
    // view of the new row is a live lease with the same four fields.
    for statement in [
        "UPDATE job_queue SET status = 'PENDING', attempt = attempt - 1, worker_id = NULL,
             lease_expires_at = NULL, last_heartbeat_at = NULL, started_at = NULL WHERE id = $1",
        "UPDATE job_queue SET status = 'LEASED', attempt = attempt + 1,
             worker_id = 'stable-worker-id', lease_expires_at = now() + interval '60 seconds',
             last_heartbeat_at = now(), started_at = now() WHERE id = $1",
    ] {
        sqlx::query(statement)
            .bind(job_id)
            .execute(&mut *holder)
            .await
            .expect("release and reclaim the job");
    }
    holder.commit().await.expect("commit the reclaim");

    assert_refused(
        heartbeat.await.expect("heartbeat task"),
        OWNER_MISMATCH,
        "heartbeat that waited through a reclaim",
    );
    assert_eq!(
        support::claim_generation(&pool, job_id).await,
        generation + 1
    );
    let (run_number, attempt, worker_id): (i32, i32, String) =
        sqlx::query_as("SELECT run_number, attempt, worker_id FROM job_queue WHERE id = $1")
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .expect("read the reclaimed row");
    let identity = stale.identity();
    assert_eq!(
        (run_number, attempt, worker_id.as_str()),
        (
            identity.run_number(),
            identity.attempt(),
            identity.worker_id()
        ),
        "only the generation may tell the claims apart"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn only_a_claim_advances_the_generation_and_nothing_resets_it() {
    let (pool, database) = setup_ephemeral_pool("claim_identity_generation", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let job_id = support::enqueue_test_job(&pool, JOB_TYPE, None, &json!({})).await;
    assert_eq!(support::claim_generation(&pool, job_id).await, 0);

    let first = claim(&pool).await;
    assert_eq!(support::claim_generation(&pool, job_id).await, 1);
    heartbeat_job_for_lease(&pool, first.identity(), 60)
        .await
        .expect("renew the lease");
    // A statement that writes `status` without changing it is not a claim.
    sqlx::query("UPDATE job_queue SET status = status WHERE id = $1")
        .bind(job_id)
        .execute(&pool)
        .await
        .expect("write the same status");
    assert_eq!(support::claim_generation(&pool, job_id).await, 1);

    release_unstarted_job_claim(&pool, first.identity(), "TEST_RELEASE", 0)
        .await
        .expect("release the first claim");
    assert_eq!(support::claim_generation(&pool, job_id).await, 1);

    let second = claim(&pool).await;
    assert_eq!(support::claim_generation(&pool, job_id).await, 2);
    Write::Continuation
        .call(&pool, second.identity())
        .await
        .expect("continue into the next run");
    assert_eq!(
        support::claim_generation(&pool, job_id).await,
        2,
        "a new run must not reset the generation"
    );

    let third = claim(&pool).await;
    assert_eq!(third.run_number, second.run_number + 1);
    assert_eq!(support::claim_generation(&pool, job_id).await, 3);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn stale_release_does_not_wait_on_the_reclaimed_row() {
    let (pool, database) = setup_ephemeral_pool("stale_release_lock", 3).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let (stale, current) = reclaim(&pool, ReleasedBy::Worker).await;
    let before = durable_state(&pool, current.id).await;
    let mut holder = pool.begin().await.expect("begin holder");
    sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(current.id)
        .fetch_one(&mut *holder)
        .await
        .expect("hold current claim");
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        release_unstarted_job_claim(&pool, stale.identity(), "STALE", 0),
    )
    .await;
    holder.rollback().await.expect("release current claim lock");
    assert_refused(
        result.expect("stale release waited for the current claim"),
        RELEASE_NOT_APPLICABLE,
        "locked reclaim",
    );
    assert_eq!(durable_state(&pool, current.id).await, before);
    release_unstarted_job_claim(&pool, current.identity(), "CURRENT", 0)
        .await
        .expect("current release");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn expired_release_diagnoses_only_its_own_attempt_without_locking() {
    let (pool, database) = setup_ephemeral_pool("expired_release_diagnostic", 3).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let (stale, current) = reclaim(&pool, ReleasedBy::Worker).await;
    expire_lease(&pool, current.id).await;
    sqlx::query("DELETE FROM job_attempts WHERE job_id = $1 AND run_number = $2 AND attempt = $3")
        .bind(current.id)
        .bind(current.run_number)
        .bind(current.attempt())
        .execute(&pool)
        .await
        .expect("remove the current attempt");
    let before = durable_state(&pool, current.id).await;
    let mut holder = pool.begin().await.expect("begin holder");
    sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
        .bind(current.id)
        .fetch_one(&mut *holder)
        .await
        .expect("hold expired claim");
    let (old, exact) = tokio::time::timeout(Duration::from_secs(2), async {
        let old = release_unstarted_job_claim(&pool, stale.identity(), "STALE", 0).await;
        let exact = release_unstarted_job_claim(&pool, current.identity(), "EXPIRED", 0).await;
        (old, exact)
    })
    .await
    .expect("neither diagnostic may wait for the queue lock");
    holder.rollback().await.expect("release queue lock");
    assert_refused(old, RELEASE_NOT_APPLICABLE, "previous generation");
    let Err(Error::QueryError(error)) = exact else {
        panic!("expired exact identity must diagnose its missing attempt: {exact:?}");
    };
    assert_eq!(
        error.lease_decode_error(),
        Some(runledger_postgres::JobLeaseDecodeError::MissingAttemptRow)
    );
    assert_eq!(durable_state(&pool, current.id).await, before);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn release_diagnoses_unreadable_expiry_while_the_queue_row_is_locked() {
    use runledger_postgres::{JobLeaseDecodeError, JobLeaseTimestampField};

    let (pool, database) = setup_ephemeral_pool("release_expiry_range", 3).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let (stale, claimed) = reclaim(&pool, ReleasedBy::Worker).await;
    let id = claimed.id;

    for expiry in ["infinity", "270000-01-01 UTC", "262143-01-01 UTC"] {
        sqlx::query("UPDATE job_queue SET lease_expires_at = $2::text::timestamptz WHERE id = $1")
            .bind(id)
            .bind(expiry)
            .execute(&pool)
            .await
            .expect("seed unreadable expiry");
        let before = durable_state(&pool, id).await;
        let mut holder = pool.begin().await.expect("begin holder");
        sqlx::query("SELECT id FROM job_queue WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *holder)
            .await
            .expect("hold malformed lease");
        let (old, exact) = tokio::time::timeout(Duration::from_secs(2), async {
            let old = release_unstarted_job_claim(&pool, stale.identity(), "STALE", 0).await;
            let exact = release_unstarted_job_claim(&pool, claimed.identity(), "RELEASE", 0).await;
            (old, exact)
        })
        .await
        .expect("neither release may wait for the replacement's row lock");
        holder.rollback().await.expect("release queue lock");
        assert_refused(old, RELEASE_NOT_APPLICABLE, "previous generation");
        let Err(Error::QueryError(error)) = exact else {
            panic!("expected a decode error for {expiry}");
        };
        assert_eq!(
            error.lease_decode_error(),
            Some(JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::LeaseExpiresAt,
            }),
            "{expiry}"
        );
        assert_eq!(durable_state(&pool, id).await, before);
    }

    sqlx::query("UPDATE job_queue SET lease_expires_at = TIMESTAMPTZ '262142-12-31 23:59:59.999999+00' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .expect("seed last decodable microsecond");
    release_unstarted_job_claim(&pool, claimed.identity(), "RELEASE", 0)
        .await
        .expect("the last decodable expiry grants a live release");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_running_claimant_refuses_an_unadvanced_generation_and_rolls_back_the_batch() {
    let (pool, database) = setup_ephemeral_pool("claim_generation_drift", 3).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    let id = support::enqueue_test_job(&pool, JOB_TYPE, None, &json!({})).await;
    let stale = claim(&pool).await;
    release_unstarted_job_claim(&pool, stale.identity(), "RETRY", 0)
        .await
        .expect("release the first claim");
    let companion = support::enqueue_test_job(&pool, JOB_TYPE, None, &json!({})).await;
    let before = durable_state(&pool, id).await;
    let other_before = durable_state(&pool, companion).await;
    sqlx::query("ALTER TABLE job_queue DISABLE TRIGGER trg_job_queue_status_transition")
        .execute(&pool)
        .await
        .expect("disable the generation trigger");

    let result = claim_prestart_jobs(&pool, WORKER, 60, 2).await;
    assert_refused(
        result.map(drop),
        "job.claim_generation_not_advanced",
        "disabled trigger",
    );
    assert_eq!(durable_state(&pool, id).await, before);
    assert_eq!(durable_state(&pool, companion).await, other_before);

    sqlx::query("ALTER TABLE job_queue ENABLE TRIGGER trg_job_queue_status_transition")
        .execute(&pool)
        .await
        .expect("restore the generation trigger");
    let claims = claim_prestart_jobs(&pool, WORKER, 60, 2)
        .await
        .expect("claim both jobs after repair");
    assert_eq!(claims.len(), 2);
    assert_only_generation_differs(
        stale.identity(),
        claims
            .iter()
            .find(|job| job.id == id)
            .expect("find the reclaimed job")
            .identity(),
    );
    assert_refused(
        heartbeat_job_for_lease(&pool, stale.identity(), 60).await,
        OWNER_MISMATCH,
        "repaired trigger",
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn expiry_after_failure_lookup_refuses_retry_and_dead_letter_without_writes() {
    let (pool, database) = setup_ephemeral_pool("failure_write_expiry", 4).await;
    support::register_test_job_definition(&pool, JOB_TYPE).await;
    for write in [Write::RetryableFailure, Write::TerminalFailure] {
        let id = support::enqueue_test_job(&pool, JOB_TYPE, None, &json!({})).await;
        let claimed = claim(&pool).await;
        sqlx::query(
            "UPDATE job_queue SET lease_expires_at = clock_timestamp() + interval '2 seconds'
             WHERE id = $1",
        )
        .bind(id)
        .execute(&pool)
        .await
        .expect("give settlement a short live lease");
        let before = durable_state(&pool, id).await;
        let mut holder = pool.begin().await.expect("begin settlement blocker");
        // SHARE admits the lookup's ROW SHARE lock and blocks only the UPDATE.
        sqlx::query("LOCK TABLE job_queue IN SHARE MODE")
            .execute(&mut *holder)
            .await
            .expect("block queue writes after lookup");
        let writer = pool.clone();
        let task = tokio::spawn(async move { write.call(&writer, claimed.identity()).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (
                        SELECT FROM pg_locks
                        WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
                          AND relation = 'job_queue'::regclass
                          AND mode = 'RowExclusiveLock' AND NOT granted
                     )",
                ).fetch_one(&pool).await.expect("inspect blocked queue writes");
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("the live lookup must reach the queue write");
        sqlx::query(
            "SELECT pg_sleep(GREATEST(0, EXTRACT(EPOCH FROM lease_expires_at - clock_timestamp()))::float8)
             FROM job_queue WHERE id = $1",
        )
            .bind(id).execute(&pool).await.expect("wait for database lease expiry");
        holder.rollback().await.expect("allow the failure write");
        assert_refused(
            task.await.expect("join the failure writer"),
            OWNER_MISMATCH,
            "expiry at failure write",
        );
        assert_eq!(durable_state(&pool, id).await, before);
    }
    teardown_ephemeral_pool(pool, database).await;
}
