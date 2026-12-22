use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use runledger_core::jobs::{JobCompletion, JobContext, JobExecution, JobFailure, JobInvocation};
use runledger_postgres::QueryErrorKind;
use runledger_postgres::jobs::{self, JobLeaseIdentity, JobRunningUpdate};
use tokio::time::{Duration, Instant, sleep_until};
use tracing::{Instrument, debug, info, info_span, warn};

use super::completion::{
    CompletionContext, CompletionObservation, complete_job_after_handler,
    complete_job_failure_after_handler, completion_persist_error_diagnostic,
};
use super::execution_services::LeaseExecutionServices;
use super::invocation::InvocationExit;
use super::lease_clock::{LeaseClock, heartbeat_maintenance_budget};
use super::observers::{JobRunningNotification, TerminalJobObserverEvent, TerminalObserverTasks};
use crate::WorkerError;
use crate::observer::{JobLeaseLostEvent, JobLifecycleObservers, ObservedJob};
use crate::registry::JobRegistry;

// Kept stable for clients that already match this code; it also covers leases
// that expired before the worker's lifecycle update reached storage.
const LEASE_OWNER_MISMATCH_CODE: &str = "job.lease_owner_mismatch";
const LEASE_MAINTENANCE_FAILED_CODE: &str = "job.lease_maintenance_failed";
const HANDLER_PANIC_CODE: &str = "job.handler_panic";
pub(super) const HANDLER_PANIC_MESSAGE: &str = "Job handler panicked.";
/// The callback name of every interruption recorded for a job handler.
pub(super) const HANDLER_CALLBACK: &str = "job_handler";
const RUNNING_PROGRESS_PERSIST_FAILED_REASON: &str = "RUNNING_PROGRESS_PERSIST_FAILED";
const STALE_CLAIM_REFRESH_FAILED_REASON: &str = "STALE_CLAIM_REFRESH_FAILED";
const UNSTARTED_CLAIM_RETRY_DELAY_MS: i32 = 1_000;
pub(super) const LEASE_WRITE_RETRY_DELAY: Duration = Duration::from_millis(100);

enum JobExecutionFailure {
    Handler(JobFailure),
    LeaseMaintenance(JobFailure),
}

enum HeartbeatMaintenanceError {
    DeadlineElapsed,
    Persistence(runledger_postgres::Error),
}

pub(super) struct ClaimedJobExecution {
    pool: runledger_postgres::DbPool,
    registry: Arc<JobRegistry>,
    job: jobs::JobQueueRecord,
    lease_ttl_seconds: i32,
    lease_clock: LeaseClock,
    observers: JobLifecycleObservers,
    terminal_observer_tasks: TerminalObserverTasks,
    worker_id: String,
}

impl ClaimedJobExecution {
    #[allow(
        clippy::too_many_arguments,
        reason = "internal constructor pairs claimed job state with monotonic lease bounds"
    )]
    pub(super) fn new(
        pool: runledger_postgres::DbPool,
        registry: Arc<JobRegistry>,
        job: jobs::JobQueueRecord,
        lease_ttl_seconds: i32,
        claim_started_at: Instant,
        claim_finished_at: Instant,
        observers: JobLifecycleObservers,
        terminal_observer_tasks: TerminalObserverTasks,
    ) -> Option<Self> {
        let Some(worker_id) = job.worker_id.clone() else {
            warn!(
                job_id = %job.id,
                run_number = job.run_number,
                attempt = job.attempt,
                "rejecting claimed job without a lease owner; leaving claim for reaper recovery"
            );
            return None;
        };

        Some(Self {
            pool,
            registry,
            job,
            lease_ttl_seconds,
            lease_clock: LeaseClock::new(lease_ttl_seconds, claim_started_at, claim_finished_at),
            observers,
            terminal_observer_tasks,
            worker_id,
        })
    }

    pub(super) async fn execute(self) {
        let job_span = info_span!(
            "job",
            sentry.name = %self.job.job_type,
            sentry.op = "runledger.job",
            job_id = %self.job.id,
            job_type = %self.job.job_type,
            run_number = self.job.run_number,
            attempt = self.job.attempt,
            organization_id = ?self.job.organization_id,
            worker_id = %self.worker_id,
        );
        async move {
            let start = Instant::now();
            let context = self.context();
            let observed_job = self.observed_job();
            let mut lease_clock = self.lease_clock;

            if !self.refresh_stale_unstarted_lease(&mut lease_clock).await {
                return;
            }
            if !self.mark_job_running_or_abort().await {
                return;
            }
            let mut running_notification = JobRunningNotification::spawn_in(
                self.observers.clone(),
                observed_job.clone(),
                &self.terminal_observer_tasks.registry(),
            );

            match self
                .execute_job_handler_with_heartbeats(&context, &mut lease_clock)
                .await
            {
                Ok(completion) => {
                    complete_job_after_handler(
                        self.completion_context(&context, lease_clock),
                        completion,
                        CompletionObservation::new(
                            &self.observers,
                            observed_job.clone(),
                            start.elapsed(),
                            &mut running_notification,
                            &self.terminal_observer_tasks,
                        ),
                    )
                    .await;
                }
                Err(JobExecutionFailure::Handler(failure)) => {
                    complete_job_failure_after_handler(
                        self.completion_context(&context, lease_clock),
                        failure,
                        CompletionObservation::new(
                            &self.observers,
                            observed_job.clone(),
                            start.elapsed(),
                            &mut running_notification,
                            &self.terminal_observer_tasks,
                        ),
                    )
                    .await;
                }
                Err(JobExecutionFailure::LeaseMaintenance(failure)) => {
                    self.log_lease_maintenance_abort(&failure);
                    running_notification
                        .spawn_terminal_observer(
                            &self.terminal_observer_tasks,
                            self.observers.clone(),
                            TerminalJobObserverEvent::LeaseLost(JobLeaseLostEvent {
                                job: observed_job.clone(),
                                duration: start.elapsed(),
                                failure,
                            }),
                        )
                        .await;
                }
            }

            info!(
                job_id = %self.job.id,
                attempt = self.job.attempt,
                run_number = self.job.run_number,
                elapsed_ms = start.elapsed().as_millis(),
                "job processed"
            );
        }
        .instrument(job_span)
        .await;
    }

    fn context(&self) -> JobContext {
        JobContext {
            job_id: self.job.id,
            run_number: self.job.run_number,
            attempt: self.job.attempt,
            organization_id: self.job.organization_id,
            worker_id: self.worker_id.clone(),
            checkpoint: self.job.checkpoint.clone(),
        }
    }

    fn observed_job(&self) -> ObservedJob {
        ObservedJob {
            job_id: self.job.id,
            job_type: self.job.job_type.clone(),
            organization_id: self.job.organization_id,
            run_number: self.job.run_number,
            attempt: self.job.attempt,
            max_attempts: self.job.max_attempts,
            worker_id: self.worker_id.to_owned(),
        }
    }

    fn lease_identity(&self) -> JobLeaseIdentity<'_> {
        JobLeaseIdentity::new(
            self.job.id,
            self.job.run_number,
            self.job.attempt,
            &self.worker_id,
        )
    }

    fn completion_context<'execution, 'context>(
        &'execution self,
        context: &'context JobContext,
        lease_clock: LeaseClock,
    ) -> CompletionContext<'execution, 'context> {
        CompletionContext::new(
            &self.pool,
            self.registry.as_ref(),
            context,
            &self.job,
            self.lease_identity(),
            lease_clock.completion_lease_end(),
        )
    }

    fn log_lease_maintenance_abort(&self, failure: &JobFailure) {
        warn!(
            job_id = %self.job.id,
            attempt = self.job.attempt,
            failure_code = failure.code,
            "job processing aborted because durable lease maintenance was lost"
        );
    }

    async fn refresh_stale_unstarted_lease(&self, lease_clock: &mut LeaseClock) -> bool {
        let heartbeat_budget = heartbeat_maintenance_budget(self.lease_ttl_seconds);
        let now = Instant::now();
        if !lease_clock.needs_pre_execution_refresh(now, heartbeat_budget) {
            return true;
        }
        // Pool acquisition during claim precedes PostgreSQL's BEGIN, so refresh the
        // lease before persisting RUNNING when the conservative lower bound is stale.
        let deadline = lease_clock.pre_execution_renewal_deadline(now, heartbeat_budget);
        match heartbeat_within_maintenance_budget(
            &self.pool,
            self.lease_identity(),
            self.lease_ttl_seconds,
            deadline,
        )
        .await
        {
            Ok(attempt_started_at) => {
                lease_clock.record_renewal(attempt_started_at, Instant::now());
                true
            }
            Err(HeartbeatMaintenanceError::Persistence(source)) => {
                let lease_owner_mismatch = is_lease_owner_mismatch_error(&source);
                let error = WorkerError::Heartbeat {
                    job_id: self.job.id,
                    attempt: self.job.attempt,
                    source,
                };
                if lease_owner_mismatch {
                    log_running_progress_lease_lost(&error, &self.job);
                    return false;
                }
                self.release_unstarted_claim_after_prestart_failure(
                    &error,
                    STALE_CLAIM_REFRESH_FAILED_REASON,
                )
                .await;
                false
            }
            Err(HeartbeatMaintenanceError::DeadlineElapsed) => {
                log_heartbeat_budget_exceeded(&self.job, heartbeat_budget);
                let error = WorkerError::Heartbeat {
                    job_id: self.job.id,
                    attempt: self.job.attempt,
                    source: runledger_postgres::Error::ConnectionError(
                        "pre-start lease refresh exceeded maintenance budget".to_owned(),
                    ),
                };
                self.release_unstarted_claim_after_prestart_failure(
                    &error,
                    STALE_CLAIM_REFRESH_FAILED_REASON,
                )
                .await;
                false
            }
        }
    }

    async fn mark_job_running_or_abort(&self) -> bool {
        let running_update = JobRunningUpdate {
            progress_done: None,
            progress_total: None,
            checkpoint: None,
        };

        let Err(source) =
            jobs::mark_job_running_for_lease(&self.pool, self.lease_identity(), &running_update)
                .await
        else {
            return true;
        };

        self.handle_running_progress_persist_failure(source).await;
        false
    }

    async fn handle_running_progress_persist_failure(&self, source: runledger_postgres::Error) {
        let lease_owner_mismatch = is_lease_owner_mismatch_error(&source);
        let error = WorkerError::SetRunningProgress {
            job_id: self.job.id,
            attempt: self.job.attempt,
            source,
        };

        if lease_owner_mismatch {
            log_running_progress_lease_lost(&error, &self.job);
            return;
        }

        self.release_unstarted_claim_after_prestart_failure(
            &error,
            RUNNING_PROGRESS_PERSIST_FAILED_REASON,
        )
        .await;
    }

    async fn release_unstarted_claim_after_prestart_failure(
        &self,
        error: &WorkerError,
        reason: &'static str,
    ) {
        match jobs::release_unstarted_job_claim(
            &self.pool,
            self.lease_identity(),
            reason,
            UNSTARTED_CLAIM_RETRY_DELAY_MS,
        )
        .await
        {
            Ok(()) => log_unstarted_claim_released(error, &self.job),
            Err(release_error) => self.log_unstarted_claim_release_failure(error, release_error),
        }
    }

    fn log_unstarted_claim_release_failure(
        &self,
        error: &WorkerError,
        release_error: runledger_postgres::Error,
    ) {
        let no_longer_releasable = unstarted_claim_release_no_longer_applies(&release_error);
        let release_error = WorkerError::ReleaseUnstartedClaim {
            job_id: self.job.id,
            attempt: self.job.attempt,
            source: release_error,
        };
        if no_longer_releasable {
            log_unstarted_claim_release_not_applicable(error, &release_error, &self.job);
            return;
        }

        log_unstarted_claim_left_for_reaper(error, &release_error, &self.job);
    }

    async fn execute_job_handler_with_heartbeats(
        &self,
        context: &JobContext,
        lease_clock: &mut LeaseClock,
    ) -> Result<JobCompletion, JobExecutionFailure> {
        let heartbeat_budget = heartbeat_maintenance_budget(self.lease_ttl_seconds);
        let now = Instant::now();
        if lease_clock.needs_pre_execution_refresh(now, heartbeat_budget) {
            let deadline = lease_clock.pre_execution_renewal_deadline(now, heartbeat_budget);
            match heartbeat_within_maintenance_budget(
                &self.pool,
                self.lease_identity(),
                self.lease_ttl_seconds,
                deadline,
            )
            .await
            {
                Ok(attempt_started_at) => {
                    lease_clock.record_renewal(attempt_started_at, Instant::now());
                }
                Err(error) => {
                    return Err(self.heartbeat_error_to_failure(error, heartbeat_budget));
                }
            }
        }
        // Task abort drops this owner while the handler is pending. Every
        // returned path drops it below, after the handler future is destroyed
        // and before the caller persists the outcome.
        let invocation = InvocationExit::new(self.terminal_observer_tasks.registry());
        let result = self
            .drive_handler_with_heartbeats(context, invocation.observe(), lease_clock)
            .await;
        drop(invocation);
        result
    }

    async fn drive_handler_with_heartbeats(
        &self,
        context: &JobContext,
        invocation: JobInvocation,
        lease_clock: &mut LeaseClock,
    ) -> Result<JobCompletion, JobExecutionFailure> {
        let registry = Arc::clone(&self.registry);
        let settlement = self.terminal_observer_tasks.registry();
        let timeout_deadline =
            Instant::now() + Duration::from_secs(self.job.timeout_seconds.max(1) as u64);
        let services = LeaseExecutionServices::new(
            &self.pool,
            self.lease_identity(),
            timeout_deadline,
            invocation,
            settlement.clone(),
        );
        let mut execution = Box::pin(
            AssertUnwindSafe(execute_job_handler(
                registry,
                JobExecution::new(context, &services),
                &self.job,
            ))
            .catch_unwind(),
        );
        let mut timeout = Box::pin(sleep_until(timeout_deadline));

        let heartbeat_budget = heartbeat_maintenance_budget(self.lease_ttl_seconds);
        let mut next_heartbeat =
            Box::pin(sleep_until(lease_clock.next_heartbeat_at(heartbeat_budget)));
        let mut pending_heartbeats = FuturesUnordered::new();

        loop {
            tokio::select! {
                result = &mut execution => {
                    if !pending_heartbeats.is_empty() {
                        // A dropped in-flight heartbeat may have committed before its
                        // acknowledgement was observed; keep the completion ceiling safe.
                        lease_clock.record_unobserved_renewal_upper_bound(Instant::now());
                    }
                    // Record execution evidence before applying durable outcome
                    // policy. A returned result can be late or lease-fenced
                    // without its handler having been interrupted.
                    if result.is_err() {
                        settlement.record_callback(crate::RuntimeCallbackFailure::Panicked {
                            callback: HANDLER_CALLBACK,
                            message: HANDLER_PANIC_MESSAGE.to_owned(),
                        });
                    }
                    let result = map_handler_join(result, timeout_deadline);
                    if services.lease_was_lost() {
                        return Err(JobExecutionFailure::LeaseMaintenance(lease_owner_mismatch_failure()));
                    }
                    return result;
                }
                _ = services.wait_for_lease_loss() => {
                    settlement.record_callback(crate::RuntimeCallbackFailure::LeaseMaintenance { callback: HANDLER_CALLBACK });
                    return Err(JobExecutionFailure::LeaseMaintenance(lease_owner_mismatch_failure()));
                }
                _ = &mut timeout => {
                    if !pending_heartbeats.is_empty() {
                        lease_clock.record_unobserved_renewal_upper_bound(Instant::now());
                    }
                    settlement.record_callback(crate::RuntimeCallbackFailure::TimedOut { callback: HANDLER_CALLBACK });
                    return Err(JobExecutionFailure::Handler(JobFailure::timeout(
                        "job.timeout_exceeded",
                        "Job exceeded the configured timeout.",
                    )));
                }
                Some(result) = pending_heartbeats.next(), if !pending_heartbeats.is_empty() => {
                    match result {
                        Ok(attempt_started_at) => {
                            lease_clock.record_renewal(attempt_started_at, Instant::now());
                            next_heartbeat
                                .as_mut()
                                .reset(lease_clock.next_heartbeat_at(heartbeat_budget));
                        }
                        Err(error) => {
                            let failure = self.heartbeat_error_to_failure(error, heartbeat_budget);
                            settlement.record_callback(crate::RuntimeCallbackFailure::LeaseMaintenance { callback: HANDLER_CALLBACK });
                            return Err(failure);
                        }
                    }
                }
                _ = &mut next_heartbeat, if pending_heartbeats.is_empty() => {
                    // Keep the heartbeat future in the select set instead of
                    // awaiting it inside this branch. A handler can be waiting
                    // to finish and commit a progress transaction that owns the
                    // same job-row lock the heartbeat needs.
                    // Bound the entire attempt, including pool acquisition, to
                    // one third of the lease and never past the safe cutoff from
                    // the last confirmed claim or renewal.
                    let deadline = lease_clock.heartbeat_deadline(Instant::now(), heartbeat_budget);
                    pending_heartbeats.push(heartbeat_within_maintenance_budget(
                        &self.pool,
                        self.lease_identity(),
                        self.lease_ttl_seconds,
                        deadline,
                    ));
                }
            }
        }
    }

    fn heartbeat_error_to_failure(
        &self,
        error: HeartbeatMaintenanceError,
        heartbeat_budget: Duration,
    ) -> JobExecutionFailure {
        match error {
            HeartbeatMaintenanceError::DeadlineElapsed => {
                log_heartbeat_budget_exceeded(&self.job, heartbeat_budget);
                JobExecutionFailure::LeaseMaintenance(lease_maintenance_failure())
            }
            HeartbeatMaintenanceError::Persistence(error) => self.heartbeat_persist_failure(error),
        }
    }

    fn heartbeat_persist_failure(&self, error: runledger_postgres::Error) -> JobExecutionFailure {
        let lease_owner_mismatch = is_lease_owner_mismatch_error(&error);
        let error = WorkerError::Heartbeat {
            job_id: self.job.id,
            attempt: self.job.attempt,
            source: error,
        };

        if lease_owner_mismatch {
            log_heartbeat_lost_lease(&error, &self.job);
            return JobExecutionFailure::LeaseMaintenance(lease_owner_mismatch_failure());
        }

        log_heartbeat_persist_abort(&error, &self.job);
        JobExecutionFailure::LeaseMaintenance(lease_maintenance_failure())
    }
}

fn map_handler_join(
    result: Result<Result<JobCompletion, JobFailure>, Box<dyn Any + Send>>,
    timeout_deadline: Instant,
) -> Result<JobCompletion, JobExecutionFailure> {
    // Deadline precedence is independent of select!'s randomized polling order,
    // including a non-yielding handler that returns after crossing the cutoff.
    if Instant::now() >= timeout_deadline {
        return Err(JobExecutionFailure::Handler(JobFailure::timeout(
            "job.timeout_exceeded",
            "Job exceeded the configured timeout.",
        )));
    }
    match result {
        Ok(result) => result.map_err(JobExecutionFailure::Handler),
        Err(panic_payload) => Err(JobExecutionFailure::Handler(handler_panic_failure(
            panic_payload,
        ))),
    }
}

fn log_running_progress_lease_lost(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(
        %error,
        job_id = %job.id,
        attempt = job.attempt,
        "aborting job before execution because lease ownership was already lost"
    );
}

fn log_unstarted_claim_released(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(
        %error,
        job_id = %job.id,
        attempt = job.attempt,
        "running progress could not be persisted; released unstarted claim back to pending"
    );
}

fn log_unstarted_claim_release_not_applicable(
    error: &WorkerError,
    release_error: &WorkerError,
    job: &jobs::JobQueueRecord,
) {
    warn!(
        %error,
        %release_error,
        job_id = %job.id,
        attempt = job.attempt,
        "running progress could not be persisted; unstarted release no longer applies because the claimed attempt no longer holds an unstarted lease"
    );
}

fn log_unstarted_claim_left_for_reaper(
    error: &WorkerError,
    release_error: &WorkerError,
    job: &jobs::JobQueueRecord,
) {
    warn!(
        %error,
        %release_error,
        job_id = %job.id,
        attempt = job.attempt,
        "running progress could not be persisted; leaving claim for reaper recovery"
    );
}

fn log_heartbeat_budget_exceeded(job: &jobs::JobQueueRecord, heartbeat_budget: Duration) {
    warn!(
        job_id = %job.id,
        attempt = job.attempt,
        heartbeat_budget_ms = heartbeat_budget.as_millis(),
        "aborting job because lease heartbeat exceeded its maintenance budget"
    );
}

fn log_heartbeat_lost_lease(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(%error, job_id = %job.id, "job heartbeat lost lease ownership");
}

fn log_heartbeat_persist_abort(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(
        %error,
        job_id = %job.id,
        "aborting job because lease heartbeat could not be persisted"
    );
}

async fn heartbeat_within_maintenance_budget(
    pool: &runledger_postgres::DbPool,
    identity: JobLeaseIdentity<'_>,
    lease_ttl_seconds: i32,
    deadline: Instant,
) -> Result<Instant, HeartbeatMaintenanceError> {
    loop {
        let attempt_started_at = Instant::now();
        if attempt_started_at >= deadline {
            return Err(HeartbeatMaintenanceError::DeadlineElapsed);
        }
        match tokio::time::timeout_at(
            deadline,
            jobs::heartbeat_job_for_lease(pool, identity, lease_ttl_seconds),
        )
        .await
        {
            Ok(Ok(())) => return Ok(attempt_started_at),
            Ok(Err(error)) if is_transient_rollback(&error, pool) => {
                debug!(
                    job_id = %identity.job_id,
                    attempt = identity.attempt,
                    error = completion_persist_error_diagnostic(&error),
                    "job heartbeat rolled back; retrying within its budget"
                );
                let now = Instant::now();
                if now >= deadline {
                    return Err(HeartbeatMaintenanceError::DeadlineElapsed);
                }
                sleep_until((now + LEASE_WRITE_RETRY_DELAY).min(deadline)).await;
                if Instant::now() >= deadline {
                    return Err(HeartbeatMaintenanceError::DeadlineElapsed);
                }
            }
            Ok(Err(error)) => return Err(HeartbeatMaintenanceError::Persistence(error)),
            Err(_) => return Err(HeartbeatMaintenanceError::DeadlineElapsed),
        }
    }
}

async fn execute_job_handler(
    registry: Arc<JobRegistry>,
    execution: JobExecution<'_>,
    job: &jobs::JobQueueRecord,
) -> Result<JobCompletion, JobFailure> {
    let Some(handler) = registry.get(job.job_type.as_borrowed()) else {
        return Err(JobFailure::terminal(
            "job.handler_not_registered",
            "No handler is registered for this job type.",
        ));
    };

    handler
        .execute_with_services(execution, job.payload.clone())
        .await
}

pub(super) fn lease_owner_mismatch_failure() -> JobFailure {
    JobFailure::lease_expired(
        LEASE_OWNER_MISMATCH_CODE,
        "Job lease ownership was lost during processing.",
    )
}

fn lease_maintenance_failure() -> JobFailure {
    JobFailure::lease_expired(
        LEASE_MAINTENANCE_FAILED_CODE,
        "Job lease could not be durably maintained during processing.",
    )
}

fn handler_panic_failure(_panic_payload: Box<dyn Any + Send>) -> JobFailure {
    // Panic payloads can contain error Debug output, including credentials.
    // Never copy them into persisted failures or automatic diagnostics.
    JobFailure::panicked(HANDLER_PANIC_CODE, HANDLER_PANIC_MESSAGE)
}

pub(super) fn has_query_error_kind(
    error: &runledger_postgres::Error,
    expected_kind: QueryErrorKind,
) -> bool {
    matches!(
        error,
        runledger_postgres::Error::QueryError(query_error)
            if query_error.kind() == Some(expected_kind)
    )
}

pub(super) fn is_lease_owner_mismatch_error(error: &runledger_postgres::Error) -> bool {
    has_query_error_kind(error, QueryErrorKind::JobLeaseOwnerMismatch)
}

// Every error an owned lease-fenced write returns before COMMIT proves it rolled back. Repeat it
// only when the cause can pass; `CommitUnconfirmed` stays out because that write may have landed.
pub(super) fn is_transient_rollback(
    error: &runledger_postgres::Error,
    pool: &runledger_postgres::DbPool,
) -> bool {
    if pool.is_closed() {
        return false;
    }
    match error {
        runledger_postgres::Error::ConnectionError(_) => true,
        runledger_postgres::Error::QueryError(error) => match error.sqlstate() {
            Some(sqlstate) => matches!(
                sqlstate,
                // lock timeout, query cancel, serialization failure, deadlock
                "55P03" | "57014" | "40001" | "40P01"
                // idle-in-transaction timeout, transaction timeout, administrator shutdown,
                // crash shutdown
                    | "25P03" | "25P04" | "57P01" | "57P02"
            ),
            None => matches!(error.source_arc().as_deref(), Some(sqlx::Error::Io(_))),
        },
        _ => false,
    }
}

fn is_unstarted_claim_release_not_applicable_error(error: &runledger_postgres::Error) -> bool {
    has_query_error_kind(error, QueryErrorKind::JobUnstartedClaimReleaseNotApplicable)
}

pub(super) fn unstarted_claim_release_no_longer_applies(error: &runledger_postgres::Error) -> bool {
    is_lease_owner_mismatch_error(error) || is_unstarted_claim_release_not_applicable_error(error)
}
#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn success_and_continuation_must_be_observed_strictly_before_the_deadline() {
        let deadline = Instant::now() + Duration::from_secs(1);
        for completion in [
            JobCompletion::with_output(serde_json::json!({"result": "kept"})),
            JobCompletion::continue_after(Duration::from_secs(7)),
        ] {
            let Ok(accepted) = map_handler_join(Ok(Ok(completion.clone())), deadline) else {
                panic!("result before the cutoff must be accepted");
            };
            assert_eq!(accepted.disposition(), completion.disposition());
            assert_eq!(accepted.output(), completion.output());
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(Instant::now(), deadline);
        for lateness in [Duration::ZERO, Duration::from_nanos(1)] {
            tokio::time::advance(lateness).await;
            for completion in [JobCompletion::success(), JobCompletion::continue_now()] {
                let Err(JobExecutionFailure::Handler(failure)) =
                    map_handler_join(Ok(Ok(completion)), deadline)
                else {
                    panic!("completion observed at or after the cutoff must time out");
                };
                assert_eq!(failure.code, "job.timeout_exceeded");
            }
        }
    }
}
