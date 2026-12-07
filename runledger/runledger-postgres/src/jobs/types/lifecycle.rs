use std::time::Duration;

use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobFailureKind, JobRetryTiming, JobStage, JobTypeName};
use serde_json::Value;
use sqlx::types::Uuid;

/// Exact identity of a live job lease used to fence lifecycle mutations to one attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobLeaseIdentity<'a> {
    pub job_id: Uuid,
    pub run_number: i32,
    pub attempt: i32,
    pub worker_id: &'a str,
}

impl<'a> JobLeaseIdentity<'a> {
    #[must_use]
    pub const fn new(job_id: Uuid, run_number: i32, attempt: i32, worker_id: &'a str) -> Self {
        Self {
            job_id,
            run_number,
            attempt,
            worker_id,
        }
    }
}

/// Progress, checkpoint, and audit state committed atomically with `RUNNING` via
/// [`crate::jobs::mark_job_running`]; do not split across separate writes.
#[derive(Clone, Debug)]
pub struct JobRunningUpdate<'a> {
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub checkpoint: Option<&'a Value>,
}

/// In-flight progress and checkpoint update that leaves the job stage unchanged.
/// Use [`JobRunningUpdate`] with [`crate::jobs::mark_job_running`] on start.
#[derive(Clone, Debug)]
pub struct JobOrdinaryProgressUpdate<'a> {
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub checkpoint: Option<&'a Value>,
}

#[deprecated(
    since = "0.11.0",
    note = "use JobRunningUpdate with mark_job_running for RUNNING, or JobOrdinaryProgressUpdate with update_job_ordinary_progress for ordinary progress"
)]
#[derive(Clone, Debug)]
pub struct JobProgressUpdate<'a> {
    pub stage: Option<JobStage>,
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub checkpoint: Option<&'a Value>,
}

#[derive(Clone, Debug)]
pub struct JobCompletionUpdate<'a> {
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub checkpoint: Option<&'a Value>,
    pub output: Option<&'a Value>,
}

#[derive(Clone, Debug)]
pub struct JobContinuationUpdate<'a> {
    /// Delay before the next run becomes claimable (`0` means immediate); out-of-range
    /// timestamps fail with `job.invalid_continuation_delay`.
    pub delay: Duration,
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub checkpoint: Option<&'a Value>,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct JobContinuationOutcome {
    pub job_id: Uuid,
    pub job_type: JobTypeName,
    pub organization_id: Option<Uuid>,
    pub completed_run_number: i32,
    pub next_run_number: i32,
    pub attempt: i32,
    pub max_attempts: i32,
    pub next_run_at: DateTime<Utc>,
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct JobSuccessCompletionOutcome {
    pub job_id: Uuid,
    pub job_type: JobTypeName,
    pub organization_id: Option<Uuid>,
    pub run_number: i32,
    pub attempt: i32,
    pub max_attempts: i32,
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
}

/// Failure details for lifecycle persistence; Postgres schedules retries using the later
/// of `policy_retry_delay_ms` and the optional `retry_timing` lower bound.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct JobFailureUpdate<'a> {
    pub kind: JobFailureKind,
    pub code: &'a str,
    pub message: &'a str,
    pub retry_timing: Option<JobRetryTiming>,
    pub policy_retry_delay_ms: Option<i32>,
}

impl<'a> JobFailureUpdate<'a> {
    #[must_use]
    pub const fn new(
        kind: JobFailureKind,
        code: &'a str,
        message: &'a str,
        policy_retry_delay_ms: Option<i32>,
    ) -> Self {
        Self {
            kind,
            code,
            message,
            retry_timing: None,
            policy_retry_delay_ms,
        }
    }

    #[must_use]
    pub const fn with_retry_timing(mut self, retry_timing: JobRetryTiming) -> Self {
        self.retry_timing = Some(retry_timing);
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum JobFailureCompletionDisposition {
    RetryScheduled {
        retry_delay_ms: i32,
        next_run_at: DateTime<Utc>,
    },
    RetryScheduledAt {
        requested_retry_at: DateTime<Utc>,
        next_run_at: DateTime<Utc>,
    },
    DeadLettered {
        reason: runledger_core::jobs::JobDeadLetterReason,
    },
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct JobFailureCompletionOutcome {
    pub job_id: Uuid,
    pub job_type: JobTypeName,
    pub organization_id: Option<Uuid>,
    pub run_number: i32,
    pub attempt: i32,
    pub max_attempts: i32,
    pub failure_kind: JobFailureKind,
    pub failure_code: String,
    pub failure_message: String,
    pub checkpoint: Option<Value>,
    pub disposition: JobFailureCompletionDisposition,
}

#[cfg(test)]
mod job_lease_identity_tests {
    use super::*;

    #[test]
    fn construction_retains_each_lease_fence() {
        let identity = JobLeaseIdentity::new(Uuid::nil(), 7, 3, "worker-identity-test");

        assert_eq!(identity.job_id, Uuid::nil());
        assert_eq!(identity.run_number, 7);
        assert_eq!(identity.attempt, 3);
        assert_eq!(identity.worker_id, "worker-identity-test");
    }
}
