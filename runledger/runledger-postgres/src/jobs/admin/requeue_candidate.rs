use chrono::{DateTime, Utc};
use sqlx::types::Uuid;

use crate::Result;

use super::super::errors::invalid_candidate_classification_error;
use super::super::rows::JobQueueRow;
use super::super::types::{JobQueueRecord, RequeueableJobStatus};

/// Single SQL `CASE` classification shared by the locking query and the
/// read-only mismatch/rejection query for compare-and-requeue.
///
/// Bind positions:
/// - `$3::text`: expected [`RequeueableJobStatus::as_db_value`]
/// - `$4::int4`: expected `run_number`
pub(super) const REQUEUE_CANDIDATE_CLASS_LATERAL_SQL: &str = "CROSS JOIN LATERAL (
            SELECT CASE
                WHEN job_queue.status::text <> $3::text
                  OR job_queue.run_number <> $4::int4
                    THEN 'MISMATCH'
                WHEN EXISTS (
                    SELECT 1
                    FROM workflow_steps ws
                    WHERE ws.job_id = job_queue.id
                )
                    THEN 'WORKFLOW_MANAGED'
                WHEN job_queue.status = 'CANCELED'
                  AND job_queue.lease_expires_at IS NOT NULL
                  AND job_queue.lease_expires_at > clock_timestamp()
                    THEN 'NOT_QUIESCED'
                ELSE 'ELIGIBLE'
            END AS candidate_class
         ) AS cls";

pub(super) const MAX_REQUEUE_LOCK_CLASSIFICATION_ATTEMPTS: usize = 8;

#[derive(sqlx::FromRow)]
pub(super) struct RequeueCandidateRow {
    #[sqlx(flatten)]
    pub(super) job: JobQueueRow,
    pub(super) candidate_class: String,
}

/// Decoded candidate that matched every compare-and-requeue precondition.
pub(super) struct EligibleRequeueCandidate {
    job: JobQueueRecord,
}

/// Witness proving the compare-and-requeue target row was locked via
/// `FOR NO KEY UPDATE` under `cls.candidate_class = 'ELIGIBLE'`.
///
/// Only the lock path may construct this value, and only from
/// [`RequeueCandidateClass::Eligible`].
pub(super) struct LockedEligibleRequeueCandidate {
    job: JobQueueRecord,
}

impl LockedEligibleRequeueCandidate {
    pub(super) fn from_locked_eligible(eligible: EligibleRequeueCandidate) -> Self {
        Self { job: eligible.job }
    }

    pub(super) const fn job_id(&self) -> Uuid {
        self.job.id
    }

    pub(super) fn into_job(self) -> JobQueueRecord {
        self.job
    }
}

/// Exhaustive classification decoded from one compare-and-requeue candidate row.
pub(super) enum RequeueCandidateClass {
    Eligible(EligibleRequeueCandidate),
    WorkflowManaged,
    NotQuiesced {
        actual: JobQueueRecord,
        retry_after: DateTime<Utc>,
    },
    Mismatch {
        actual: JobQueueRecord,
    },
}

pub(super) fn decode_requeue_candidate(
    row: RequeueCandidateRow,
    expected_status: RequeueableJobStatus,
    expected_run_number: i32,
) -> Result<RequeueCandidateClass> {
    let job = row.job.into_record()?;
    let matches_expectation =
        job.status() == expected_status.as_job_status() && job.run_number == expected_run_number;

    match row.candidate_class.as_str() {
        "ELIGIBLE" => {
            if !matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-requeue classified a mismatched row as ELIGIBLE",
                ));
            }
            Ok(RequeueCandidateClass::Eligible(EligibleRequeueCandidate {
                job,
            }))
        }
        "WORKFLOW_MANAGED" => {
            if !matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-requeue classified a mismatched row as WORKFLOW_MANAGED",
                ));
            }
            Ok(RequeueCandidateClass::WorkflowManaged)
        }
        "NOT_QUIESCED" => {
            if !matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-requeue classified a mismatched row as NOT_QUIESCED",
                ));
            }
            let Some(retry_after) = job.quiescence_until() else {
                return Err(invalid_candidate_classification_error(
                    "compare-and-requeue classified a row without quiescence_until as NOT_QUIESCED",
                ));
            };
            Ok(RequeueCandidateClass::NotQuiesced {
                actual: job,
                retry_after,
            })
        }
        "MISMATCH" => {
            if matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-requeue classified a matching row as MISMATCH",
                ));
            }
            Ok(RequeueCandidateClass::Mismatch { actual: job })
        }
        _ => Err(invalid_candidate_classification_error(
            "compare-and-requeue returned an unknown candidate_class",
        )),
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use runledger_core::jobs::JobStatus;
    use serde_json::json;

    use super::*;
    use crate::{Error, QueryErrorCategory};

    fn base_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-29T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    fn base_job_row(status: &str, run_number: i32) -> JobQueueRow {
        let t = base_time();
        JobQueueRow {
            id: Uuid::from_u128(10),
            job_type: "jobs.test.requeue_candidate".into(),
            organization_id: None,
            payload: json!({}),
            status: status.into(),
            priority: 100,
            run_number,
            attempt: 1,
            max_attempts: 3,
            timeout_seconds: 30,
            next_run_at: t,
            lease_expires_at: None,
            last_heartbeat_at: None,
            worker_id: None,
            started_at: Some(t),
            finished_at: Some(t + Duration::seconds(5)),
            stage: "queued".into(),
            progress_done: None,
            progress_total: None,
            progress_pct: None,
            checkpoint: None,
            output: None,
            idempotency_key: None,
            status_reason: None,
            last_error_code: None,
            last_error_message: None,
            created_at: t,
            updated_at: t,
        }
    }

    fn assert_inconsistent(result: Result<RequeueCandidateClass>) {
        let Err(Error::QueryError(error)) = result else {
            panic!("expected inconsistent classification query error");
        };
        assert_eq!(error.category(), QueryErrorCategory::Internal);
        assert_eq!(error.code(), "job.invalid_candidate_classification");
    }

    #[test]
    fn decodes_every_requeue_candidate_class() {
        let t = base_time();

        let eligible = decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                candidate_class: "ELIGIBLE".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        )
        .expect("decode eligible");
        let RequeueCandidateClass::Eligible(eligible) = eligible else {
            panic!("expected Eligible");
        };
        let locked = LockedEligibleRequeueCandidate::from_locked_eligible(eligible);
        assert_eq!(locked.job_id(), Uuid::from_u128(10));
        assert_eq!(locked.into_job().status(), JobStatus::DeadLettered);

        let workflow = decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                candidate_class: "WORKFLOW_MANAGED".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        )
        .expect("decode workflow-managed");
        assert!(matches!(workflow, RequeueCandidateClass::WorkflowManaged));

        let mut quiescing_row = base_job_row("CANCELED", 2);
        let retry_after = t + Duration::seconds(45);
        quiescing_row.lease_expires_at = Some(retry_after);
        let not_quiesced = decode_requeue_candidate(
            RequeueCandidateRow {
                job: quiescing_row,
                candidate_class: "NOT_QUIESCED".into(),
            },
            RequeueableJobStatus::Canceled,
            2,
        )
        .expect("decode not quiesced");
        let RequeueCandidateClass::NotQuiesced {
            actual,
            retry_after: decoded_retry_after,
        } = not_quiesced
        else {
            panic!("expected NotQuiesced");
        };
        assert_eq!(actual.status(), JobStatus::Canceled);
        assert_eq!(decoded_retry_after, retry_after);

        let mismatch = decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("SUCCEEDED", 2),
                candidate_class: "MISMATCH".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        )
        .expect("decode mismatch");
        let RequeueCandidateClass::Mismatch { actual } = mismatch else {
            panic!("expected Mismatch");
        };
        assert_eq!(actual.status(), JobStatus::Succeeded);
    }

    #[test]
    fn rejects_contradictory_requeue_candidate_classifications() {
        assert_inconsistent(decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("SUCCEEDED", 2),
                candidate_class: "ELIGIBLE".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        ));
        assert_inconsistent(decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("DEAD_LETTERED", 3),
                candidate_class: "WORKFLOW_MANAGED".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        ));
        assert_inconsistent(decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("CANCELED", 2),
                candidate_class: "NOT_QUIESCED".into(),
            },
            RequeueableJobStatus::Canceled,
            2,
        ));
        assert_inconsistent(decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                candidate_class: "NOT_QUIESCED".into(),
            },
            RequeueableJobStatus::Canceled,
            2,
        ));
        assert_inconsistent(decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                candidate_class: "MISMATCH".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        ));
        assert_inconsistent(decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                candidate_class: "BOGUS".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        ));
    }
}
