use std::borrow::Cow;
use std::time::Duration;

use batter_core::RedactedDiagnostic;
use runledger_core::jobs::{
    JobCompletion, JobCompletionDisposition, JobContext, JobDeadLetterInfo, JobFailure,
    JobFailureKind,
};
use runledger_postgres::QueryErrorKind;
use runledger_postgres::jobs::{
    self, JobCompletionUpdate, JobContinuationUpdate, JobFailureRetry, JobFailureUpdate,
    JobFailureUpdateKind, JobLeaseIdentity,
};
use tokio::time::{Instant, sleep};
use tracing::{debug, error, info, warn};

use super::dead_letter::{notify_handler_of_dead_letter, worker_dead_letter_info};
use super::execution::{
    LEASE_WRITE_RETRY_DELAY, has_query_error_kind, is_lease_owner_mismatch_error,
    is_transient_rollback, lease_owner_mismatch_failure,
};
use super::observers::{JobRunningNotification, TerminalJobObserverEvent, TerminalObserverTasks};
use crate::WorkerError;
use crate::observer::{
    JobCompletionPersistFailedEvent, JobCompletionPersistenceOperation, JobContinuedEvent,
    JobFailedEvent, JobFailureDisposition, JobLeaseLostEvent, JobLifecycleObservers,
    JobSucceededEvent, ObservedJob,
};
use crate::registry::JobRegistry;

pub(super) struct CompletionObservation<'a> {
    observers: &'a JobLifecycleObservers,
    observed_job: ObservedJob,
    duration: Duration,
    running_notification: &'a mut JobRunningNotification,
    terminal_observer_tasks: &'a TerminalObserverTasks,
}

impl<'a> CompletionObservation<'a> {
    pub(super) fn new(
        observers: &'a JobLifecycleObservers,
        observed_job: ObservedJob,
        duration: Duration,
        running_notification: &'a mut JobRunningNotification,
        terminal_observer_tasks: &'a TerminalObserverTasks,
    ) -> Self {
        Self {
            observers,
            observed_job,
            duration,
            running_notification,
            terminal_observer_tasks,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct CompletionContext<'execution, 'context> {
    pool: &'execution runledger_postgres::DbPool,
    registry: &'execution JobRegistry,
    context: &'context JobContext,
    job: &'execution jobs::JobQueueRecord,
    lease_identity: JobLeaseIdentity<'execution>,
    lease_end: Instant,
}

impl<'execution, 'context> CompletionContext<'execution, 'context> {
    pub(super) fn new(
        pool: &'execution runledger_postgres::DbPool,
        registry: &'execution JobRegistry,
        context: &'context JobContext,
        job: &'execution jobs::JobQueueRecord,
        lease_identity: JobLeaseIdentity<'execution>,
        lease_end: Instant,
    ) -> Self {
        Self {
            pool,
            registry,
            context,
            job,
            lease_identity,
            lease_end,
        }
    }

    // Repeating a rolled-back completion is safe: each attempt rechecks run, attempt, worker,
    // status and lease expiry under the row lock.
    async fn persist<T, F>(&self, write: impl Fn() -> F) -> runledger_postgres::Result<T>
    where
        F: Future<Output = runledger_postgres::Result<T>>,
    {
        loop {
            match write().await {
                Err(error)
                    if is_transient_rollback(&error, self.pool)
                        && Instant::now() + LEASE_WRITE_RETRY_DELAY < self.lease_end =>
                {
                    debug!(
                        job_id = %self.job.id,
                        attempt = self.job.attempt,
                        error = completion_persist_error_diagnostic(&error),
                        "job completion rolled back; retrying while the lease can still be held"
                    );
                    sleep(LEASE_WRITE_RETRY_DELAY).await;
                    if Instant::now() >= self.lease_end {
                        return Err(error);
                    }
                }
                result => return result,
            }
        }
    }
}

struct FailureCompletionPostCommitEffects {
    observer_event: JobFailedEvent,
    dead_letter: Option<JobDeadLetterInfo>,
    checkpoint: Option<serde_json::Value>,
    has_unknown_disposition: bool,
}

fn failure_update<'a>(
    registry: &JobRegistry,
    job: &jobs::JobQueueRecord,
    failure: &'a JobFailure,
) -> runledger_postgres::Result<JobFailureUpdate<'a>> {
    let retry = || {
        JobFailureRetry::new(
            policy_retry_delay_ms_for_failure(registry, job, failure),
            failure.retry_timing(),
        )
    };
    let kind = match failure.kind {
        JobFailureKind::Retryable => JobFailureUpdateKind::Retryable(retry()?),
        JobFailureKind::Timeout => JobFailureUpdateKind::Timeout(retry()?),
        JobFailureKind::LeaseExpired => JobFailureUpdateKind::LeaseExpired(retry()?),
        JobFailureKind::Terminal => JobFailureUpdateKind::Terminal,
        JobFailureKind::Panicked => JobFailureUpdateKind::Panicked,
    };
    Ok(JobFailureUpdate {
        kind,
        code: failure.code,
        message: failure.message.as_ref(),
    })
}

fn failure_completion_post_commit_effects(
    outcome: jobs::JobFailureCompletionOutcome,
    context: &JobContext,
    failure: &JobFailure,
    duration: Duration,
) -> FailureCompletionPostCommitEffects {
    let mut persisted_failure = failure.clone();
    persisted_failure.message = Cow::Owned(outcome.failure_message);
    let dead_letter = match &outcome.disposition {
        jobs::JobFailureCompletionDisposition::DeadLettered { reason } => Some(
            worker_dead_letter_info(&persisted_failure, *reason, outcome.max_attempts),
        ),
        jobs::JobFailureCompletionDisposition::RetryScheduled { .. }
        | jobs::JobFailureCompletionDisposition::RetryScheduledAt { .. } => None,
        _ => None,
    };
    let (disposition, has_unknown_disposition) = match outcome.disposition {
        jobs::JobFailureCompletionDisposition::RetryScheduled {
            retry_delay_ms,
            next_run_at,
        } => (
            JobFailureDisposition::RetryScheduled {
                retry_delay_ms,
                next_run_at,
            },
            false,
        ),
        jobs::JobFailureCompletionDisposition::RetryScheduledAt {
            requested_retry_at,
            next_run_at,
        } => (
            JobFailureDisposition::RetryScheduledAt {
                requested_retry_at,
                next_run_at,
            },
            false,
        ),
        jobs::JobFailureCompletionDisposition::DeadLettered { reason } => {
            (JobFailureDisposition::DeadLettered { reason }, false)
        }
        _ => (JobFailureDisposition::Unknown, true),
    };

    FailureCompletionPostCommitEffects {
        observer_event: JobFailedEvent {
            job: ObservedJob {
                job_id: outcome.job_id,
                job_type: outcome.job_type,
                organization_id: outcome.organization_id,
                run_number: outcome.run_number,
                attempt: outcome.attempt,
                max_attempts: outcome.max_attempts,
                worker_id: context.worker_id.clone(),
            },
            duration,
            failure: persisted_failure,
            disposition,
        },
        dead_letter,
        checkpoint: outcome.checkpoint,
        has_unknown_disposition,
    }
}

async fn notify_failure_observer(observation: CompletionObservation<'_>, event: JobFailedEvent) {
    observation
        .running_notification
        .spawn_terminal_observer(
            observation.terminal_observer_tasks,
            observation.observers.clone(),
            TerminalJobObserverEvent::Failed(event),
        )
        .await;
}

async fn notify_dead_letter_after_handler_failure(
    completion: CompletionContext<'_, '_>,
    dead_letter: JobDeadLetterInfo,
    checkpoint: Option<serde_json::Value>,
    settlement: Option<crate::settlement::TaskRegistry>,
) -> crate::dead_letter_hook::DeadLetterHookOutcome {
    warn!(
        job_id = %completion.job.id,
        job_type = %completion.job.job_type,
        run_number = completion.job.run_number,
        attempt = completion.job.attempt,
        max_attempts = completion.job.max_attempts,
        organization_id = ?completion.job.organization_id,
        worker_id = %completion.context.worker_id,
        dead_letter_reason = ?dead_letter.reason,
        failure_kind = ?dead_letter.failure.kind,
        failure_code = dead_letter.failure.code,
        failure_message = %dead_letter.failure.message,
        "job dead lettered after handler failure"
    );
    let mut dead_letter_context = completion.context.clone();
    dead_letter_context.checkpoint = checkpoint;
    notify_handler_of_dead_letter(
        completion.registry,
        &dead_letter_context,
        completion.job,
        dead_letter,
        settlement,
    )
    .await
}

async fn handle_completion_persist_failure(
    observation: CompletionObservation<'_>,
    operation: JobCompletionPersistenceOperation,
    error: runledger_postgres::Error,
    job: &jobs::JobQueueRecord,
) {
    let lease_owner_mismatch = is_lease_owner_mismatch_error(&error);
    let terminal_event = if observation.observers.is_empty() {
        None
    } else if lease_owner_mismatch {
        Some(TerminalJobObserverEvent::LeaseLost(JobLeaseLostEvent {
            job: observation.observed_job,
            duration: observation.duration,
            failure: lease_owner_mismatch_failure(),
        }))
    } else {
        Some(TerminalJobObserverEvent::CompletionPersistFailed(
            JobCompletionPersistFailedEvent {
                job: observation.observed_job,
                duration: observation.duration,
                operation,
                error: completion_persist_error_diagnostic(&error),
            },
        ))
    };
    log_completion_persist_error(job, operation, error, lease_owner_mismatch);

    let Some(terminal_event) = terminal_event else {
        return;
    };
    observation
        .running_notification
        .spawn_terminal_observer(
            observation.terminal_observer_tasks,
            observation.observers.clone(),
            terminal_event,
        )
        .await;
}

pub(super) async fn complete_job_after_handler(
    completion_context: CompletionContext<'_, '_>,
    completion: JobCompletion,
    observation: CompletionObservation<'_>,
) {
    match completion.disposition() {
        JobCompletionDisposition::Succeed => {
            complete_job_success_after_handler(completion_context, completion, observation).await;
        }
        JobCompletionDisposition::ContinueAfter(delay) => {
            complete_job_continuation_after_handler(
                completion_context,
                completion,
                delay,
                observation,
            )
            .await;
        }
    }
}

async fn complete_job_success_after_handler(
    completion_context: CompletionContext<'_, '_>,
    completion: JobCompletion,
    observation: CompletionObservation<'_>,
) {
    let completion_update = JobCompletionUpdate {
        progress_done: completion.progress_done(),
        progress_total: completion.progress_total(),
        checkpoint: completion.checkpoint_value(),
        output: completion.output(),
    };
    match completion_context
        .persist(|| {
            jobs::complete_job_success_with_outcome_for_lease(
                completion_context.pool,
                completion_context.lease_identity,
                Some(&completion_update),
            )
        })
        .await
    {
        Err(error) => {
            if let Some(failure) = invalid_completion_failure_from_error(&error, "success") {
                warn!(
                    job_id = %completion_context.job.id,
                    attempt = completion_context.job.attempt,
                    failure_code = failure.code,
                    failure_message = %failure.message,
                    "handler returned an invalid success completion; marking job terminal"
                );
                complete_job_failure_after_handler(completion_context, failure, observation).await;
                return;
            }

            handle_completion_persist_failure(
                observation,
                JobCompletionPersistenceOperation::Success,
                error,
                completion_context.job,
            )
            .await;
        }
        Ok(outcome) => {
            observation
                .running_notification
                .spawn_terminal_observer(
                    observation.terminal_observer_tasks,
                    observation.observers.clone(),
                    TerminalJobObserverEvent::Succeeded(JobSucceededEvent {
                        job: ObservedJob {
                            job_id: outcome.job_id,
                            job_type: outcome.job_type,
                            organization_id: outcome.organization_id,
                            run_number: outcome.run_number,
                            attempt: outcome.attempt,
                            max_attempts: outcome.max_attempts,
                            worker_id: completion_context.context.worker_id.clone(),
                        },
                        duration: observation.duration,
                        progress_done: outcome.progress_done,
                        progress_total: outcome.progress_total,
                    }),
                )
                .await;
        }
    }
}

async fn complete_job_continuation_after_handler(
    completion_context: CompletionContext<'_, '_>,
    completion: JobCompletion,
    delay: Duration,
    observation: CompletionObservation<'_>,
) {
    let continuation = JobContinuationUpdate {
        delay,
        progress_done: completion.progress_done(),
        progress_total: completion.progress_total(),
        checkpoint: completion.checkpoint_value(),
    };
    match completion_context
        .persist(|| {
            jobs::complete_job_continuation_with_outcome_for_lease(
                completion_context.pool,
                completion_context.lease_identity,
                &continuation,
            )
        })
        .await
    {
        Err(error) => {
            if let Some(failure) = invalid_continuation_failure_from_error(&error) {
                log_invalid_continuation(completion_context.job, &failure);
                complete_job_failure_after_handler(completion_context, failure, observation).await;
                return;
            }

            handle_completion_persist_failure(
                observation,
                JobCompletionPersistenceOperation::Continuation,
                error,
                completion_context.job,
            )
            .await;
        }
        Ok(outcome) => {
            log_continuation_scheduled(&outcome);
            observation
                .running_notification
                .spawn_terminal_observer(
                    observation.terminal_observer_tasks,
                    observation.observers.clone(),
                    TerminalJobObserverEvent::Continued(JobContinuedEvent {
                        job: observation.observed_job,
                        duration: observation.duration,
                        next_run_number: outcome.next_run_number,
                        next_run_at: outcome.next_run_at,
                        progress_done: outcome.progress_done,
                        progress_total: outcome.progress_total,
                    }),
                )
                .await;
        }
    }
}

pub(super) async fn complete_job_failure_after_handler(
    completion_context: CompletionContext<'_, '_>,
    mut failure: JobFailure,
    observation: CompletionObservation<'_>,
) {
    let mut invalid_retry_timing_rewritten = false;
    loop {
        let completion_result = match failure_update(
            completion_context.registry,
            completion_context.job,
            &failure,
        ) {
            Ok(update) => {
                completion_context
                    .persist(|| {
                        jobs::complete_job_failure_with_outcome_for_lease(
                            completion_context.pool,
                            completion_context.lease_identity,
                            &update,
                        )
                    })
                    .await
            }
            Err(error) => Err(error),
        };

        match completion_result {
            Ok(outcome) => {
                apply_failure_completion_outcome(
                    completion_context,
                    &failure,
                    observation,
                    outcome,
                )
                .await;
                return;
            }
            Err(error) => {
                if !invalid_retry_timing_rewritten
                    && let Some(invalid_failure) = invalid_retry_timing_failure_from_error(&error)
                {
                    log_invalid_retry_timing_rewrite(
                        completion_context.job,
                        &failure,
                        &invalid_failure,
                    );
                    failure = invalid_failure;
                    invalid_retry_timing_rewritten = true;
                    continue;
                }

                handle_completion_persist_failure(
                    observation,
                    JobCompletionPersistenceOperation::Failure,
                    error,
                    completion_context.job,
                )
                .await;
                return;
            }
        }
    }
}

pub(super) fn completion_persist_error_diagnostic(error: &runledger_postgres::Error) -> String {
    let (client_message, code) = match error {
        runledger_postgres::Error::QueryError(query_error) => {
            (query_error.client_message(), query_error.code())
        }
        runledger_postgres::Error::CommitUnconfirmed(_) => (
            runledger_postgres::CommitUnconfirmed::CLIENT_MESSAGE,
            runledger_postgres::CommitUnconfirmed::CODE,
        ),
        runledger_postgres::Error::ConfigError(_)
        | runledger_postgres::Error::ConnectionError(_)
        | runledger_postgres::Error::MigrationError(_)
        | runledger_postgres::Error::RollbackFailure(_) => {
            ("Database operation failed.", "db.operation_failed")
        }
    };

    let mut diagnostic = format!("client_message={client_message:?}; code={code}");
    if let Some(sqlstate) = error.diagnostic_cause().sqlstate {
        diagnostic.push_str("; sqlstate=");
        diagnostic.push_str(sqlstate.as_str());
    }
    diagnostic
}

pub(super) fn compute_retry_delay_ms(attempt: i32, job_id: uuid::Uuid) -> i32 {
    let exp = attempt.clamp(1, 10) as u32;
    let base_ms: i64 = 5_000;
    let raw = base_ms * (1_i64 << exp);
    let capped = raw.min(300_000);
    let jitter = (job_id.as_u128() % 1_000) as i64 - 500;
    (capped + jitter).max(1_000) as i32
}

fn invalid_completion_failure_from_error(
    error: &runledger_postgres::Error,
    completion_kind: &'static str,
) -> Option<JobFailure> {
    let runledger_postgres::Error::QueryError(query_error) = error else {
        return None;
    };

    let invalid_part = match (query_error.kind(), completion_kind) {
        (Some(QueryErrorKind::JobInvalidCompletionProgress), _) => "progress",
        (Some(QueryErrorKind::JobInvalidJson), "continuation") => "checkpoint",
        (Some(QueryErrorKind::JobInvalidJson), _) => "checkpoint or output",
        _ => return None,
    };

    Some(JobFailure::terminal(
        query_error.code(),
        format!(
            "Handler returned invalid {completion_kind} {invalid_part}: {}.",
            query_error.internal_message()
        ),
    ))
}

fn invalid_continuation_failure_from_error(
    error: &runledger_postgres::Error,
) -> Option<JobFailure> {
    let runledger_postgres::Error::QueryError(query_error) = error else {
        return None;
    };

    match query_error.kind() {
        Some(QueryErrorKind::JobInvalidCompletionProgress | QueryErrorKind::JobInvalidJson) => {
            invalid_completion_failure_from_error(error, "continuation")
        }
        Some(QueryErrorKind::JobInvalidContinuationDelay) => Some(JobFailure::terminal(
            query_error.code(),
            format!(
                "Handler returned a continuation delay that cannot be persisted: {}.",
                query_error.internal_message()
            ),
        )),
        Some(QueryErrorKind::JobWorkflowHandlerContinuationNotEnabled) => {
            Some(JobFailure::terminal(
                query_error.code(),
                "Workflow step handler continuation is not enabled for this job.",
            ))
        }
        Some(
            QueryErrorKind::JobLeaseOwnerMismatch
            | QueryErrorKind::JobInvalidRetryTiming
            | QueryErrorKind::JobUnstartedClaimReleaseNotApplicable
            | QueryErrorKind::JobWorkflowRequeueNotSupported
            | QueryErrorKind::PostgresLockNotAvailable
            | QueryErrorKind::TransactionBeginFailed
            | QueryErrorKind::WorkflowReleaseConflict,
        )
        | None => None,
    }
}

fn invalid_retry_timing_failure_from_error(
    error: &runledger_postgres::Error,
) -> Option<JobFailure> {
    let runledger_postgres::Error::QueryError(query_error) = error else {
        return None;
    };
    if query_error.kind() != Some(QueryErrorKind::JobInvalidRetryTiming) {
        return None;
    }

    Some(JobFailure::terminal(
        query_error.code(),
        format!(
            "Handler returned retry timing that cannot be persisted: {}.",
            query_error.internal_message()
        ),
    ))
}

fn policy_retry_delay_ms_for_failure(
    registry: &JobRegistry,
    job: &jobs::JobQueueRecord,
    failure: &JobFailure,
) -> i32 {
    registry
        .retry_delay_override(job.job_type.as_borrowed(), failure.code)
        .unwrap_or_else(|| compute_retry_delay_ms(job.attempt, job.id))
}

fn log_completion_persist_error(
    job: &jobs::JobQueueRecord,
    operation: JobCompletionPersistenceOperation,
    source: runledger_postgres::Error,
    lease_owner_mismatch: bool,
) {
    let release_conflict = has_query_error_kind(&source, QueryErrorKind::WorkflowReleaseConflict);
    let job_id = job.id;
    let attempt = job.attempt;
    let (error, kind, lease_lost_message) = match operation {
        JobCompletionPersistenceOperation::Success => (
            WorkerError::CompleteSuccess {
                job_id,
                attempt,
                source,
            },
            "success",
            "successful handler completion lost lease ownership before persistence",
        ),
        JobCompletionPersistenceOperation::Failure => (
            WorkerError::CompleteFailure {
                job_id,
                attempt,
                source,
            },
            "failure",
            "handler failure completion lost lease ownership before persistence",
        ),
        JobCompletionPersistenceOperation::Continuation => {
            return log_continuation_persist_error(job, source, lease_owner_mismatch);
        }
    };
    let warning = if lease_owner_mismatch {
        format_args!("{lease_lost_message}")
    } else if release_conflict {
        format_args!(
            "job {kind} completion conflicted with workflow cancellation; leaving lease for reaper recovery"
        )
    } else {
        error!(%error, cause = %error.diagnostic_cause(), %job_id, "failed to mark job {kind}");
        return;
    };
    warn!(%error, cause = %error.diagnostic_cause(), %job_id, "{warning}");
}

fn log_invalid_continuation(job: &jobs::JobQueueRecord, failure: &JobFailure) {
    warn!(
        job_id = %job.id,
        attempt = job.attempt,
        failure_code = failure.code,
        failure_message = %failure.message,
        "handler returned an invalid continuation; marking job terminal"
    );
}

fn log_continuation_persist_error(
    job: &jobs::JobQueueRecord,
    error: runledger_postgres::Error,
    lease_owner_mismatch: bool,
) {
    let error = WorkerError::CompleteContinuation {
        job_id: job.id,
        attempt: job.attempt,
        source: error,
    };
    if lease_owner_mismatch {
        warn!(
            %error,
            cause = %error.diagnostic_cause(),
            job_id = %job.id,
            run_number = job.run_number,
            attempt = job.attempt,
            "successful handler continuation lost lease ownership before persistence"
        );
    } else {
        error!(
            %error,
            cause = %error.diagnostic_cause(),
            job_id = %job.id,
            run_number = job.run_number,
            attempt = job.attempt,
            "failed to persist successful handler continuation; leaving job leased for recovery"
        );
    }
}

fn log_continuation_scheduled(outcome: &jobs::JobContinuationOutcome) {
    info!(
        job_id = %outcome.job_id,
        completed_run_number = outcome.completed_run_number,
        next_run_number = outcome.next_run_number,
        attempt = outcome.attempt,
        next_run_at = %outcome.next_run_at,
        "handler continuation scheduled"
    );
}

fn log_invalid_retry_timing_rewrite(
    job: &jobs::JobQueueRecord,
    failure: &JobFailure,
    invalid_failure: &JobFailure,
) {
    warn!(
        job_id = %job.id,
        attempt = job.attempt,
        original_failure_code = failure.code,
        invalid_retry_timing = ?failure.retry_timing(),
        replacement_failure_code = invalid_failure.code,
        replacement_failure_message = %invalid_failure.message,
        "handler returned invalid retry timing; marking job terminal"
    );
}

fn log_unknown_failure_disposition(job: &jobs::JobQueueRecord) {
    warn!(
        job_id = %job.id,
        job_type = %job.job_type,
        run_number = job.run_number,
        attempt = job.attempt,
        "postgres returned an unknown job failure completion disposition; reporting unknown observer disposition"
    );
}

async fn apply_failure_completion_outcome(
    completion_context: CompletionContext<'_, '_>,
    failure: &JobFailure,
    observation: CompletionObservation<'_>,
    outcome: jobs::JobFailureCompletionOutcome,
) {
    let effects = failure_completion_post_commit_effects(
        outcome,
        completion_context.context,
        failure,
        observation.duration,
    );
    if effects.has_unknown_disposition {
        log_unknown_failure_disposition(completion_context.job);
    }
    let FailureCompletionPostCommitEffects {
        observer_event,
        dead_letter,
        checkpoint,
        has_unknown_disposition: _,
    } = effects;
    let observers = observation.observers;
    notify_failure_observer(observation, observer_event).await;

    if let Some(dead_letter) = dead_letter {
        let outcome = notify_dead_letter_after_handler_failure(
            completion_context,
            dead_letter,
            checkpoint,
            observers.settlement_registry(),
        )
        .await;
        observers.record_hook("worker_terminal_hook", &outcome);
    }
}
