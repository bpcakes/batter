use std::fmt;

use runledger_core::jobs::JobStatus;

/// Lease or attempt timestamp column whose persisted PostgreSQL value fell
/// outside representable finite UTC timestamps (such as `-infinity` or
/// `infinity`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobLeaseTimestampField {
    NextRunAt,
    /// Migration: exhaustive matches on `JobLeaseTimestampField` must handle this reaper retry deadline.
    ReapDeferredUntil,
    LeaseExpiresAt,
    LastHeartbeatAt,
    StartedAt,
    FinishedAt,
    ExecutionStartedAt,
}

impl JobLeaseTimestampField {
    #[must_use]
    pub const fn as_column_name(self) -> &'static str {
        match self {
            Self::ReapDeferredUntil => "reap_deferred_until",
            Self::NextRunAt => "next_run_at",
            Self::LeaseExpiresAt => "lease_expires_at",
            Self::LastHeartbeatAt => "last_heartbeat_at",
            Self::StartedAt => "started_at",
            Self::FinishedAt => "finished_at",
            Self::ExecutionStartedAt => "execution_started_persisted_at",
        }
    }
}

/// Typed structural error returned when a persisted `job_queue` or
/// `job_attempts` row contradicts the invariants of its status or attempt
/// phase.
///
/// Every variant names only schema structure and status values, never payload
/// data or lease-owner identifiers, so formatting is safe on diagnostic
/// boundaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobLeaseDecodeError {
    /// A row carried a negative `attempt` count.
    NegativeAttempt { status: JobStatus },
    /// A status that requires at least one claimed attempt carried `attempt <= 0`.
    NonPositiveAttempt { status: JobStatus },
    /// A `PENDING` row carried a non-null `worker_id`.
    PendingHasLeaseOwner,
    /// A `PENDING` row carried a non-null `lease_expires_at`.
    PendingHasLeaseExpiry,
    /// A `PENDING` row carried a non-null `last_heartbeat_at`.
    PendingHasHeartbeat,
    /// A `PENDING` row carried a non-null `finished_at`.
    PendingHasFinishedAt,
    /// A row with `attempt == 0` carried a non-null `started_at`.
    UnattemptedRowHasStartedAt { status: JobStatus },
    /// A row with `attempt > 0` was missing `started_at`.
    AttemptedRowMissingStartedAt { status: JobStatus },
    /// A `LEASED` row was missing `worker_id`.
    LeasedMissingOwner,
    /// A `LEASED` row carried a blank `worker_id`.
    LeasedBlankOwner,
    /// A `LEASED` row was missing `lease_expires_at`.
    LeasedMissingExpiry,
    /// A `LEASED` row was missing `last_heartbeat_at`.
    LeasedMissingHeartbeat,
    /// A `LEASED` row was missing `started_at`.
    LeasedMissingStartedAt,
    /// A `LEASED` row carried a non-null `finished_at`.
    LeasedHasFinishedAt,
    /// A terminal row carried a non-null `worker_id`.
    TerminalHasLeaseOwner { status: JobStatus },
    /// A `SUCCEEDED` or `DEAD_LETTERED` row carried a non-null `lease_expires_at`.
    TerminalHasLeaseExpiry { status: JobStatus },
    /// A terminal row carried a non-null `last_heartbeat_at`.
    TerminalHasHeartbeat { status: JobStatus },
    /// A `SUCCEEDED` or `DEAD_LETTERED` row was missing `started_at`.
    TerminalMissingStartedAt { status: JobStatus },
    /// A terminal row was missing `finished_at`.
    TerminalMissingFinishedAt { status: JobStatus },
    /// A `CANCELED` row with `attempt == 0` carried a non-null quiescence marker.
    CanceledQuiescenceWithoutAttempt,
    /// A status-specific query decoded a different valid [`JobStatus`] than it
    /// expected.
    UnexpectedStatus {
        expected: JobStatus,
        actual: JobStatus,
    },
    /// A `job_attempts.claim_origin` value was not a recognized claim origin.
    InvalidAttemptClaimOrigin,
    /// A `LEASED` row observed by the reaper had no matching `job_attempts` row
    /// for `(job_id, run_number, attempt)`.
    MissingAttemptRow,
    /// A reaper join saw `execution_started_persisted_at` without a joined
    /// `job_attempts.claim_origin`.
    AttemptStartWithoutClaimOrigin,
    /// A `WORKER_PRESTART` attempt had no `execution_started_persisted_at`
    /// marker while carrying a legacy `STAGE_CHANGED (running)` event.
    PrestartAttemptHasLegacyStartEvent,
    /// A lease or attempt timestamp column held a PostgreSQL value outside
    /// representable finite UTC range (such as `-infinity`, `infinity`, or an
    /// out-of-range year).
    TimestampOutOfRange { field: JobLeaseTimestampField },
}

impl fmt::Display for JobLeaseDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NegativeAttempt { status } => write!(
                f,
                "job_queue row with status {} has a negative attempt count",
                status.as_db_value()
            ),
            Self::NonPositiveAttempt { status } => write!(
                f,
                "job_queue row with status {} requires attempt > 0",
                status.as_db_value()
            ),
            Self::PendingHasLeaseOwner => {
                f.write_str("PENDING job_queue row cannot have a lease owner")
            }
            Self::PendingHasLeaseExpiry => {
                f.write_str("PENDING job_queue row cannot have a lease expiry")
            }
            Self::PendingHasHeartbeat => {
                f.write_str("PENDING job_queue row cannot have a lease heartbeat")
            }
            Self::PendingHasFinishedAt => {
                f.write_str("PENDING job_queue row cannot have finished_at")
            }
            Self::UnattemptedRowHasStartedAt { status } => write!(
                f,
                "{} job_queue row with attempt = 0 cannot have started_at",
                status.as_db_value()
            ),
            Self::AttemptedRowMissingStartedAt { status } => write!(
                f,
                "{} job_queue row with attempt > 0 requires started_at",
                status.as_db_value()
            ),
            Self::LeasedMissingOwner => f.write_str("LEASED job_queue row requires worker_id"),
            Self::LeasedBlankOwner => {
                f.write_str("LEASED job_queue row requires a non-blank worker_id")
            }
            Self::LeasedMissingExpiry => {
                f.write_str("LEASED job_queue row requires lease_expires_at")
            }
            Self::LeasedMissingHeartbeat => {
                f.write_str("LEASED job_queue row requires last_heartbeat_at")
            }
            Self::LeasedMissingStartedAt => f.write_str("LEASED job_queue row requires started_at"),
            Self::LeasedHasFinishedAt => {
                f.write_str("LEASED job_queue row cannot have finished_at")
            }
            Self::TerminalHasLeaseOwner { status } => write!(
                f,
                "{} job_queue row cannot have a lease owner",
                status.as_db_value()
            ),
            Self::TerminalHasLeaseExpiry { status } => write!(
                f,
                "{} job_queue row cannot have lease_expires_at",
                status.as_db_value()
            ),
            Self::TerminalHasHeartbeat { status } => write!(
                f,
                "{} job_queue row cannot have last_heartbeat_at",
                status.as_db_value()
            ),
            Self::TerminalMissingStartedAt { status } => write!(
                f,
                "{} job_queue row requires started_at",
                status.as_db_value()
            ),
            Self::TerminalMissingFinishedAt { status } => write!(
                f,
                "{} job_queue row requires finished_at",
                status.as_db_value()
            ),
            Self::CanceledQuiescenceWithoutAttempt => {
                f.write_str("CANCELED job_queue row with attempt = 0 cannot have a quiescence marker")
            }
            Self::UnexpectedStatus { expected, actual } => write!(
                f,
                "expected job_queue status {}, decoded {}",
                expected.as_db_value(),
                actual.as_db_value()
            ),
            Self::InvalidAttemptClaimOrigin => {
                f.write_str("job_attempts row contains an unrecognized claim_origin")
            }
            Self::MissingAttemptRow => {
                f.write_str("LEASED job_queue row has no matching job_attempts row")
            }
            Self::AttemptStartWithoutClaimOrigin => f.write_str(
                "reaper row has execution_started_persisted_at without a job_attempts claim_origin",
            ),
            Self::PrestartAttemptHasLegacyStartEvent => f.write_str(
                "WORKER_PRESTART attempt lacks execution_started_persisted_at but has a legacy running event",
            ),
            Self::TimestampOutOfRange { field } => write!(
                f,
                "persisted job timestamp column {} is outside representable UTC range",
                field.as_column_name()
            ),
        }
    }
}

impl std::error::Error for JobLeaseDecodeError {}
