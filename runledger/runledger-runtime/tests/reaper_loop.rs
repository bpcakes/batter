#[path = "support/reaper.rs"]
mod fixtures;

use crate::test_leases::{expire_job_lease, expire_job_leases};
use crate::worker_fixture::{persisted_job, worker_config};
use fixtures::{HOOK_JOB_TYPE, controlled_registry, pending_observer, recording_registry};

use crate::test_jobs::{queued_job, register_jobs};

use std::time::Duration;

use runledger_core::jobs::{JobDeadLetterOrigin, JobDeadLetterReason, JobStatus, JobType};
use runledger_postgres::jobs::{
    JobQueueRecord, JobRunningUpdate, claim_jobs_for_types, claim_prestart_jobs_for_types,
    enqueue_job, mark_job_running,
};
use runledger_runtime::config::JobsConfig;
use runledger_runtime::observer::{
    JobLeaseReapedEvent, JobLifecycleObserver, JobLifecycleObservers,
};
use runledger_runtime::reaper::{run_reaper_loop, run_reaper_loop_with_observer};
use runledger_runtime::registry::{JobHandler, JobRegistry};
use serde_json::json;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use runledger_test_support::{
    setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool, teardown_ephemeral_pool,
};

fn reaper_config(reaper_interval: Duration) -> JobsConfig {
    JobsConfig {
        poll_interval: Duration::from_secs(30),
        reaper_interval,
        ..worker_config("runtime-reaper-test")
    }
}

async fn wait_for_status(
    pool: &sqlx::PgPool,
    job_id: sqlx::types::Uuid,
    expected: JobStatus,
    timeout_after: Duration,
) {
    timeout(timeout_after, async {
        loop {
            let persisted = persisted_job(pool, job_id).await;
            if persisted.status == expected {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for job status");
}

#[tokio::test]
async fn run_reaper_loop_reaps_later_batches_while_reaped_observer_is_pending() {
    let (pool, database) = setup_ephemeral_pool("runtime_reaper_observer_nonblocking", 8).await;
    let job_type = JobType::new("jobs.test.reaper.observer.pending");

    register_jobs(&pool, &[job_type], 3, 30).await;

    let first_job_id = enqueue_job(
        &pool,
        &queued_job(
            job_type,
            &json!({"kind":"observer-nonblocking", "index": 1}),
        ),
    )
    .await
    .expect("enqueue first job");
    let second_job_id = enqueue_job(
        &pool,
        &queued_job(
            job_type,
            &json!({"kind":"observer-nonblocking", "index": 2}),
        ),
    )
    .await
    .expect("enqueue second job");

    let claimed = claim_jobs_for_types(
        &pool,
        "reaper-observer-nonblocking-worker",
        60,
        2,
        &[job_type],
    )
    .await
    .expect("claim jobs for reaper observer nonblocking test");
    assert_eq!(claimed.len(), 2);

    expire_job_leases(&pool, &[first_job_id, second_job_id]).await;

    let (observers, observer) = pending_observer();
    let config = reaper_config(Duration::from_millis(10));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut task = tokio::spawn(run_reaper_loop_with_observer(
        pool.clone(),
        JobRegistry::new(),
        config,
        shutdown_rx,
        observers,
    ));

    timeout(Duration::from_secs(2), observer.wait_for_starts(1))
        .await
        .expect("timed out waiting for reaped observer");
    assert_eq!(observer.active(), 1);

    wait_for_status(
        &pool,
        second_job_id,
        JobStatus::Pending,
        Duration::from_secs(2),
    )
    .await;
    assert!(
        observer.active() > 0,
        "later reaper batches should run while the earlier reaped observer callback is still active"
    );

    shutdown_tx
        .send(true)
        .expect("shutdown receiver should still be active");
    timeout(Duration::from_secs(2), &mut task)
        .await
        .expect("reaper loop should exit after shutdown")
        .expect("reaper loop joins cleanly");
    assert_eq!(observer.active(), 0);

    teardown_ephemeral_pool(pool, database).await;
}

async fn expire_running_job(pool: &sqlx::PgPool, lease_owner: &str, kind: &str) -> JobQueueRecord {
    let job_type = JobType::new(HOOK_JOB_TYPE);
    register_jobs(pool, &[job_type], 1, 30).await;
    let job_id = enqueue_job(pool, &queued_job(job_type, &json!({ "kind": kind })))
        .await
        .expect("enqueue hook job");
    let mut claimed = claim_jobs_for_types(pool, lease_owner, 60, 1, &[job_type])
        .await
        .expect("claim hook job");
    assert_eq!(claimed.len(), 1);
    let job = claimed.pop().expect("claimed job");
    assert_eq!(job.id, job_id);
    assert_eq!(job.worker_id.as_deref(), Some(lease_owner));

    mark_job_running(
        pool,
        job.id,
        job.run_number,
        job.attempt,
        lease_owner,
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        },
    )
    .await
    .expect("persist running stage before expiring lease");

    expire_job_lease(pool, job_id).await;
    job
}

#[tokio::test]
async fn run_reaper_loop_shutdown_waits_for_inflight_terminal_hook_delivery() {
    let (pool, database) = setup_ephemeral_pool("runtime_reaper_hook_delivery", 8).await;

    let job = expire_running_job(
        &pool,
        "reaper-hook-shutdown-persist-worker",
        "hook-shutdown-persist",
    )
    .await;
    let (registry, hook) = controlled_registry();

    let config = reaper_config(Duration::from_secs(5));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(run_reaper_loop(pool.clone(), registry, config, shutdown_rx));

    wait_for_status(
        &pool,
        job.id,
        JobStatus::DeadLettered,
        Duration::from_secs(3),
    )
    .await;
    shutdown_tx.send(true).expect("reaper still awaiting hook");

    timeout(Duration::from_secs(2), hook.started.notified())
        .await
        .expect("terminal hook must start for the committed batch during shutdown");
    assert_eq!(hook.starts(), 1);
    assert_eq!(hook.completions(), 0);
    hook.release();

    timeout(Duration::from_secs(2), task)
        .await
        .expect("reaper loop should exit after inflight hook completes")
        .expect("reaper loop joins cleanly");

    assert_eq!(
        hook.completions(),
        1,
        "shutdown must not drop terminal hook delivery for already reaped jobs"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn run_reaper_loop_dead_letter_hook_carries_the_durable_attempts_worker_identity() {
    let (pool, database) = setup_ephemeral_pool("runtime_reaper_hook_identity", 8).await;
    let lease_owner = "reaper-hook-identity-worker";
    let claimed_job = expire_running_job(&pool, lease_owner, "hook-identity").await;
    let job_id = claimed_job.id;

    let (registry, mut deliveries) = recording_registry();
    let config = reaper_config(Duration::from_secs(5));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task = tokio::spawn(run_reaper_loop(pool.clone(), registry, config, shutdown_rx));

    let (context, dead_letter) = timeout(Duration::from_secs(3), deliveries.recv())
        .await
        .expect("timed out waiting for the reaper dead-letter hook")
        .expect("handler stopped before delivering the reaped lease");

    shutdown_tx
        .send(true)
        .expect("shutdown receiver should still be active");
    timeout(Duration::from_secs(2), task)
        .await
        .expect("reaper loop should exit after shutdown")
        .expect("reaper loop joins cleanly");

    let attempt_worker_id: String = sqlx::query_scalar(
        "SELECT worker_id FROM job_attempts
         WHERE job_id = $1 AND run_number = $2 AND attempt = $3",
    )
    .bind(job_id)
    .bind(context.run_number)
    .bind(context.attempt)
    .fetch_one(&pool)
    .await
    .expect("load the durable attempt's worker id");

    assert_eq!(
        context.worker_id, attempt_worker_id,
        "reaper hook context must carry the worker recorded on the durable attempt row"
    );
    assert_eq!(context.worker_id, lease_owner);
    assert_eq!(context.job_id, job_id);
    assert_eq!(context.run_number, claimed_job.run_number);
    assert_eq!(context.attempt, claimed_job.attempt);
    assert_eq!(dead_letter.origin, JobDeadLetterOrigin::Reaper);
    assert_eq!(dead_letter.reason, JobDeadLetterReason::LeaseExpired);

    let persisted = persisted_job(&pool, job_id).await;
    assert_eq!(persisted.status, JobStatus::DeadLettered);
    assert!(
        persisted.worker_id.is_none(),
        "the dead-lettered queue row no longer names an owner, so the hook identity must come from the reaped record"
    );

    teardown_ephemeral_pool(pool, database).await;
}

async fn expire_running_prestart_job(
    pool: &sqlx::PgPool,
    lease_owner: &str,
    kind: &str,
) -> JobQueueRecord {
    let job_type = JobType::new(HOOK_JOB_TYPE);
    register_jobs(pool, &[job_type], 1, 30).await;
    let job_id = enqueue_job(pool, &queued_job(job_type, &json!({ "kind": kind })))
        .await
        .expect("enqueue hook job");
    let mut claimed = claim_prestart_jobs_for_types(pool, lease_owner, 60, 1, &[job_type])
        .await
        .expect("claim prestart hook job");
    assert_eq!(claimed.len(), 1);
    let job = claimed.pop().expect("claimed job");
    assert_eq!(job.id, job_id);

    mark_job_running(
        pool,
        job.id,
        job.run_number,
        job.attempt,
        lease_owner,
        &JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        },
    )
    .await
    .expect("persist running stage before expiring lease");

    expire_job_lease(pool, job_id).await;
    job
}

#[tokio::test]
async fn a_final_attempt_waits_for_the_reaper_that_can_run_its_hook() {
    let (pool, database) = setup_ephemeral_pool("runtime_reaper_foreign_type", 8).await;
    let owned = expire_running_prestart_job(&pool, "crashed-owner", "foreign-type").await;
    let abandoned_type = JobType::new("jobs.test.reaper.abandoned");
    register_jobs(&pool, &[abandoned_type], 1, 30).await;
    let abandoned_id = enqueue_job(&pool, &queued_job(abandoned_type, &json!({})))
        .await
        .expect("enqueue abandoned job");
    let claimed = claim_jobs_for_types(&pool, "retired-owner", 60, 1, &[abandoned_type])
        .await
        .expect("claim abandoned job");
    assert_eq!(claimed.len(), 1);
    sqlx::query(
        "UPDATE job_queue
         SET lease_expires_at = now() - CASE id
             WHEN $1 THEN interval '9 minutes'
             ELSE interval '11 minutes'
         END",
    )
    .bind(owned.id)
    .execute(&pool)
    .await
    .expect("age both leases");

    // One pass sees both leases, so it has passed over the owned one once the other settles.
    let config = JobsConfig {
        claim_batch_size: 2,
        ..reaper_config(Duration::from_secs(30))
    };
    let (stop_foreign, shutdown_rx) = watch::channel(false);
    let foreign = tokio::spawn(run_reaper_loop(
        pool.clone(),
        JobRegistry::new(),
        config.clone(),
        shutdown_rx,
    ));
    wait_for_status(
        &pool,
        abandoned_id,
        JobStatus::DeadLettered,
        Duration::from_secs(3),
    )
    .await;
    stop_foreign.send(true).expect("foreign reaper is running");
    foreign.await.expect("foreign reaper joins");
    assert_eq!(
        persisted_job(&pool, owned.id).await.status,
        JobStatus::Leased
    );

    let (registry, mut deliveries) = recording_registry();
    let (stop_owner, shutdown_rx) = watch::channel(false);
    let owner = tokio::spawn(run_reaper_loop(pool.clone(), registry, config, shutdown_rx));
    let (context, _) = timeout(Duration::from_secs(3), deliveries.recv())
        .await
        .expect("timed out waiting for the owner's dead-letter hook")
        .expect("handler stopped before delivering the reaped lease");
    assert_eq!(context.job_id, owned.id);
    stop_owner.send(true).expect("owner reaper is running");
    owner.await.expect("owner reaper joins");
    assert!(deliveries.try_recv().is_err(), "the hook runs once");

    teardown_ephemeral_pool(pool, database).await;
}
