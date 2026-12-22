use std::cmp::min;
use std::sync::Arc;

use crate::join_error::log_join_error;
use crate::settlement::TaskSet;
use batter_core::RedactedDiagnostic;
use runledger_core::jobs::JobType;
use runledger_postgres::jobs;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{info, warn};

mod completion;
mod dead_letter;
mod execution;
mod execution_services;
mod invocation;
mod lease_clock;
mod observers;

use self::execution::{ClaimedJobExecution, unstarted_claim_release_no_longer_applies};
use self::observers::TerminalObserverTasks;
use crate::RuntimeLoopExit;
use crate::WorkerError;
use crate::config::JobsConfig;
use crate::observer::JobLifecycleObservers;
use crate::registry::JobRegistry;
use crate::shutdown;

const STOPPED_BEFORE_START_REASON: &str = "WORKER_STOPPED_BEFORE_START";

pub async fn run_worker_loop(
    pool: runledger_postgres::DbPool,
    registry: JobRegistry,
    config: JobsConfig,
    shutdown: watch::Receiver<bool>,
) -> RuntimeLoopExit {
    run_worker_loop_with_observer(
        pool,
        registry,
        config,
        shutdown,
        JobLifecycleObservers::empty(),
    )
    .await
}

pub async fn run_worker_loop_with_observer(
    pool: runledger_postgres::DbPool,
    registry: JobRegistry,
    config: JobsConfig,
    shutdown: watch::Receiver<bool>,
    observers: JobLifecycleObservers,
) -> RuntimeLoopExit {
    run_worker_loop_initialized(
        pool,
        registry,
        config,
        shutdown,
        observers,
        None,
        crate::settlement::TaskRegistry::default(),
    )
    .await
}

pub(crate) async fn run_worker_loop_initialized(
    pool: runledger_postgres::DbPool,
    registry: JobRegistry,
    config: JobsConfig,
    shutdown: watch::Receiver<bool>,
    observers: JobLifecycleObservers,
    mut startup: Option<crate::startup::LoopStartup>,
    tasks: crate::settlement::TaskRegistry,
) -> RuntimeLoopExit {
    if let Err(error) = config.validate_worker_loop() {
        warn!(%error, "invalid jobs config; stopping worker loop");
        return RuntimeLoopExit::InvalidConfig(error);
    }

    let worker = WorkerLoop::with_tasks(pool, registry, config, shutdown, observers, tasks);
    crate::startup::acknowledge(&mut startup);
    worker.run().await
}

struct WorkerLoop {
    // Field order mirrors the former function locals' drop order; do not reorder.
    terminal_observer_tasks: TerminalObserverTasks,
    join_set: TaskSet<()>,
    claimable_job_types: Vec<JobType<'static>>,
    registry: Arc<JobRegistry>,
    observers: JobLifecycleObservers,
    shutdown: watch::Receiver<bool>,
    config: JobsConfig,
    pool: runledger_postgres::DbPool,
}

enum WorkerLoopControl {
    Continue,
    Drain,
}

impl WorkerLoop {
    #[cfg(test)]
    fn new(
        pool: runledger_postgres::DbPool,
        registry: JobRegistry,
        config: JobsConfig,
        shutdown: watch::Receiver<bool>,
        observers: JobLifecycleObservers,
    ) -> Self {
        Self::with_tasks(
            pool,
            registry,
            config,
            shutdown,
            observers,
            crate::settlement::TaskRegistry::default(),
        )
    }

    fn with_tasks(
        pool: runledger_postgres::DbPool,
        registry: JobRegistry,
        config: JobsConfig,
        shutdown: watch::Receiver<bool>,
        observers: JobLifecycleObservers,
        tasks: crate::settlement::TaskRegistry,
    ) -> Self {
        let registry = Arc::new(registry);
        let claimable_job_types = registry.registered_static_types();
        let join_set = TaskSet::with_registry(tasks.clone(), "worker_job");
        let terminal_observer_tasks = TerminalObserverTasks::with_registry(tasks);

        Self {
            terminal_observer_tasks,
            join_set,
            claimable_job_types,
            registry,
            observers,
            shutdown,
            config,
            pool,
        }
    }

    async fn run(mut self) -> RuntimeLoopExit {
        loop {
            match self.iteration().await {
                WorkerLoopControl::Continue => {}
                WorkerLoopControl::Drain => return self.drain().await,
            }
        }
    }

    async fn iteration(&mut self) -> WorkerLoopControl {
        self.drain_finished_tasks();
        self.terminal_observer_tasks.drain_finished().await;

        if shutdown::is_requested_or_closed(&self.shutdown) {
            return WorkerLoopControl::Drain;
        }

        if self.claimable_job_types.is_empty() {
            if self.wait_for_shutdown_or_poll_interval().await {
                return WorkerLoopControl::Drain;
            }
            return WorkerLoopControl::Continue;
        }

        let available = self.available_capacity();
        if available == 0 {
            if self.wait_for_shutdown_job_exit_or_poll_interval().await {
                return WorkerLoopControl::Drain;
            }
            return WorkerLoopControl::Continue;
        }

        let claim_limit = min(available, self.config.claim_batch_size as usize);
        let Some((claimed, claim_started_at, claim_finished_at)) = self.claim(claim_limit).await
        else {
            // Job exits must not turn a refusing database into a retry burst.
            if self.wait_for_shutdown_or_poll_interval().await {
                return WorkerLoopControl::Drain;
            }
            return WorkerLoopControl::Continue;
        };

        if claimed.is_empty() {
            // A finished job can make another claimable: its execution resource,
            // its continuation, or a workflow successor.
            if self.wait_for_shutdown_job_exit_or_poll_interval().await {
                return WorkerLoopControl::Drain;
            }
            return WorkerLoopControl::Continue;
        }

        if shutdown::is_requested_or_closed(&self.shutdown) {
            self.release_claims_overtaken_by_stop(claimed).await;
            return WorkerLoopControl::Drain;
        }

        self.spawn_claimed_jobs(claimed, claim_started_at, claim_finished_at);

        // Claim again even after a short batch: a burst for one resource key can
        // hide other keys until that key is claimed.
        WorkerLoopControl::Continue
    }

    async fn claim(
        &self,
        claim_limit: usize,
    ) -> Option<(Vec<jobs::JobQueueRecord>, Instant, Instant)> {
        // Releasing an unstarted claim frees its attempt number, so only a new
        // owner per claim tells a late start from the job's current claim.
        let owner = format!(
            "{}/{}",
            self.config.worker_id,
            uuid::Uuid::now_v7().simple()
        );
        let claim_started_at = Instant::now();
        match jobs::claim_prestart_jobs_for_types(
            &self.pool,
            &owner,
            self.config.lease_ttl_seconds,
            claim_limit as i64,
            &self.claimable_job_types,
        )
        .await
        {
            Ok(claimed) => Some((claimed, claim_started_at, Instant::now())),
            Err(error) => {
                let error = WorkerError::ClaimJobs {
                    worker_id: owner.clone(),
                    source: error,
                };
                warn!(
                    %error,
                    cause = %error.diagnostic_cause(),
                    worker_id = %owner,
                    "worker claim failed"
                );
                None
            }
        }
    }

    async fn release_claims_overtaken_by_stop(&self, claimed: Vec<jobs::JobQueueRecord>) {
        let mut released = 0_usize;
        for job in &claimed {
            let identity = jobs::JobLeaseIdentity::new(
                job.id,
                job.run_number,
                job.attempt,
                job.worker_id.as_deref().unwrap_or_default(),
            );
            match jobs::release_unstarted_job_claim(
                &self.pool,
                identity,
                STOPPED_BEFORE_START_REASON,
                0,
            )
            .await
            {
                Ok(()) => released += 1,
                Err(source) => log_overtaken_claim_release_failure(job, source),
            }
        }
        info!(
            claimed = claimed.len(),
            released, "stop request overtook a claim; released unstarted claims back to pending"
        );
    }

    fn available_capacity(&self) -> usize {
        self.config
            .max_global_concurrency
            .saturating_sub(self.join_set.len())
    }

    fn spawn_claimed_jobs(
        &mut self,
        claimed: Vec<jobs::JobQueueRecord>,
        claim_started_at: Instant,
        claim_finished_at: Instant,
    ) {
        debug_assert!(claimed.len() <= self.available_capacity());
        for job in claimed {
            let pool_clone = self.pool.clone();
            let registry_clone = Arc::clone(&self.registry);
            let lease_ttl_seconds = self.config.lease_ttl_seconds;
            let observers = self.observers.clone();
            let terminal_observer_tasks = self.terminal_observer_tasks.clone();
            self.join_set.spawn(async move {
                process_claimed_job_with_lease_bounds(
                    pool_clone,
                    registry_clone,
                    job,
                    lease_ttl_seconds,
                    claim_started_at,
                    claim_finished_at,
                    observers,
                    terminal_observer_tasks,
                )
                .await;
            });
        }
    }

    async fn wait_for_shutdown_or_poll_interval(&mut self) -> bool {
        shutdown::wait_for_request_or_timeout(&mut self.shutdown, self.config.poll_interval).await
    }

    async fn wait_for_shutdown_job_exit_or_poll_interval(&mut self) -> bool {
        tokio::select! {
            biased;
            stop = shutdown::wait_for_request_or_timeout(
                &mut self.shutdown,
                self.config.poll_interval,
            ) => stop,
            Some(result) = self.join_set.join_next() => {
                log_finished_job_task_result(result);
                false
            }
        }
    }

    async fn drain(mut self) -> RuntimeLoopExit {
        if !self.join_set.is_empty() {
            info!("worker shutdown requested; draining in-flight jobs");
        }
        while let Some(result) = self.join_set.join_next().await {
            log_drained_job_task_result(result);
        }
        self.terminal_observer_tasks.drain_for_shutdown().await;
        RuntimeLoopExit::Shutdown
    }

    fn drain_finished_tasks(&mut self) {
        while let Some(result) = self.join_set.try_join_next() {
            log_finished_job_task_result(result);
        }
    }
}

fn log_overtaken_claim_release_failure(
    job: &jobs::JobQueueRecord,
    source: runledger_postgres::Error,
) {
    let no_longer_applies = unstarted_claim_release_no_longer_applies(&source);
    let error = WorkerError::ReleaseUnstartedClaim {
        job_id: job.id,
        attempt: job.attempt,
        source,
    };
    if no_longer_applies {
        warn!(
            %error,
            cause = %error.diagnostic_cause(),
            job_id = %job.id,
            attempt = job.attempt,
            "stop request overtook a claim; the claimed attempt no longer holds its lease, so unstarted release does not apply"
        );
        return;
    }
    warn!(
        %error,
        cause = %error.diagnostic_cause(),
        job_id = %job.id,
        attempt = job.attempt,
        "stop request overtook a claim; leaving the unstarted claim for reaper recovery"
    );
}

fn log_drained_job_task_result(result: Result<(), std::sync::Arc<tokio::task::JoinError>>) {
    if let Err(error) = result {
        log_join_error!(
            error,
            &error,
            "job task crashed while draining in-flight jobs"
        );
    }
}

fn log_finished_job_task_result(result: Result<(), std::sync::Arc<tokio::task::JoinError>>) {
    if let Err(error) = result {
        log_join_error!(error, &error, "job task crashed");
    }
}

#[cfg(test)]
async fn process_claimed_job(
    pool: runledger_postgres::DbPool,
    registry: Arc<JobRegistry>,
    job: jobs::JobQueueRecord,
    lease_ttl_seconds: i32,
) {
    process_claimed_job_with_observer(
        pool,
        registry,
        job,
        lease_ttl_seconds,
        JobLifecycleObservers::empty(),
    )
    .await;
}

#[cfg(test)]
async fn process_claimed_job_with_observer(
    pool: runledger_postgres::DbPool,
    registry: Arc<JobRegistry>,
    job: jobs::JobQueueRecord,
    lease_ttl_seconds: i32,
    observers: JobLifecycleObservers,
) {
    process_claimed_job_with_terminal_observers(
        pool,
        registry,
        job,
        lease_ttl_seconds,
        observers,
        TerminalObserverTasks::detached(),
    )
    .await;
}

#[cfg(test)]
async fn process_claimed_job_with_terminal_observers(
    pool: runledger_postgres::DbPool,
    registry: Arc<JobRegistry>,
    job: jobs::JobQueueRecord,
    lease_ttl_seconds: i32,
    observers: JobLifecycleObservers,
    terminal_observer_tasks: TerminalObserverTasks,
) {
    let now = Instant::now();
    process_claimed_job_with_lease_bounds(
        pool,
        registry,
        job,
        lease_ttl_seconds,
        now,
        now,
        observers,
        terminal_observer_tasks,
    )
    .await;
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal worker job launcher threads lease timing bounds alongside task handles"
)]
async fn process_claimed_job_with_lease_bounds(
    pool: runledger_postgres::DbPool,
    registry: Arc<JobRegistry>,
    job: jobs::JobQueueRecord,
    lease_ttl_seconds: i32,
    claim_started_at: Instant,
    claim_finished_at: Instant,
    observers: JobLifecycleObservers,
    terminal_observer_tasks: TerminalObserverTasks,
) {
    let Some(execution) = ClaimedJobExecution::new(
        pool,
        registry,
        job,
        lease_ttl_seconds,
        claim_started_at,
        claim_finished_at,
        observers,
        terminal_observer_tasks,
    ) else {
        return;
    };
    execution.execute().await;
}

#[cfg(test)]
mod redaction_tests;
#[cfg(test)]
mod tests;
