use batter_core::RedactedDiagnostic;
use runledger_postgres::jobs;
use tokio::time::Duration;
use tracing::warn;

use crate::WorkerError;

pub(super) fn log_running_progress_lease_lost(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(
        %error,
        cause = %error.diagnostic_cause(),
        job_id = %job.id,
        attempt = job.attempt,
        "aborting job before execution because lease ownership was already lost"
    );
}

pub(super) fn log_unstarted_claim_released(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(
        %error,
        cause = %error.diagnostic_cause(),
        job_id = %job.id,
        attempt = job.attempt,
        "running progress could not be persisted; released unstarted claim back to pending"
    );
}

pub(super) fn log_unstarted_claim_release_not_applicable(
    error: &WorkerError,
    release_error: &WorkerError,
    job: &jobs::JobQueueRecord,
) {
    warn!(
        %error,
        cause = %error.diagnostic_cause(),
        %release_error,
        release_cause = %release_error.diagnostic_cause(),
        job_id = %job.id,
        attempt = job.attempt,
        "running progress could not be persisted; unstarted release no longer applies because the claimed attempt no longer holds an unstarted lease"
    );
}

pub(super) fn log_unstarted_claim_left_for_reaper(
    error: &WorkerError,
    release_error: &WorkerError,
    job: &jobs::JobQueueRecord,
) {
    warn!(
        %error,
        cause = %error.diagnostic_cause(),
        %release_error,
        release_cause = %release_error.diagnostic_cause(),
        job_id = %job.id,
        attempt = job.attempt,
        "running progress could not be persisted; leaving claim for reaper recovery"
    );
}

pub(super) fn log_heartbeat_budget_exceeded(
    job: &jobs::JobQueueRecord,
    heartbeat_budget: Duration,
) {
    warn!(
        job_id = %job.id,
        attempt = job.attempt,
        heartbeat_budget_ms = heartbeat_budget.as_millis(),
        "aborting job because lease heartbeat exceeded its maintenance budget"
    );
}

pub(super) fn log_heartbeat_lost_lease(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(
        %error,
        cause = %error.diagnostic_cause(),
        job_id = %job.id,
        "job heartbeat lost lease ownership"
    );
}

pub(super) fn log_heartbeat_persist_abort(error: &WorkerError, job: &jobs::JobQueueRecord) {
    warn!(
        %error,
        cause = %error.diagnostic_cause(),
        job_id = %job.id,
        "aborting job because lease heartbeat could not be persisted"
    );
}
