use chrono::{DateTime, Utc};
use runledger_core::jobs::JobStatus;

use crate::{Error, JobLeaseDecodeError, JobLeaseTimestampField, QueryError, Result};

use super::super::row_decode::parse_job_status;
use super::super::types::{
    CanceledJobLease, JobAttemptNumber, JobLeaseOwner, JobLeaseState, JobPriorAttempt,
};
use super::RawPgTimestamp;

/// Raw correlated status, attempt, lease, and lifecycle columns read from one
/// `job_queue` row.
///
/// Every `job_queue` lease read decodes through [`Self::into_state`] or
/// [`Self::into_leased`] so contradictory persisted rows and out-of-range
/// PostgreSQL timestamps always produce a typed [`JobLeaseDecodeError`].
#[derive(sqlx::FromRow)]
pub(in crate::jobs) struct JobLeaseStateRow {
    pub(in crate::jobs) status: String,
    pub(in crate::jobs) attempt: i32,
    pub(in crate::jobs) next_run_at: RawPgTimestamp,
    pub(in crate::jobs) reap_deferred_until: Option<RawPgTimestamp>,
    pub(in crate::jobs) lease_expires_at: Option<RawPgTimestamp>,
    pub(in crate::jobs) last_heartbeat_at: Option<RawPgTimestamp>,
    pub(in crate::jobs) worker_id: Option<String>,
    pub(in crate::jobs) started_at: Option<RawPgTimestamp>,
    pub(in crate::jobs) finished_at: Option<RawPgTimestamp>,
}

/// Validated active lease columns decoded through [`JobLeaseStateRow::into_leased`].
pub(in crate::jobs) struct LeasedJobState {
    pub(in crate::jobs) owner: JobLeaseOwner,
    #[allow(
        dead_code,
        reason = "kept on the decoded lease snapshot for callers that inspect expiry alongside owner and heartbeat"
    )]
    pub(in crate::jobs) expiry: DateTime<Utc>,
    pub(in crate::jobs) heartbeat: DateTime<Utc>,
    #[allow(
        dead_code,
        reason = "kept on the decoded lease snapshot for callers that inspect started_at alongside owner and heartbeat"
    )]
    pub(in crate::jobs) started_at: DateTime<Utc>,
    pub(in crate::jobs) attempt: JobAttemptNumber,
}

fn decode_error(error: JobLeaseDecodeError) -> Error {
    Error::QueryError(QueryError::from_lease_decode_error(error))
}

struct LeaseColumns {
    attempt: i32,
    next_run_at: RawPgTimestamp,
    reap_deferred_until: Option<RawPgTimestamp>,
    lease_expires_at: Option<RawPgTimestamp>,
    last_heartbeat_at: Option<RawPgTimestamp>,
    worker_id: Option<String>,
    started_at: Option<RawPgTimestamp>,
    finished_at: Option<RawPgTimestamp>,
}

impl JobLeaseStateRow {
    pub(in crate::jobs) fn into_state(self) -> Result<JobLeaseState> {
        let Self {
            status,
            attempt,
            next_run_at,
            reap_deferred_until,
            lease_expires_at,
            last_heartbeat_at,
            worker_id,
            started_at,
            finished_at,
        } = self;
        let status = parse_job_status(status)?;
        if status != JobStatus::Leased && reap_deferred_until.is_some() {
            return Err(decode_error(JobLeaseDecodeError::UnexpectedStatus {
                expected: JobStatus::Leased,
                actual: status,
            }));
        }
        let columns = LeaseColumns {
            attempt,
            next_run_at,
            reap_deferred_until,
            lease_expires_at,
            last_heartbeat_at,
            worker_id,
            started_at,
            finished_at,
        };
        match status {
            JobStatus::Pending => decode_pending(columns),
            JobStatus::Leased => decode_leased(columns),
            JobStatus::Succeeded | JobStatus::DeadLettered => decode_completed(status, columns),
            JobStatus::Canceled => decode_canceled(columns),
        }
    }

    pub(in crate::jobs) fn into_leased(self) -> Result<LeasedJobState> {
        match self.into_state()? {
            JobLeaseState::Leased {
                owner,
                expiry,
                heartbeat,
                started_at,
                attempt,
                ..
            } => Ok(LeasedJobState {
                owner,
                expiry,
                heartbeat,
                started_at,
                attempt,
            }),
            other => Err(decode_error(JobLeaseDecodeError::UnexpectedStatus {
                expected: JobStatus::Leased,
                actual: other.status(),
            })),
        }
    }
}

fn decode_pending(row: LeaseColumns) -> Result<JobLeaseState> {
    if row.worker_id.is_some() {
        return Err(decode_error(JobLeaseDecodeError::PendingHasLeaseOwner));
    }
    if row.lease_expires_at.is_some() {
        return Err(decode_error(JobLeaseDecodeError::PendingHasLeaseExpiry));
    }
    if row.last_heartbeat_at.is_some() {
        return Err(decode_error(JobLeaseDecodeError::PendingHasHeartbeat));
    }
    if row.finished_at.is_some() {
        return Err(decode_error(JobLeaseDecodeError::PendingHasFinishedAt));
    }
    if row.attempt < 0 {
        return Err(decode_error(JobLeaseDecodeError::NegativeAttempt {
            status: JobStatus::Pending,
        }));
    }
    let next_run_at = row
        .next_run_at
        .into_finite(JobLeaseTimestampField::NextRunAt)?;
    let prior_attempt = match (row.attempt, row.started_at) {
        (0, None) => None,
        (0, Some(_)) => {
            return Err(decode_error(
                JobLeaseDecodeError::UnattemptedRowHasStartedAt {
                    status: JobStatus::Pending,
                },
            ));
        }
        (attempt, Some(started_at)) => {
            let started_at = started_at.into_finite(JobLeaseTimestampField::StartedAt)?;
            JobPriorAttempt::new(attempt, started_at)
        }
        (_, None) => {
            return Err(decode_error(
                JobLeaseDecodeError::AttemptedRowMissingStartedAt {
                    status: JobStatus::Pending,
                },
            ));
        }
    };
    Ok(JobLeaseState::Pending {
        next_run_at,
        prior_attempt,
    })
}

fn decode_leased(row: LeaseColumns) -> Result<JobLeaseState> {
    let Some(attempt) = JobAttemptNumber::new(row.attempt) else {
        return Err(decode_error(JobLeaseDecodeError::NonPositiveAttempt {
            status: JobStatus::Leased,
        }));
    };
    if row.finished_at.is_some() {
        return Err(decode_error(JobLeaseDecodeError::LeasedHasFinishedAt));
    }
    let Some(raw_owner) = row.worker_id else {
        return Err(decode_error(JobLeaseDecodeError::LeasedMissingOwner));
    };
    let Some(owner) = JobLeaseOwner::new(raw_owner) else {
        return Err(decode_error(JobLeaseDecodeError::LeasedBlankOwner));
    };
    let Some(expiry) = row.lease_expires_at else {
        return Err(decode_error(JobLeaseDecodeError::LeasedMissingExpiry));
    };
    let expiry = expiry.into_finite(JobLeaseTimestampField::LeaseExpiresAt)?;
    let Some(heartbeat) = row.last_heartbeat_at else {
        return Err(decode_error(JobLeaseDecodeError::LeasedMissingHeartbeat));
    };
    let heartbeat = heartbeat.into_finite(JobLeaseTimestampField::LastHeartbeatAt)?;
    let Some(started_at) = row.started_at else {
        return Err(decode_error(JobLeaseDecodeError::LeasedMissingStartedAt));
    };
    let started_at = started_at.into_finite(JobLeaseTimestampField::StartedAt)?;
    let _ = row
        .next_run_at
        .into_finite(JobLeaseTimestampField::NextRunAt)?;
    let reap_eligibility = match row.reap_deferred_until {
        None => super::super::types::ReapEligibility::OnExpiry,
        Some(deadline) => super::super::types::ReapEligibility::DeferredUntil(
            deadline.into_finite(JobLeaseTimestampField::ReapDeferredUntil)?,
        ),
    };
    Ok(JobLeaseState::Leased {
        reap_eligibility,
        owner,
        expiry,
        heartbeat,
        started_at,
        attempt,
    })
}

fn decode_completed(status: JobStatus, row: LeaseColumns) -> Result<JobLeaseState> {
    let Some(attempt) = JobAttemptNumber::new(row.attempt) else {
        return Err(decode_error(JobLeaseDecodeError::NonPositiveAttempt {
            status,
        }));
    };
    if row.worker_id.is_some() {
        return Err(decode_error(JobLeaseDecodeError::TerminalHasLeaseOwner {
            status,
        }));
    }
    if row.lease_expires_at.is_some() {
        return Err(decode_error(JobLeaseDecodeError::TerminalHasLeaseExpiry {
            status,
        }));
    }
    if row.last_heartbeat_at.is_some() {
        return Err(decode_error(JobLeaseDecodeError::TerminalHasHeartbeat {
            status,
        }));
    }
    let Some(started_at) = row.started_at else {
        return Err(decode_error(
            JobLeaseDecodeError::TerminalMissingStartedAt { status },
        ));
    };
    let started_at = started_at.into_finite(JobLeaseTimestampField::StartedAt)?;
    let Some(finished_at) = row.finished_at else {
        return Err(decode_error(
            JobLeaseDecodeError::TerminalMissingFinishedAt { status },
        ));
    };
    let finished_at = finished_at.into_finite(JobLeaseTimestampField::FinishedAt)?;
    let _ = row
        .next_run_at
        .into_finite(JobLeaseTimestampField::NextRunAt)?;
    match status {
        JobStatus::Succeeded => Ok(JobLeaseState::Succeeded {
            attempt,
            started_at,
            finished_at,
        }),
        JobStatus::DeadLettered => Ok(JobLeaseState::DeadLettered {
            attempt,
            started_at,
            finished_at,
        }),
        other => Err(decode_error(JobLeaseDecodeError::UnexpectedStatus {
            expected: JobStatus::Succeeded,
            actual: other,
        })),
    }
}

fn decode_canceled(row: LeaseColumns) -> Result<JobLeaseState> {
    if row.worker_id.is_some() {
        return Err(decode_error(JobLeaseDecodeError::TerminalHasLeaseOwner {
            status: JobStatus::Canceled,
        }));
    }
    if row.last_heartbeat_at.is_some() {
        return Err(decode_error(JobLeaseDecodeError::TerminalHasHeartbeat {
            status: JobStatus::Canceled,
        }));
    }
    let Some(finished_at) = row.finished_at else {
        return Err(decode_error(
            JobLeaseDecodeError::TerminalMissingFinishedAt {
                status: JobStatus::Canceled,
            },
        ));
    };
    let finished_at = finished_at.into_finite(JobLeaseTimestampField::FinishedAt)?;
    if row.attempt < 0 {
        return Err(decode_error(JobLeaseDecodeError::NegativeAttempt {
            status: JobStatus::Canceled,
        }));
    }
    let _ = row
        .next_run_at
        .into_finite(JobLeaseTimestampField::NextRunAt)?;
    let canceled_lease = match (row.attempt, row.started_at, row.lease_expires_at) {
        (0, None, None) => CanceledJobLease::PendingUnstarted,
        (0, Some(_), _) => {
            return Err(decode_error(
                JobLeaseDecodeError::UnattemptedRowHasStartedAt {
                    status: JobStatus::Canceled,
                },
            ));
        }
        (0, None, Some(_)) => {
            return Err(decode_error(
                JobLeaseDecodeError::CanceledQuiescenceWithoutAttempt,
            ));
        }
        (attempt, Some(started_at), None) => {
            let started_at = started_at.into_finite(JobLeaseTimestampField::StartedAt)?;
            let Some(prior) = JobPriorAttempt::new(attempt, started_at) else {
                return Err(decode_error(JobLeaseDecodeError::NegativeAttempt {
                    status: JobStatus::Canceled,
                }));
            };
            CanceledJobLease::PendingAfterAttempt(prior)
        }
        (attempt, Some(started_at), Some(quiescence_until)) => {
            let started_at = started_at.into_finite(JobLeaseTimestampField::StartedAt)?;
            let quiescence_until =
                quiescence_until.into_finite(JobLeaseTimestampField::LeaseExpiresAt)?;
            let Some(prior_attempt) = JobPriorAttempt::new(attempt, started_at) else {
                return Err(decode_error(JobLeaseDecodeError::NegativeAttempt {
                    status: JobStatus::Canceled,
                }));
            };
            CanceledJobLease::Leased {
                prior_attempt,
                quiescence_until,
            }
        }
        (_, None, _) => {
            return Err(decode_error(
                JobLeaseDecodeError::AttemptedRowMissingStartedAt {
                    status: JobStatus::Canceled,
                },
            ));
        }
    };
    Ok(JobLeaseState::Canceled {
        finished_at,
        canceled_lease,
    })
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::QueryErrorCategory;

    fn base_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-29T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    fn pending_row() -> JobLeaseStateRow {
        JobLeaseStateRow {
            status: "PENDING".into(),
            attempt: 0,
            next_run_at: RawPgTimestamp::from(base_time()),
            reap_deferred_until: None,
            lease_expires_at: None,
            last_heartbeat_at: None,
            worker_id: None,
            started_at: None,
            finished_at: None,
        }
    }

    fn leased_row() -> JobLeaseStateRow {
        let t = base_time();
        JobLeaseStateRow {
            status: "LEASED".into(),
            attempt: 1,
            next_run_at: RawPgTimestamp::from(t),
            reap_deferred_until: None,
            lease_expires_at: Some(RawPgTimestamp::from(t + Duration::seconds(30))),
            last_heartbeat_at: Some(RawPgTimestamp::from(t)),
            worker_id: Some("worker-1".into()),
            started_at: Some(RawPgTimestamp::from(t)),
            finished_at: None,
        }
    }

    fn terminal_row(status: &str) -> JobLeaseStateRow {
        let t = base_time();
        JobLeaseStateRow {
            status: status.into(),
            attempt: 1,
            next_run_at: RawPgTimestamp::from(t),
            reap_deferred_until: None,
            lease_expires_at: None,
            last_heartbeat_at: None,
            worker_id: None,
            started_at: Some(RawPgTimestamp::from(t)),
            finished_at: Some(RawPgTimestamp::from(t + Duration::seconds(5))),
        }
    }

    fn assert_decode_error(row: JobLeaseStateRow, expected: JobLeaseDecodeError) {
        let error = row.into_state().expect_err("contradictory row must fail");
        let Error::QueryError(error) = error else {
            panic!("expected query error, got {error:?}");
        };
        assert_eq!(error.category(), QueryErrorCategory::Internal);
        assert_eq!(error.code(), "job.invalid_persisted_lease_state");
        assert_eq!(error.lease_decode_error(), Some(expected));
    }

    #[test]
    fn decodes_valid_pending_job_lease_shapes() {
        let t = base_time();

        let fresh_pending = pending_row().into_state().expect("decode fresh pending");
        assert_eq!(fresh_pending.status(), JobStatus::Pending);
        assert_eq!(fresh_pending.attempt(), 0);
        assert_eq!(fresh_pending.next_run_at(), Some(t));
        assert_eq!(fresh_pending.started_at(), None);
        assert_eq!(fresh_pending.owner(), None);
        assert_eq!(fresh_pending.lease_expiry(), None);
        assert_eq!(fresh_pending.last_heartbeat_at(), None);
        assert_eq!(fresh_pending.finished_at(), None);
        assert_eq!(fresh_pending.quiescence_until(), None);

        let mut retry_pending = pending_row();
        retry_pending.attempt = 2;
        retry_pending.started_at = Some(RawPgTimestamp::from(t));
        let retry_pending = retry_pending.into_state().expect("decode retry pending");
        assert_eq!(retry_pending.status(), JobStatus::Pending);
        assert_eq!(retry_pending.attempt(), 2);
        assert_eq!(retry_pending.started_at(), Some(t));
    }

    #[test]
    fn decodes_valid_leased_job_lease_shape() {
        let t = base_time();

        let leased = leased_row().into_state().expect("decode leased");
        assert_eq!(leased.status(), JobStatus::Leased);
        assert_eq!(leased.owner(), Some("worker-1"));
        assert_eq!(leased.lease_expiry(), Some(t + Duration::seconds(30)));
        assert_eq!(leased.last_heartbeat_at(), Some(t));
        assert_eq!(leased.started_at(), Some(t));
        assert_eq!(leased.attempt(), 1);
        assert_eq!(leased.next_run_at(), None);
        assert_eq!(leased.finished_at(), None);
        assert_eq!(leased.quiescence_until(), None);
    }

    #[test]
    fn decodes_valid_terminal_and_canceled_job_lease_shapes() {
        let t = base_time();

        let succeeded = terminal_row("SUCCEEDED")
            .into_state()
            .expect("decode succeeded");
        assert_eq!(succeeded.status(), JobStatus::Succeeded);
        assert_eq!(succeeded.attempt(), 1);
        assert_eq!(succeeded.started_at(), Some(t));
        assert_eq!(succeeded.finished_at(), Some(t + Duration::seconds(5)));

        let dead_lettered = terminal_row("DEAD_LETTERED")
            .into_state()
            .expect("decode dead-lettered");
        assert_eq!(dead_lettered.status(), JobStatus::DeadLettered);
        assert_eq!(dead_lettered.attempt(), 1);
        assert_eq!(dead_lettered.finished_at(), Some(t + Duration::seconds(5)));

        let mut canceled_unstarted = pending_row();
        canceled_unstarted.status = "CANCELED".into();
        canceled_unstarted.finished_at = Some(RawPgTimestamp::from(t + Duration::seconds(1)));
        let canceled_unstarted = canceled_unstarted
            .into_state()
            .expect("decode canceled unstarted");
        assert_eq!(canceled_unstarted.status(), JobStatus::Canceled);
        assert_eq!(canceled_unstarted.attempt(), 0);
        assert_eq!(canceled_unstarted.started_at(), None);
        assert_eq!(canceled_unstarted.quiescence_until(), None);

        let canceled_after_retry = terminal_row("CANCELED")
            .into_state()
            .expect("decode canceled after retry");
        assert_eq!(canceled_after_retry.status(), JobStatus::Canceled);
        assert_eq!(canceled_after_retry.attempt(), 1);
        assert_eq!(canceled_after_retry.started_at(), Some(t));
        assert_eq!(canceled_after_retry.quiescence_until(), None);

        let mut canceled_leased = terminal_row("CANCELED");
        canceled_leased.lease_expires_at = Some(RawPgTimestamp::from(t + Duration::seconds(30)));
        let canceled_leased = canceled_leased
            .into_state()
            .expect("decode canceled from live lease");
        assert_eq!(canceled_leased.status(), JobStatus::Canceled);
        assert_eq!(canceled_leased.lease_expiry(), None);
        assert_eq!(
            canceled_leased.quiescence_until(),
            Some(t + Duration::seconds(30))
        );
    }

    #[test]
    fn rejects_every_contradictory_pending_row() {
        let t = RawPgTimestamp::from(base_time());

        let mut with_owner = pending_row();
        with_owner.worker_id = Some("worker-1".into());
        assert_decode_error(with_owner, JobLeaseDecodeError::PendingHasLeaseOwner);

        let mut with_expiry = pending_row();
        with_expiry.lease_expires_at = Some(t);
        assert_decode_error(with_expiry, JobLeaseDecodeError::PendingHasLeaseExpiry);

        let mut with_heartbeat = pending_row();
        with_heartbeat.last_heartbeat_at = Some(t);
        assert_decode_error(with_heartbeat, JobLeaseDecodeError::PendingHasHeartbeat);

        let mut with_finished = pending_row();
        with_finished.finished_at = Some(t);
        assert_decode_error(with_finished, JobLeaseDecodeError::PendingHasFinishedAt);

        let mut negative_attempt = pending_row();
        negative_attempt.attempt = -1;
        assert_decode_error(
            negative_attempt,
            JobLeaseDecodeError::NegativeAttempt {
                status: JobStatus::Pending,
            },
        );

        let mut zero_with_start = pending_row();
        zero_with_start.started_at = Some(t);
        assert_decode_error(
            zero_with_start,
            JobLeaseDecodeError::UnattemptedRowHasStartedAt {
                status: JobStatus::Pending,
            },
        );

        let mut retried_without_start = pending_row();
        retried_without_start.attempt = 1;
        assert_decode_error(
            retried_without_start,
            JobLeaseDecodeError::AttemptedRowMissingStartedAt {
                status: JobStatus::Pending,
            },
        );

        let mut out_of_range_next_run = pending_row();
        out_of_range_next_run.next_run_at = RawPgTimestamp::OutOfRange;
        assert_decode_error(
            out_of_range_next_run,
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::NextRunAt,
            },
        );
    }

    #[test]
    fn rejects_every_contradictory_leased_row() {
        let t = RawPgTimestamp::from(base_time());

        let mut zero_attempt = leased_row();
        zero_attempt.attempt = 0;
        assert_decode_error(
            zero_attempt,
            JobLeaseDecodeError::NonPositiveAttempt {
                status: JobStatus::Leased,
            },
        );

        let mut missing_owner = leased_row();
        missing_owner.worker_id = None;
        assert_decode_error(missing_owner, JobLeaseDecodeError::LeasedMissingOwner);

        let mut blank_owner = leased_row();
        blank_owner.worker_id = Some("  \t ".into());
        assert_decode_error(blank_owner, JobLeaseDecodeError::LeasedBlankOwner);

        let mut missing_expiry = leased_row();
        missing_expiry.lease_expires_at = None;
        assert_decode_error(missing_expiry, JobLeaseDecodeError::LeasedMissingExpiry);

        let mut out_of_range_expiry = leased_row();
        out_of_range_expiry.lease_expires_at = Some(RawPgTimestamp::OutOfRange);
        assert_decode_error(
            out_of_range_expiry,
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::LeaseExpiresAt,
            },
        );

        let mut missing_heartbeat = leased_row();
        missing_heartbeat.last_heartbeat_at = None;
        assert_decode_error(
            missing_heartbeat,
            JobLeaseDecodeError::LeasedMissingHeartbeat,
        );

        let mut out_of_range_heartbeat = leased_row();
        out_of_range_heartbeat.last_heartbeat_at = Some(RawPgTimestamp::OutOfRange);
        assert_decode_error(
            out_of_range_heartbeat,
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::LastHeartbeatAt,
            },
        );

        let mut missing_started = leased_row();
        missing_started.started_at = None;
        assert_decode_error(missing_started, JobLeaseDecodeError::LeasedMissingStartedAt);

        let mut out_of_range_started = leased_row();
        out_of_range_started.started_at = Some(RawPgTimestamp::OutOfRange);
        assert_decode_error(
            out_of_range_started,
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::StartedAt,
            },
        );

        let mut with_finished = leased_row();
        with_finished.finished_at = Some(t);
        assert_decode_error(with_finished, JobLeaseDecodeError::LeasedHasFinishedAt);
    }

    #[test]
    fn rejects_every_contradictory_terminal_and_canceled_row() {
        let t = RawPgTimestamp::from(base_time());

        for (raw, status) in [
            ("SUCCEEDED", JobStatus::Succeeded),
            ("DEAD_LETTERED", JobStatus::DeadLettered),
        ] {
            let mut non_positive = terminal_row(raw);
            non_positive.attempt = 0;
            assert_decode_error(
                non_positive,
                JobLeaseDecodeError::NonPositiveAttempt { status },
            );

            let mut with_owner = terminal_row(raw);
            with_owner.worker_id = Some("worker-1".into());
            assert_decode_error(
                with_owner,
                JobLeaseDecodeError::TerminalHasLeaseOwner { status },
            );

            let mut with_expiry = terminal_row(raw);
            with_expiry.lease_expires_at = Some(t);
            assert_decode_error(
                with_expiry,
                JobLeaseDecodeError::TerminalHasLeaseExpiry { status },
            );

            let mut with_heartbeat = terminal_row(raw);
            with_heartbeat.last_heartbeat_at = Some(t);
            assert_decode_error(
                with_heartbeat,
                JobLeaseDecodeError::TerminalHasHeartbeat { status },
            );

            let mut missing_started = terminal_row(raw);
            missing_started.started_at = None;
            assert_decode_error(
                missing_started,
                JobLeaseDecodeError::TerminalMissingStartedAt { status },
            );

            let mut missing_finished = terminal_row(raw);
            missing_finished.finished_at = None;
            assert_decode_error(
                missing_finished,
                JobLeaseDecodeError::TerminalMissingFinishedAt { status },
            );
        }

        let mut canceled_owner = terminal_row("CANCELED");
        canceled_owner.worker_id = Some("worker-1".into());
        assert_decode_error(
            canceled_owner,
            JobLeaseDecodeError::TerminalHasLeaseOwner {
                status: JobStatus::Canceled,
            },
        );

        let mut canceled_heartbeat = terminal_row("CANCELED");
        canceled_heartbeat.last_heartbeat_at = Some(t);
        assert_decode_error(
            canceled_heartbeat,
            JobLeaseDecodeError::TerminalHasHeartbeat {
                status: JobStatus::Canceled,
            },
        );

        let mut canceled_missing_finished = terminal_row("CANCELED");
        canceled_missing_finished.finished_at = None;
        assert_decode_error(
            canceled_missing_finished,
            JobLeaseDecodeError::TerminalMissingFinishedAt {
                status: JobStatus::Canceled,
            },
        );

        let mut canceled_negative_attempt = terminal_row("CANCELED");
        canceled_negative_attempt.attempt = -1;
        assert_decode_error(
            canceled_negative_attempt,
            JobLeaseDecodeError::NegativeAttempt {
                status: JobStatus::Canceled,
            },
        );

        let mut canceled_unattempted_with_start = pending_row();
        canceled_unattempted_with_start.status = "CANCELED".into();
        canceled_unattempted_with_start.finished_at = Some(t);
        canceled_unattempted_with_start.started_at = Some(t);
        assert_decode_error(
            canceled_unattempted_with_start,
            JobLeaseDecodeError::UnattemptedRowHasStartedAt {
                status: JobStatus::Canceled,
            },
        );

        let mut canceled_quiescence_without_attempt = pending_row();
        canceled_quiescence_without_attempt.status = "CANCELED".into();
        canceled_quiescence_without_attempt.finished_at = Some(t);
        canceled_quiescence_without_attempt.lease_expires_at = Some(t);
        assert_decode_error(
            canceled_quiescence_without_attempt,
            JobLeaseDecodeError::CanceledQuiescenceWithoutAttempt,
        );

        let mut canceled_attempted_without_start = terminal_row("CANCELED");
        canceled_attempted_without_start.started_at = None;
        assert_decode_error(
            canceled_attempted_without_start,
            JobLeaseDecodeError::AttemptedRowMissingStartedAt {
                status: JobStatus::Canceled,
            },
        );

        let mut unknown = pending_row();
        unknown.status = "BOGUS".into();
        let Error::QueryError(error) = unknown.into_state().expect_err("unknown status must fail")
        else {
            panic!("expected query error");
        };
        assert_eq!(error.code(), "job.invalid_status");

        let Error::QueryError(error) = pending_row()
            .into_leased()
            .err()
            .expect("pending row must fail into_leased")
        else {
            panic!("expected query error");
        };
        assert_eq!(
            error.lease_decode_error(),
            Some(JobLeaseDecodeError::UnexpectedStatus {
                expected: JobStatus::Leased,
                actual: JobStatus::Pending,
            })
        );
    }
}
