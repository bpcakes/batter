use chrono::{DateTime, Utc};
use runledger_core::jobs::JobStage;

use crate::{Error, JobLeaseDecodeError, JobLeaseTimestampField, QueryError, Result};

use super::super::rows::RawPgTimestamp;

pub(super) const ATTEMPT_CLAIM_ORIGIN_DIRECT: &str = "DIRECT";
pub(super) const ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART: &str = "WORKER_PRESTART";

/// Explicit provenance recorded on `job_attempts.claim_origin`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AttemptClaimOrigin {
    Direct,
    WorkerPrestart,
}

impl AttemptClaimOrigin {
    pub(super) const fn as_db_value(self) -> &'static str {
        match self {
            Self::Direct => ATTEMPT_CLAIM_ORIGIN_DIRECT,
            Self::WorkerPrestart => ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART,
        }
    }

    pub(super) fn from_db_value(raw: &str) -> Result<Self> {
        match raw {
            ATTEMPT_CLAIM_ORIGIN_DIRECT => Ok(Self::Direct),
            ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART => Ok(Self::WorkerPrestart),
            _ => Err(decode_error(JobLeaseDecodeError::InvalidAttemptClaimOrigin)),
        }
    }
}

/// Decoded execution phase of an expired leased attempt observed by the reaper.
///
/// Replaces separate `claim_origin` string comparisons, `Option` checks, and
/// legacy-event fallbacks with one exhaustive decision value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AttemptExecution {
    /// Claimed via `claim_prestart_jobs*` without a persisted
    /// `execution_started_persisted_at` marker; eligible for unstarted-claim
    /// release instead of consuming retry budget.
    PrestartUnstarted,
    /// Attempt has not started execution or its job row is not currently in
    /// [`JobStage::Running`].
    UnstartedOrNonRunning,
    /// Execution started in [`JobStage::Running`] and the latest lease
    /// heartbeat is at or before `started_at`.
    StartedWithoutRenewalHeartbeat { started_at: DateTime<Utc> },
    /// Execution started in [`JobStage::Running`] and at least one renewal
    /// heartbeat persisted strictly after `started_at`.
    StartedWithRenewalHeartbeat { started_at: DateTime<Utc> },
}

impl AttemptExecution {
    pub(super) fn decode(
        stage: JobStage,
        attempt_claim_origin: Option<String>,
        execution_started_persisted_at: Option<RawPgTimestamp>,
        legacy_execution_started_persisted_at: Option<RawPgTimestamp>,
        heartbeat: DateTime<Utc>,
    ) -> Result<Self> {
        let Some(raw_claim_origin) = attempt_claim_origin.as_deref() else {
            return Err(decode_error(if execution_started_persisted_at.is_some() {
                JobLeaseDecodeError::AttemptStartWithoutClaimOrigin
            } else {
                JobLeaseDecodeError::MissingAttemptRow
            }));
        };
        let claim_origin = AttemptClaimOrigin::from_db_value(raw_claim_origin)?;

        let started_at = match (
            claim_origin,
            execution_started_persisted_at,
            legacy_execution_started_persisted_at,
        ) {
            (AttemptClaimOrigin::WorkerPrestart, None, Some(_)) => {
                return Err(decode_error(
                    JobLeaseDecodeError::PrestartAttemptHasLegacyStartEvent,
                ));
            }
            (AttemptClaimOrigin::WorkerPrestart, None, None) => {
                return Ok(Self::PrestartUnstarted);
            }
            (AttemptClaimOrigin::Direct, None, None) => {
                return Ok(Self::UnstartedOrNonRunning);
            }
            // Older direct-claim workers persisted the RUNNING event without
            // populating `execution_started_persisted_at`. The event was
            // written in the same transaction as the stage transition, so its
            // timestamp serves as an exact rolling-deploy fallback for an
            // existing DIRECT `job_attempts` row only.
            (AttemptClaimOrigin::WorkerPrestart | AttemptClaimOrigin::Direct, Some(ts), _)
            | (AttemptClaimOrigin::Direct, None, Some(ts)) => {
                ts.into_finite(JobLeaseTimestampField::ExecutionStartedAt)?
            }
        };

        if stage != JobStage::Running {
            return Ok(Self::UnstartedOrNonRunning);
        }

        if heartbeat <= started_at {
            Ok(Self::StartedWithoutRenewalHeartbeat { started_at })
        } else {
            Ok(Self::StartedWithRenewalHeartbeat { started_at })
        }
    }

    pub(super) const fn started_without_renewal_heartbeat(self) -> bool {
        matches!(self, Self::StartedWithoutRenewalHeartbeat { .. })
    }
}

fn decode_error(error: JobLeaseDecodeError) -> Error {
    Error::QueryError(QueryError::from_lease_decode_error(error))
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn base_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-29T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    fn assert_decode_error(result: Result<AttemptExecution>, expected: JobLeaseDecodeError) {
        let error = result.expect_err("contradictory attempt state must fail");
        let Error::QueryError(error) = error else {
            panic!("expected query error, got {error:?}");
        };
        assert_eq!(error.code(), "job.invalid_persisted_lease_state");
        assert_eq!(error.lease_decode_error(), Some(expected));
    }

    #[test]
    fn decodes_prestart_unstarted_even_when_job_stage_is_running_from_prior_attempt() {
        let t = base_time();
        for stage in [JobStage::Queued, JobStage::Running] {
            let execution = AttemptExecution::decode(
                stage,
                Some(ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART.into()),
                None,
                None,
                t,
            )
            .expect("prestart unstarted must decode");
            assert_eq!(execution, AttemptExecution::PrestartUnstarted);
            assert!(!execution.started_without_renewal_heartbeat());
        }
    }

    #[test]
    fn decodes_started_with_and_without_renewal_heartbeat() {
        let t = base_time();
        let raw_t = RawPgTimestamp::from(t);
        let before = t - Duration::seconds(1);
        let after = t + Duration::seconds(1);

        for origin in [
            Some(ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART.to_owned()),
            Some(ATTEMPT_CLAIM_ORIGIN_DIRECT.to_owned()),
        ] {
            let equal =
                AttemptExecution::decode(JobStage::Running, origin.clone(), Some(raw_t), None, t)
                    .expect("equal heartbeat must decode");
            assert_eq!(
                equal,
                AttemptExecution::StartedWithoutRenewalHeartbeat { started_at: t }
            );
            assert!(equal.started_without_renewal_heartbeat());

            let earlier = AttemptExecution::decode(
                JobStage::Running,
                origin.clone(),
                Some(raw_t),
                None,
                before,
            )
            .expect("earlier heartbeat must decode");
            assert_eq!(
                earlier,
                AttemptExecution::StartedWithoutRenewalHeartbeat { started_at: t }
            );
            assert!(earlier.started_without_renewal_heartbeat());

            let renewed =
                AttemptExecution::decode(JobStage::Running, origin, Some(raw_t), None, after)
                    .expect("renewed heartbeat must decode");
            assert_eq!(
                renewed,
                AttemptExecution::StartedWithRenewalHeartbeat { started_at: t }
            );
            assert!(!renewed.started_without_renewal_heartbeat());
        }
    }

    #[test]
    fn decodes_legacy_direct_fallback_and_non_running_stages() {
        let t = base_time();
        let raw_t = RawPgTimestamp::from(t);
        let direct = Some(ATTEMPT_CLAIM_ORIGIN_DIRECT.to_owned());

        let unstarted = AttemptExecution::decode(JobStage::Running, direct.clone(), None, None, t)
            .expect("unstarted direct claim must decode");
        assert_eq!(unstarted, AttemptExecution::UnstartedOrNonRunning);
        assert!(!unstarted.started_without_renewal_heartbeat());

        let legacy_no_renewal =
            AttemptExecution::decode(JobStage::Running, direct.clone(), None, Some(raw_t), t)
                .expect("legacy start fallback must decode");
        assert_eq!(
            legacy_no_renewal,
            AttemptExecution::StartedWithoutRenewalHeartbeat { started_at: t }
        );
        assert!(legacy_no_renewal.started_without_renewal_heartbeat());

        let legacy_renewed = AttemptExecution::decode(
            JobStage::Running,
            direct.clone(),
            None,
            Some(raw_t),
            t + Duration::seconds(2),
        )
        .expect("legacy start fallback with renewal must decode");
        assert_eq!(
            legacy_renewed,
            AttemptExecution::StartedWithRenewalHeartbeat { started_at: t }
        );
        assert!(!legacy_renewed.started_without_renewal_heartbeat());

        let non_running = AttemptExecution::decode(JobStage::Queued, direct, None, Some(raw_t), t)
            .expect("non-running stage must decode");
        assert_eq!(non_running, AttemptExecution::UnstartedOrNonRunning);
        assert!(!non_running.started_without_renewal_heartbeat());

        let prestart_non_running = AttemptExecution::decode(
            JobStage::Queued,
            Some(ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART.into()),
            Some(raw_t),
            None,
            t,
        )
        .expect("started prestart in non-running stage must not release");
        assert_eq!(
            prestart_non_running,
            AttemptExecution::UnstartedOrNonRunning
        );
        assert!(!prestart_non_running.started_without_renewal_heartbeat());
    }

    #[test]
    fn rejects_invalid_and_contradictory_attempt_execution_states() {
        let t = base_time();
        let raw_t = RawPgTimestamp::from(t);

        assert_decode_error(
            AttemptExecution::decode(JobStage::Running, Some("BOGUS".into()), None, None, t),
            JobLeaseDecodeError::InvalidAttemptClaimOrigin,
        );

        assert_decode_error(
            AttemptExecution::decode(JobStage::Running, None, None, None, t),
            JobLeaseDecodeError::MissingAttemptRow,
        );

        assert_decode_error(
            AttemptExecution::decode(JobStage::Running, None, None, Some(raw_t), t),
            JobLeaseDecodeError::MissingAttemptRow,
        );

        assert_decode_error(
            AttemptExecution::decode(JobStage::Running, None, Some(raw_t), None, t),
            JobLeaseDecodeError::AttemptStartWithoutClaimOrigin,
        );

        assert_decode_error(
            AttemptExecution::decode(
                JobStage::Running,
                Some(ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART.into()),
                None,
                Some(raw_t),
                t,
            ),
            JobLeaseDecodeError::PrestartAttemptHasLegacyStartEvent,
        );

        assert_decode_error(
            AttemptExecution::decode(
                JobStage::Running,
                Some(ATTEMPT_CLAIM_ORIGIN_DIRECT.into()),
                Some(RawPgTimestamp::OutOfRange),
                None,
                t,
            ),
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::ExecutionStartedAt,
            },
        );

        assert_decode_error(
            AttemptExecution::decode(
                JobStage::Queued,
                Some(ATTEMPT_CLAIM_ORIGIN_DIRECT.into()),
                None,
                Some(RawPgTimestamp::OutOfRange),
                t,
            ),
            JobLeaseDecodeError::TimestampOutOfRange {
                field: JobLeaseTimestampField::ExecutionStartedAt,
            },
        );
    }
}
