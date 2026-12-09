use std::time::Duration;

use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobFailureKind, JobRetryTiming, JobTypeName};
use serde_json::Value;
use sqlx::types::Uuid;

/// Exact identity of a live job lease.
///
/// Lifecycle mutations use every field to fence an operation to one claimed
/// attempt. Reusing this value avoids accidentally pairing a job identifier
/// with the run, attempt, or worker from another lease.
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

/// The progress, checkpoint, and audit data committed with a `RUNNING`
/// transition.
///
/// [`crate::jobs::mark_job_running`] persists this update atomically with the
/// stage transition and execution-start marker. Do not split that transition
/// into a stage-only call followed by an ordinary progress update: a crash
/// between separate writes would lose the durable resume state for the started
/// attempt.
///
/// Migration: replace `JobProgressUpdate { stage: Some(JobStage::Running), .. }`
/// with `JobRunningUpdate` and [`crate::jobs::mark_job_running`], or its
/// `_for_lease` form. No stage-bearing shim is retained because it would restore
/// arbitrary stage writes through a progress operation.
#[derive(Clone, Debug)]
pub struct JobRunningUpdate<'a> {
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub checkpoint: Option<&'a Value>,
}

/// An ordinary in-flight progress and checkpoint update.
///
/// This input intentionally cannot change a job stage. Use
/// [`JobRunningUpdate`] with [`crate::jobs::mark_job_running`] when execution
/// starts so the `RUNNING` transition and durable resume state remain one
/// transaction.
///
/// Migration: replace `JobProgressUpdate { stage: None, .. }` with
/// `JobOrdinaryProgressUpdate`; ordinary progress has no stage field. Completion
/// and rescheduling belong to their lifecycle operations, not progress updates.
///
/// ```compile_fail,E0432
/// use runledger_postgres::jobs::JobProgressUpdate;
/// ```
///
/// ```compile_fail,E0432
/// use runledger_postgres::prelude::JobProgressUpdate;
/// ```
///
/// ```compile_fail,E0560
/// use runledger_core::jobs::JobStage;
/// use runledger_postgres::jobs::JobOrdinaryProgressUpdate;
/// let update = JobOrdinaryProgressUpdate {
///     stage: Some(JobStage::Scheduled),
///     progress_done: None, progress_total: None, checkpoint: None,
/// };
/// ```
#[derive(Clone, Debug)]
pub struct JobOrdinaryProgressUpdate<'a> {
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
    /// How long to wait before the next run becomes claimable. Zero means the
    /// next run is immediately eligible. Delays whose resulting timestamp is
    /// outside the persistence driver's representable range are rejected with
    /// `job.invalid_continuation_delay`.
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

/// Positive policy backoff and an optional handler-requested lower bound for the next attempt.
#[derive(Clone, Copy, Debug)]
pub struct JobFailureRetry {
    policy_delay_ms: i32,
    pub retry_timing: Option<JobRetryTiming>,
}

impl JobFailureRetry {
    /// Constructs retry input. Returns `job.invalid_retry_timing` for a nonpositive delay.
    pub fn new(policy_delay_ms: i32, retry_timing: Option<JobRetryTiming>) -> crate::Result<Self> {
        Self::checked_new(policy_delay_ms, retry_timing).ok_or_else(|| {
            crate::jobs::errors::invalid_retry_timing_error(format!(
                "policy retry delay must be greater than zero, got {policy_delay_ms}"
            ))
        })
    }

    /// Constructs retry input in const or runtime contexts. Returns `None` for a nonpositive delay.
    #[must_use]
    pub const fn checked_new(
        policy_delay_ms: i32,
        retry_timing: Option<JobRetryTiming>,
    ) -> Option<Self> {
        if policy_delay_ms <= 0 {
            return None;
        }
        Some(Self {
            policy_delay_ms,
            retry_timing,
        })
    }

    #[must_use]
    pub const fn policy_delay_ms(self) -> i32 {
        self.policy_delay_ms
    }
}

/// Retry-capable failures require a policy even when the database may find the attempt exhausted.
#[derive(Clone, Copy, Debug)]
pub enum JobFailureUpdateKind {
    Retryable(JobFailureRetry),
    Timeout(JobFailureRetry),
    LeaseExpired(JobFailureRetry),
    Terminal,
    Panicked,
}

impl JobFailureUpdateKind {
    pub(in crate::jobs) const fn classify(self) -> (JobFailureKind, Option<JobFailureRetry>) {
        match self {
            Self::Retryable(retry) => (JobFailureKind::Retryable, Some(retry)),
            Self::Timeout(retry) => (JobFailureKind::Timeout, Some(retry)),
            Self::LeaseExpired(retry) => (JobFailureKind::LeaseExpired, Some(retry)),
            Self::Terminal => (JobFailureKind::Terminal, None),
            Self::Panicked => (JobFailureKind::Panicked, None),
        }
    }
}

/// Failure details to persist for the leased attempt.
#[derive(Clone, Debug)]
pub struct JobFailureUpdate<'a> {
    pub kind: JobFailureUpdateKind,
    pub code: &'a str,
    pub message: &'a str,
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
