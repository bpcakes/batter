//! Expectations from the seeded columns, independent of the database readers.
//! A status change can contradict several columns. Any actual contradiction
//! may be diagnosed first. Single-column probes require their exact cause.
use runledger_core::jobs::JobStatus;
use runledger_postgres::{JobLeaseDecodeError as Cause, JobLeaseTimestampField as Field};

use super::cells::RowSpec;
use super::domain::{
    AttemptRowClass, OwnerClass, StageClass, StartTime, StatusClass, TimestampClass,
};
use super::observe::ReadBack;
use super::oracle::LEASE_DECODE_CODE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordFault {
    Lease(Cause),
    UnknownStage,
}

impl RecordFault {
    pub fn matches_error(self, error: &super::observe::ObservedError) -> bool {
        matches!(error, super::observe::ObservedError::Query(q) if
            q.domain(runledger_postgres::QueryErrorCategory::Internal, None)
            && self.matches(q.code, q.decode))
    }

    /// A reaper deferral exposes only the public code and lease cause.
    pub fn matches(self, code: &str, cause: Option<Cause>) -> bool {
        match self {
            Self::Lease(expected) => code == LEASE_DECODE_CODE && cause == Some(expected),
            Self::UnknownStage => code == "job.invalid_stage" && cause.is_none(),
        }
    }
}

impl RowSpec {
    fn lease_faults(&self) -> Vec<Cause> {
        use TimestampClass::Null;
        let mut faults = Vec::new();
        let mut require = |invalid, cause| {
            if invalid {
                faults.push(cause);
            }
        };
        let status = match self.status {
            StatusClass::Pending => JobStatus::Pending,
            StatusClass::Leased => JobStatus::Leased,
            StatusClass::Succeeded => JobStatus::Succeeded,
            StatusClass::DeadLettered => JobStatus::DeadLettered,
            StatusClass::Canceled => JobStatus::Canceled,
        };
        match status {
            JobStatus::Pending => {
                require(
                    self.worker_id != OwnerClass::Null,
                    Cause::PendingHasLeaseOwner,
                );
                require(self.lease_expires_at != Null, Cause::PendingHasLeaseExpiry);
                require(self.last_heartbeat_at != Null, Cause::PendingHasHeartbeat);
                require(self.finished_at != Null, Cause::PendingHasFinishedAt);
            }
            JobStatus::Leased => {
                require(
                    self.worker_id == OwnerClass::Null,
                    Cause::LeasedMissingOwner,
                );
                require(
                    matches!(
                        self.worker_id,
                        OwnerClass::Empty | OwnerClass::Spaces | OwnerClass::Tab
                    ),
                    Cause::LeasedBlankOwner,
                );
                require(self.lease_expires_at == Null, Cause::LeasedMissingExpiry);
                require(
                    self.last_heartbeat_at == Null,
                    Cause::LeasedMissingHeartbeat,
                );
                require(self.started_at == Null, Cause::LeasedMissingStartedAt);
                require(self.finished_at != Null, Cause::LeasedHasFinishedAt);
            }
            JobStatus::Succeeded | JobStatus::DeadLettered | JobStatus::Canceled => {
                require(
                    self.worker_id != OwnerClass::Null,
                    Cause::TerminalHasLeaseOwner { status },
                );
                require(
                    self.last_heartbeat_at != Null,
                    Cause::TerminalHasHeartbeat { status },
                );
                require(
                    self.finished_at == Null,
                    Cause::TerminalMissingFinishedAt { status },
                );
                if status == JobStatus::Canceled {
                    require(
                        self.attempt == 0 && self.lease_expires_at != Null,
                        Cause::CanceledQuiescenceWithoutAttempt,
                    );
                } else {
                    require(
                        self.lease_expires_at != Null,
                        Cause::TerminalHasLeaseExpiry { status },
                    );
                    require(
                        self.started_at == Null,
                        Cause::TerminalMissingStartedAt { status },
                    );
                }
            }
        }
        match status {
            JobStatus::Pending | JobStatus::Canceled => {
                require(self.attempt < 0, Cause::NegativeAttempt { status });
                require(
                    self.attempt == 0 && self.started_at != Null,
                    Cause::UnattemptedRowHasStartedAt { status },
                );
                require(
                    self.attempt > 0 && self.started_at == Null,
                    Cause::AttemptedRowMissingStartedAt { status },
                );
            }
            _ => require(self.attempt <= 0, Cause::NonPositiveAttempt { status }),
        }
        // Range and structural contradictions are independent. An entry point
        // can check either first, even when the column must be absent.
        for (value, field) in [
            (self.next_run_at, Field::NextRunAt),
            (self.started_at, Field::StartedAt),
            (self.finished_at, Field::FinishedAt),
            (self.lease_expires_at, Field::LeaseExpiresAt),
            (self.last_heartbeat_at, Field::LastHeartbeatAt),
        ] {
            require(
                matches!(
                    value,
                    TimestampClass::Infinity
                        | TimestampClass::NegativeInfinity
                        | TimestampClass::BeyondChrono
                ),
                Cause::TimestampOutOfRange { field },
            );
        }
        faults
    }

    pub fn record_faults(&self) -> Vec<RecordFault> {
        let mut faults: Vec<_> = self
            .lease_faults()
            .into_iter()
            .map(RecordFault::Lease)
            .collect();
        if self.stage == StageClass::Unknown {
            faults.push(RecordFault::UnknownStage);
        }
        faults
    }

    pub fn settlement_faults(&self) -> Vec<RecordFault> {
        let mut faults = self.record_faults();
        if self.status == StatusClass::Leased {
            faults.extend(attempt_decode(self).map(RecordFault::Lease));
        }
        faults
    }

    pub fn started_without_renewal_heartbeat(&self) -> bool {
        let start = match (self.attempt_row.class, self.legacy_event.first()) {
            (AttemptRowClass::PrestartStarted(t) | AttemptRowClass::DirectStarted(t), _)
            | (AttemptRowClass::DirectUnstarted, Some(t)) => Some(t),
            _ => None,
        };
        let instant =
            |sql: &str| chrono::DateTime::parse_from_str(sql, "%Y-%m-%d %H:%M:%S%#z").ok();
        self.stage == StageClass::Running
            && self
                .last_heartbeat_at
                .sql()
                .and_then(instant)
                .zip(start.and_then(|t| instant(t.sql())))
                .is_some_and(|(heartbeat, started)| heartbeat <= started)
    }

    pub fn expects_read(&self, read: &ReadBack) -> bool {
        let faults = self.record_faults();
        match read {
            ReadBack::Rejected(err) => faults.iter().any(|f| f.matches_error(err)),
            ReadBack::Decodes {
                status,
                stage,
                run_number,
                attempt,
                max_attempts,
                owner,
            } => {
                faults.is_empty()
                    && stage.as_db_value() == self.stage.sql()
                    && status.as_db_value() == self.status.sql()
                    && *run_number == self.run_number
                    && *attempt == self.attempt
                    && *max_attempts == self.max_attempts
                    && owner.as_deref() == self.worker_id.sql()
            }
            ReadBack::Inconsistent | ReadBack::Panicked(_) | ReadBack::Missing => false,
        }
    }
}

fn attempt_decode(spec: &RowSpec) -> Option<Cause> {
    match (spec.attempt_row.class, spec.legacy_event.first()) {
        (AttemptRowClass::Absent, _) => Some(Cause::MissingAttemptRow),
        (AttemptRowClass::PrestartUnstarted, Some(_)) => {
            Some(Cause::PrestartAttemptHasLegacyStartEvent)
        }
        (AttemptRowClass::DirectStarted(time) | AttemptRowClass::PrestartStarted(time), _)
        | (AttemptRowClass::DirectUnstarted, Some(time))
            if matches!(
                time,
                StartTime::Infinity | StartTime::NegativeInfinity | StartTime::BeyondChrono
            ) =>
        {
            Some(Cause::TimestampOutOfRange {
                field: Field::ExecutionStartedAt,
            })
        }
        _ => None,
    }
}

#[test]
fn nonfinite_pending_expiry_has_both_a_structural_and_a_range_fault() {
    use super::cells::{BatchLimit, ClaimEntry, EntryPoint, base_spec};
    let mut spec = base_spec(EntryPoint::Claim(ClaimEntry::Direct, BatchLimit::One));
    spec.lease_expires_at = TimestampClass::Infinity;
    let faults = spec.record_faults();
    assert!(faults.contains(&RecordFault::Lease(Cause::PendingHasLeaseExpiry)));
    assert!(
        faults.contains(&RecordFault::Lease(Cause::TimestampOutOfRange {
            field: Field::LeaseExpiresAt
        }))
    );
}

#[test]
fn a_missing_attempt_is_an_independent_settlement_fault() {
    use super::cells::{EntryPoint, Factor, base_spec};
    let spec = Factor::ZeroAttemptWithoutAttemptRow.apply(base_spec(EntryPoint::ReleaseUnstarted));
    let missing = RecordFault::Lease(Cause::MissingAttemptRow);
    let invalid = RecordFault::Lease(Cause::NonPositiveAttempt {
        status: JobStatus::Leased,
    });
    assert_eq!(spec.record_faults(), [invalid]);
    let settlement = spec.settlement_faults();
    assert!(settlement.contains(&invalid) && settlement.contains(&missing));
}
