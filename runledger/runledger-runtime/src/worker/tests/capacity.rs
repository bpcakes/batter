use crate::test_jobs::{queued_job, register_jobs};
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, sleep, timeout};

use super::super::{WorkerLoop, WorkerLoopControl, run_worker_loop};
use super::{
    FixedHandler, PRE_RUN_JOB, persisted_job, setup_ephemeral_pool, teardown_ephemeral_pool,
    worker_config,
};
use crate::config::JobsConfig;
use crate::observer::JobLifecycleObservers;
use crate::registry::{JobHandler, JobRegistry};
use crate::settlement::TaskRegistry;
use crate::shutdown::{self, ShutdownSignal};
use crate::{RuntimeLoopExit, RuntimeShutdownCause};
use runledger_core::jobs::{JobCompletion, JobContext, JobFailure, JobStatus, JobType};
use runledger_postgres::jobs::enqueue_job;
use serde_json::Value;

mod overtaken_claims;

const UNUSED_LAZY_POOL_URL: &str =
    "postgres://postgres:postgres@127.0.0.1:65535/runledger_worker_capacity_test";

fn capacity_config(max_global_concurrency: usize, poll_interval: Duration) -> JobsConfig {
    JobsConfig {
        poll_interval,
        claim_batch_size: 4,
        max_global_concurrency,
        ..worker_config("worker-capacity-test")
    }
}

fn lazy_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy(UNUSED_LAZY_POOL_URL)
        .expect("construct lazy capacity-test pool")
}

fn worker_with_capacity(max_global_concurrency: usize) -> WorkerLoop {
    let (_, shutdown) = watch::channel(false);
    WorkerLoop::new(
        lazy_pool(),
        JobRegistry::new(),
        capacity_config(max_global_concurrency, Duration::from_millis(10)),
        shutdown,
        JobLifecycleObservers::empty(),
    )
}

fn saturated_worker(shutdown: watch::Receiver<bool>, tasks: TaskRegistry) -> WorkerLoop {
    WorkerLoop::with_tasks(
        lazy_pool(),
        JobRegistry::new(),
        capacity_config(1, Duration::from_secs(60)),
        shutdown,
        JobLifecycleObservers::empty(),
        tasks,
    )
}

async fn enqueue_refill_jobs(pool: &PgPool, jobs: usize) -> Vec<uuid::Uuid> {
    register_jobs(pool, &[PRE_RUN_JOB], 1, 30).await;
    let mut job_ids = Vec::with_capacity(jobs);
    for index in 0..jobs {
        job_ids.push(
            enqueue_job(pool, &queued_job(PRE_RUN_JOB, &json!({ "refill": index })))
                .await
                .expect("enqueue refill job"),
        );
    }
    job_ids
}

#[tokio::test]
async fn join_set_occupancy_is_worker_capacity() {
    let mut worker = worker_with_capacity(2);
    assert_eq!(worker.available_capacity(), 2);

    worker.join_set.spawn(pending());
    assert_eq!(worker.available_capacity(), 1);
    worker.join_set.spawn(pending());
    assert_eq!(worker.available_capacity(), 0);

    worker.join_set.abort_all();
    while worker.join_set.join_next().await.is_some() {}
    assert_eq!(worker.available_capacity(), 2);
}

#[tokio::test]
async fn crashed_job_task_is_drained_and_restores_capacity() {
    let mut worker = worker_with_capacity(1);
    worker
        .join_set
        .spawn(async { panic!("capacity test panic") });
    assert_eq!(worker.available_capacity(), 0);

    for _ in 0..100 {
        worker.drain_finished_tasks();
        if worker.join_set.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }

    assert!(worker.join_set.is_empty());
    assert_eq!(worker.available_capacity(), 1);
}

#[tokio::test]
async fn shutdown_drain_waits_for_join_set_tasks() {
    let mut worker = worker_with_capacity(1);
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let task_started = Arc::clone(&started);
    let task_release = Arc::clone(&release);
    worker.join_set.spawn(async move {
        task_started.notify_one();
        task_release.notified().await;
    });
    started.notified().await;

    let mut drain = tokio::spawn(worker.drain());
    assert!(
        timeout(Duration::from_millis(25), &mut drain)
            .await
            .is_err(),
        "worker drain returned before its JoinSet task completed"
    );

    release.notify_waiters();
    assert_eq!(
        timeout(Duration::from_secs(1), drain)
            .await
            .expect("worker drain should finish after release")
            .expect("worker drain task should not panic"),
        RuntimeLoopExit::Shutdown
    );
}

#[tokio::test(start_paused = true)]
async fn job_exit_at_capacity_wakes_worker_before_poll_interval() {
    let (_shutdown_tx, shutdown) = watch::channel(false);
    let mut worker = saturated_worker(shutdown, TaskRegistry::default());
    worker.join_set.spawn(sleep(Duration::from_millis(20)));
    assert_eq!(worker.available_capacity(), 0);

    let waiting = Instant::now();
    assert!(
        !worker.wait_for_shutdown_job_exit_or_poll_interval().await,
        "a job exit is not a stop request"
    );

    assert!(
        waiting.elapsed() < worker.config.poll_interval,
        "worker at capacity waited out poll_interval after a job exit"
    );
    assert!(worker.join_set.is_empty());
    assert_eq!(worker.available_capacity(), 1);
}

#[tokio::test(start_paused = true)]
async fn spare_capacity_waits_the_poll_interval_without_a_job_exit() {
    let (_shutdown_tx, shutdown) = watch::channel(false);
    let mut worker = WorkerLoop::new(
        lazy_pool(),
        JobRegistry::new(),
        capacity_config(3, Duration::from_secs(60)),
        shutdown,
        JobLifecycleObservers::empty(),
    );
    for running in 0..2 {
        assert!(worker.available_capacity() > 0);
        let waiting = Instant::now();
        assert!(!worker.wait_for_shutdown_job_exit_or_poll_interval().await);
        assert!(
            waiting.elapsed() >= worker.config.poll_interval,
            "{running} running jobs and no exit must not cause an early claim"
        );
        if running == 0 {
            worker.join_set.spawn(pending());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn refused_claim_waits_the_poll_interval_despite_a_job_exit() {
    let pool = lazy_pool();
    pool.close().await;
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler::success(PRE_RUN_JOB, Arc::default()));
    let (_shutdown_tx, shutdown) = watch::channel(false);
    let mut worker = WorkerLoop::new(
        pool,
        registry,
        capacity_config(2, Duration::from_secs(60)),
        shutdown,
        JobLifecycleObservers::empty(),
    );
    worker.join_set.spawn(sleep(Duration::from_secs(1)));

    let waiting = Instant::now();
    assert!(matches!(
        worker.iteration().await,
        WorkerLoopControl::Continue
    ));
    assert!(waiting.elapsed() >= worker.config.poll_interval);
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_refused_claim_wait_returns_drain() {
    let pool = lazy_pool();
    pool.close().await;
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler::success(PRE_RUN_JOB, Arc::default()));
    let (shutdown_tx, shutdown) = watch::channel(false);
    let mut worker = WorkerLoop::new(
        pool,
        registry,
        capacity_config(2, Duration::from_secs(60)),
        shutdown,
        JobLifecycleObservers::empty(),
    );
    tokio::spawn(async move {
        sleep(Duration::from_secs(1)).await;
        let _ = shutdown_tx.send(true);
    });

    let waiting = Instant::now();
    assert!(matches!(worker.iteration().await, WorkerLoopControl::Drain));
    assert!(waiting.elapsed() < worker.config.poll_interval);
}

#[tokio::test]
async fn crashed_job_exit_at_capacity_stops_admission_through_supervised_failure() {
    let (signal, shutdown) = ShutdownSignal::channel();
    let mut worker = saturated_worker(shutdown, TaskRegistry::supervised(signal.clone()));
    worker
        .join_set
        .spawn(async { panic!("capacity wake panic") });

    timeout(
        Duration::from_secs(5),
        worker.wait_for_shutdown_job_exit_or_poll_interval(),
    )
    .await
    .expect("a crashed job exit wakes a worker at capacity");

    assert!(
        shutdown::is_requested_or_closed(&worker.shutdown),
        "consuming the crashed exit must still record the fatal descendant failure"
    );
    assert!(matches!(
        signal.cause(),
        RuntimeShutdownCause::DescendantFailure {
            task: "worker_job",
            ..
        }
    ));
    assert!(matches!(worker.iteration().await, WorkerLoopControl::Drain));
    assert!(worker.join_set.is_empty());
}

#[tokio::test]
async fn stop_request_wins_over_simultaneous_job_exit_at_capacity() {
    let (shutdown_tx, shutdown) = watch::channel(false);
    let mut worker = saturated_worker(shutdown, TaskRegistry::default());
    let exited = worker.join_set.spawn(async {});
    while !exited.is_finished() {
        tokio::task::yield_now().await;
    }
    shutdown_tx
        .send(true)
        .expect("worker receives the stop request");

    assert!(worker.wait_for_shutdown_job_exit_or_poll_interval().await);
    assert_eq!(
        worker.join_set.len(),
        1,
        "drain, not the capacity wait, observes an exit that races a stop"
    );
    assert_eq!(worker.drain().await, RuntimeLoopExit::Shutdown);
}

#[tokio::test]
async fn worker_refills_exhausted_capacity_on_job_exit_without_poll_delay() {
    const JOBS: usize = 4;
    let (pool, database) = setup_ephemeral_pool("jobs_worker_exit_refill", 8).await;
    let job_ids = enqueue_refill_jobs(&pool, JOBS).await;

    let runs = Arc::new(AtomicUsize::new(0));
    let mut registry = JobRegistry::new();
    registry.register(FixedHandler::success(PRE_RUN_JOB, runs.clone()));
    let mut config = capacity_config(1, Duration::from_secs(30));
    config.claim_batch_size = 1;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let worker = tokio::spawn(run_worker_loop(pool.clone(), registry, config, shutdown_rx));

    let deadline = Instant::now() + Duration::from_secs(10);
    while runs.load(Ordering::SeqCst) < JOBS {
        assert!(
            Instant::now() < deadline,
            "worker at capacity waited for poll_interval after a job exit freed its slot"
        );
        sleep(Duration::from_millis(10)).await;
    }

    shutdown_tx
        .send(true)
        .expect("worker receives the stop request");
    assert_eq!(
        timeout(Duration::from_secs(5), worker)
            .await
            .expect("worker exits promptly after shutdown")
            .expect("worker join succeeds"),
        RuntimeLoopExit::Shutdown
    );
    assert_eq!(runs.load(Ordering::SeqCst), JOBS);
    for job_id in job_ids {
        let persisted = persisted_job(&pool, job_id).await;
        assert_eq!(persisted.status, JobStatus::Succeeded);
    }

    teardown_ephemeral_pool(pool, database).await;
}

struct GatedResourceHandler {
    started: Arc<Notify>,
    release: watch::Receiver<bool>,
}

#[async_trait::async_trait]
impl JobHandler for GatedResourceHandler {
    fn job_type(&self) -> JobType<'static> {
        PRE_RUN_JOB
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        self.started.notify_one();
        let mut release = self.release.clone();
        let _ = release.wait_for(|&go| go).await;
        Ok(JobCompletion::success())
    }
}

#[tokio::test]
async fn job_exit_releases_the_next_job_of_its_resource_without_poll_delay() {
    let (pool, database) = setup_ephemeral_pool("jobs_worker_resource_chain", 8).await;
    let job_ids = enqueue_refill_jobs(&pool, 2).await;
    sqlx::query("UPDATE job_queue SET execution_resource_key = 'refill-chain'")
        .execute(&pool)
        .await
        .expect("serialize jobs on one execution resource");

    let started = Arc::new(Notify::new());
    let (release_tx, release_rx) = watch::channel(false);
    let mut registry = JobRegistry::new();
    registry.register(GatedResourceHandler {
        started: Arc::clone(&started),
        release: release_rx,
    });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut worker = WorkerLoop::new(
        pool.clone(),
        registry,
        capacity_config(4, Duration::from_secs(60)),
        shutdown_rx,
        JobLifecycleObservers::empty(),
    );

    assert!(matches!(
        worker.iteration().await,
        WorkerLoopControl::Continue
    ));
    assert_eq!(worker.available_capacity(), 3);
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("first resource job enters handler");

    let mut empty_claim_wait = Box::pin(worker.iteration());
    assert!(
        timeout(Duration::from_millis(200), &mut empty_claim_wait)
            .await
            .is_err(),
        "empty follow-up claim with spare capacity must wait while the resource is held"
    );

    release_tx
        .send(true)
        .expect("release gated resource handlers");
    assert!(matches!(
        timeout(Duration::from_secs(10), &mut empty_claim_wait)
            .await
            .expect("job exit must wake the empty-claim wait before poll_interval"),
        WorkerLoopControl::Continue
    ));
    drop(empty_claim_wait);

    assert!(matches!(
        worker.iteration().await,
        WorkerLoopControl::Continue
    ));
    assert!(matches!(
        timeout(Duration::from_secs(10), worker.join_set.join_next())
            .await
            .expect("second resource job task finishes"),
        Some(Ok(()))
    ));
    assert!(worker.join_set.is_empty());
    for job_id in job_ids {
        assert_eq!(
            persisted_job(&pool, job_id).await.status,
            JobStatus::Succeeded
        );
    }

    let hold_exit = Arc::new(Notify::new());
    let hold_task = Arc::clone(&hold_exit);
    worker.join_set.spawn(async move {
        hold_task.notified().await;
    });
    let mut stop_wait = Box::pin(worker.iteration());
    assert!(
        timeout(Duration::from_millis(200), &mut stop_wait)
            .await
            .is_err(),
        "empty claim wait stays parked until stop or job exit"
    );
    shutdown_tx
        .send(true)
        .expect("worker receives the stop request");
    assert!(matches!(
        timeout(Duration::from_secs(5), &mut stop_wait)
            .await
            .expect("shutdown during empty-claim wait must return Drain"),
        WorkerLoopControl::Drain
    ));
    drop(stop_wait);
    assert_eq!(worker.join_set.len(), 1);
    hold_exit.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), worker.drain())
            .await
            .expect("worker drains after releasing held task"),
        RuntimeLoopExit::Shutdown
    );
    teardown_ephemeral_pool(pool, database).await;
}
