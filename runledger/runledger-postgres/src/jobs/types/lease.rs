use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobStage, JobStatus, JobTypeName};
use serde_json::Value;
use sqlx::types::Uuid;

/// Positive attempt count and first-claim timestamp retained on a `PENDING` or
/// `CANCELED` job run after at least one attempt has been claimed.
///
/// An unattempted run (`attempt == 0`) has no `started_at` timestamp and
/// therefore carries `None` rather than a `JobPriorAttempt`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JobPriorAttempt {
    attempt: i32,
    started_at: DateTime<Utc>,
}

impl JobPriorAttempt {
    /// Constructs a validated prior-attempt summary.
    ///
    /// Returns `None` unless `attempt > 0`.
    #[must_use]
    pub const fn new(attempt: i32, started_at: DateTime<Utc>) -> Option<Self> {
        if attempt > 0 {
            Some(Self {
                attempt,
                started_at,
            })
        } else {
            None
        }
    }

    /// Positive 1-based attempt count recorded on this run before it returned
    /// to `PENDING` or became `CANCELED`.
    #[must_use]
    pub const fn attempt(self) -> i32 {
        self.attempt
    }

    /// Timestamp of the first claim in this run.
    #[must_use]
    pub const fn started_at(self) -> DateTime<Utc> {
        self.started_at
    }
}

/// Pre-cancellation lease and attempt provenance recorded on a
/// [`JobLeaseState::Canceled`] row.
///
/// A cancellation quiescence marker (`lease_expires_at` on `CANCELED` rows) is
/// representable only when cancellation interrupted a live lease, never on an
/// unattempted job.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CanceledJobLease {
    /// Canceled while `PENDING` before any attempt was claimed (`attempt == 0`).
    PendingUnstarted,
    /// Canceled while `PENDING` after at least one prior attempt.
    PendingAfterAttempt(JobPriorAttempt),
    /// Canceled while `LEASED`; `quiescence_until` retains the interrupted
    /// lease's original expiry so compare-and-requeue waits for quiescence.
    Leased {
        prior_attempt: JobPriorAttempt,
        quiescence_until: DateTime<Utc>,
    },
}

impl CanceledJobLease {
    /// Attempt count reached before cancellation (`0` for [`Self::PendingUnstarted`]).
    #[must_use]
    pub const fn attempt(self) -> i32 {
        match self {
            Self::PendingUnstarted => 0,
            Self::PendingAfterAttempt(prior)
            | Self::Leased {
                prior_attempt: prior,
                ..
            } => prior.attempt(),
        }
    }

    /// Timestamp of the first claim in this run, if it was ever claimed.
    #[must_use]
    pub const fn started_at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::PendingUnstarted => None,
            Self::PendingAfterAttempt(prior)
            | Self::Leased {
                prior_attempt: prior,
                ..
            } => Some(prior.started_at()),
        }
    }

    /// Original lease expiry retained as a cancellation-quiescence deadline,
    /// present only when cancellation interrupted a live lease.
    #[must_use]
    pub const fn quiescence_until(self) -> Option<DateTime<Utc>> {
        match self {
            Self::PendingUnstarted | Self::PendingAfterAttempt(_) => None,
            Self::Leased {
                quiescence_until, ..
            } => Some(quiescence_until),
        }
    }
}

/// Exhaustive lease and lifecycle state decoded from one `job_queue` row.
///
/// Every variant carries only the columns that are valid for that status:
/// scheduling `next_run_at` belongs to [`Self::Pending`]; active lease
/// ownership, expiry, and heartbeat exist only on [`Self::Leased`]; completion
/// timestamps belong to terminal states; and cancellation quiescence exists
/// only on [`Self::Canceled`] via [`CanceledJobLease::Leased`].
///
/// Migration: `JobQueueRecord` previously exposed independent `status`,
/// `attempt`, `next_run_at`, `lease_expires_at`, `last_heartbeat_at`,
/// `worker_id`, `started_at`, and `finished_at` fields. Match on
/// [`JobQueueRecord::lease`] or call its accessors (`status()`, `attempt()`,
/// `next_run_at()`, `owner()`, `lease_expiry()`, `last_heartbeat_at()`,
/// `started_at()`, `finished_at()`, `quiescence_until()`).
///
/// # Example
///
/// ```
/// use chrono::Utc;
/// use runledger_core::jobs::JobStatus;
/// use runledger_postgres::jobs::JobLeaseState;
///
/// let now = Utc::now();
/// let state = JobLeaseState::Leased {
///     owner: "worker-1".to_owned(),
///     expiry: now,
///     heartbeat: now,
///     started_at: now,
///     attempt: 1,
/// };
/// assert_eq!(state.status(), JobStatus::Leased);
/// assert_eq!(state.owner(), Some("worker-1"));
/// assert_eq!(state.quiescence_until(), None);
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JobLeaseState {
    /// Waiting in the queue; holds no active lease or owner.
    Pending {
        /// Earliest time at which a worker may claim this run.
        next_run_at: DateTime<Utc>,
        /// Present when this run returned to `PENDING` after at least one
        /// prior attempt; `None` before the first claim.
        prior_attempt: Option<JobPriorAttempt>,
    },
    /// Actively leased by a worker for the current attempt.
    Leased {
        /// Non-blank worker identifier holding the lease.
        owner: String,
        /// Lease expiry deadline.
        expiry: DateTime<Utc>,
        /// Most recent heartbeat timestamp (initialized at claim time).
        heartbeat: DateTime<Utc>,
        /// Timestamp of the first claim in this run.
        started_at: DateTime<Utc>,
        /// Positive 1-based attempt number for this lease.
        attempt: i32,
    },
    /// Completed successfully.
    Succeeded {
        /// Positive 1-based attempt number that completed this run.
        attempt: i32,
        /// Timestamp of the first claim in this run.
        started_at: DateTime<Utc>,
        /// Timestamp when the job succeeded.
        finished_at: DateTime<Utc>,
    },
    /// Exhausted or non-retryably failed and moved to dead-letter.
    DeadLettered {
        /// Positive 1-based attempt number that dead-lettered this run.
        attempt: i32,
        /// Timestamp of the first claim in this run.
        started_at: DateTime<Utc>,
        /// Timestamp when the job was dead-lettered.
        finished_at: DateTime<Utc>,
    },
    /// Canceled before completion.
    Canceled {
        /// Timestamp when the job was canceled.
        finished_at: DateTime<Utc>,
        /// Lease and attempt state at the moment of cancellation, including
        /// any live-lease quiescence deadline.
        canceled_lease: CanceledJobLease,
    },
}

impl JobLeaseState {
    /// Persisted [`JobStatus`] corresponding to this state.
    #[must_use]
    pub const fn status(&self) -> JobStatus {
        match self {
            Self::Pending { .. } => JobStatus::Pending,
            Self::Leased { .. } => JobStatus::Leased,
            Self::Succeeded { .. } => JobStatus::Succeeded,
            Self::DeadLettered { .. } => JobStatus::DeadLettered,
            Self::Canceled { .. } => JobStatus::Canceled,
        }
    }

    /// Attempt count recorded on this run (`0` before the first claim).
    #[must_use]
    pub const fn attempt(&self) -> i32 {
        match self {
            Self::Pending {
                prior_attempt: Some(prior),
                ..
            } => prior.attempt(),
            Self::Pending {
                prior_attempt: None,
                ..
            } => 0,
            Self::Leased { attempt, .. }
            | Self::Succeeded { attempt, .. }
            | Self::DeadLettered { attempt, .. } => *attempt,
            Self::Canceled { canceled_lease, .. } => canceled_lease.attempt(),
        }
    }

    /// Scheduled claim eligibility timestamp, present only when [`Self::Pending`].
    #[must_use]
    pub const fn next_run_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Pending { next_run_at, .. } => Some(*next_run_at),
            Self::Leased { .. }
            | Self::Succeeded { .. }
            | Self::DeadLettered { .. }
            | Self::Canceled { .. } => None,
        }
    }

    /// Active lease owner, present only when [`Self::Leased`].
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        match self {
            Self::Leased { owner, .. } => Some(owner.as_str()),
            Self::Pending { .. }
            | Self::Succeeded { .. }
            | Self::DeadLettered { .. }
            | Self::Canceled { .. } => None,
        }
    }

    /// Active lease expiry deadline, present only when [`Self::Leased`].
    ///
    /// Cancellation quiescence markers are intentionally excluded here; read
    /// them through [`Self::quiescence_until`].
    #[must_use]
    pub const fn lease_expiry(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Leased { expiry, .. } => Some(*expiry),
            Self::Pending { .. }
            | Self::Succeeded { .. }
            | Self::DeadLettered { .. }
            | Self::Canceled { .. } => None,
        }
    }

    /// Active lease heartbeat timestamp, present only when [`Self::Leased`].
    #[must_use]
    pub const fn last_heartbeat_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Leased { heartbeat, .. } => Some(*heartbeat),
            Self::Pending { .. }
            | Self::Succeeded { .. }
            | Self::DeadLettered { .. }
            | Self::Canceled { .. } => None,
        }
    }

    /// First-claim timestamp for this run, if it has ever been claimed.
    #[must_use]
    pub const fn started_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Pending {
                prior_attempt: Some(prior),
                ..
            } => Some(prior.started_at()),
            Self::Pending {
                prior_attempt: None,
                ..
            } => None,
            Self::Leased { started_at, .. }
            | Self::Succeeded { started_at, .. }
            | Self::DeadLettered { started_at, .. } => Some(*started_at),
            Self::Canceled { canceled_lease, .. } => canceled_lease.started_at(),
        }
    }

    /// Terminal completion timestamp, present on terminal states only.
    #[must_use]
    pub const fn finished_at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Pending { .. } | Self::Leased { .. } => None,
            Self::Succeeded { finished_at, .. }
            | Self::DeadLettered { finished_at, .. }
            | Self::Canceled { finished_at, .. } => Some(*finished_at),
        }
    }

    /// Cancellation quiescence deadline retained when cancellation interrupted
    /// a live lease; `None` for non-canceled rows and jobs canceled while
    /// `PENDING`.
    #[must_use]
    pub const fn quiescence_until(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Canceled { canceled_lease, .. } => canceled_lease.quiescence_until(),
            Self::Pending { .. }
            | Self::Leased { .. }
            | Self::Succeeded { .. }
            | Self::DeadLettered { .. } => None,
        }
    }
}

/// Decoded `job_queue` row with exhaustive lease and lifecycle state in
/// [`Self::lease`].
///
/// Migration: `JobQueueRecord` previously carried independent `status`,
/// `attempt`, `next_run_at`, `lease_expires_at`, `last_heartbeat_at`,
/// `worker_id`, `started_at`, and `finished_at` fields. Read them through
/// `record.lease` (`JobLeaseState`) or the accessors `record.status()`,
/// `record.attempt()`, `record.next_run_at()`, `record.owner()`,
/// `record.lease_expiry()`, `record.last_heartbeat_at()`,
/// `record.started_at()`, `record.finished_at()`, and
/// `record.quiescence_until()`.
#[derive(Clone, Debug)]
pub struct JobQueueRecord {
    pub id: Uuid,
    pub job_type: JobTypeName,
    pub organization_id: Option<Uuid>,
    pub payload: Value,
    pub priority: i32,
    pub run_number: i32,
    pub max_attempts: i32,
    pub timeout_seconds: i32,
    pub lease: JobLeaseState,
    pub stage: JobStage,
    pub progress_done: Option<i64>,
    pub progress_total: Option<i64>,
    pub progress_pct: Option<f64>,
    pub checkpoint: Option<Value>,
    pub output: Option<Value>,
    pub idempotency_key: Option<String>,
    pub status_reason: Option<String>,
    pub last_error_code: Option<String>,
    pub last_error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl JobQueueRecord {
    /// Persisted [`JobStatus`] decoded in [`Self::lease`].
    #[must_use]
    pub const fn status(&self) -> JobStatus {
        self.lease.status()
    }

    /// Attempt count decoded in [`Self::lease`].
    #[must_use]
    pub const fn attempt(&self) -> i32 {
        self.lease.attempt()
    }

    /// Scheduled claim eligibility timestamp when [`Self::lease`] is [`JobLeaseState::Pending`].
    #[must_use]
    pub const fn next_run_at(&self) -> Option<DateTime<Utc>> {
        self.lease.next_run_at()
    }

    /// Active lease owner when [`Self::lease`] is [`JobLeaseState::Leased`].
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.lease.owner()
    }

    /// Active lease expiry when [`Self::lease`] is [`JobLeaseState::Leased`].
    #[must_use]
    pub const fn lease_expiry(&self) -> Option<DateTime<Utc>> {
        self.lease.lease_expiry()
    }

    /// Active lease heartbeat when [`Self::lease`] is [`JobLeaseState::Leased`].
    #[must_use]
    pub const fn last_heartbeat_at(&self) -> Option<DateTime<Utc>> {
        self.lease.last_heartbeat_at()
    }

    /// First-claim timestamp for this run, if claimed at least once.
    #[must_use]
    pub const fn started_at(&self) -> Option<DateTime<Utc>> {
        self.lease.started_at()
    }

    /// Terminal completion timestamp, if terminal.
    #[must_use]
    pub const fn finished_at(&self) -> Option<DateTime<Utc>> {
        self.lease.finished_at()
    }

    /// Cancellation quiescence deadline when cancellation interrupted a live lease.
    #[must_use]
    pub const fn quiescence_until(&self) -> Option<DateTime<Utc>> {
        self.lease.quiescence_until()
    }
}
