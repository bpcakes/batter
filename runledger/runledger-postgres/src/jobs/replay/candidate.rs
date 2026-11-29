use runledger_core::jobs::JobStatus;

use crate::Result;

use super::super::errors::invalid_candidate_classification_error;
use super::super::rows::JobQueueRow;
use super::super::types::JobQueueRecord;

/// Single SQL `CASE` classification shared by the locking query and the
/// read-only mismatch/rejection query for compare-and-replay.
///
/// Bind position:
/// - `$3::int4`: expected `run_number`
pub(super) const REPLAY_CANDIDATE_CLASS_LATERAL_SQL: &str = "CROSS JOIN LATERAL (
            SELECT CASE
                WHEN job_queue.status <> 'SUCCEEDED'
                  OR job_queue.run_number <> $3::int4
                    THEN 'MISMATCH'
                WHEN EXISTS (
                    SELECT 1
                    FROM workflow_steps ws
                    WHERE ws.job_id = job_queue.id
                )
                    THEN 'WORKFLOW_MANAGED'
                ELSE 'ELIGIBLE'
            END AS candidate_class
         ) AS cls";

pub(super) const MAX_REPLAY_LOCK_CLASSIFICATION_ATTEMPTS: usize = 8;

#[derive(sqlx::FromRow)]
pub(super) struct ReplayCandidateRow {
    #[sqlx(flatten)]
    pub(super) job: JobQueueRow,
    pub(super) execution_resource_key: Option<String>,
    pub(super) candidate_class: String,
}

/// Decoded source row that matched every compare-and-replay precondition.
pub(super) struct EligibleReplaySource {
    job: JobQueueRecord,
    execution_resource_key: Option<String>,
}

/// Witness proving the replay source row was locked via `FOR NO KEY UPDATE`
/// under `cls.candidate_class = 'ELIGIBLE'`.
///
/// Only the lock path may construct this value, and only from
/// [`ReplayCandidateClass::Eligible`].
pub(super) struct LockedEligibleReplaySource {
    job: JobQueueRecord,
    execution_resource_key: Option<String>,
}

impl LockedEligibleReplaySource {
    pub(super) fn from_locked_eligible(eligible: EligibleReplaySource) -> Self {
        Self {
            job: eligible.job,
            execution_resource_key: eligible.execution_resource_key,
        }
    }

    pub(super) const fn job(&self) -> &JobQueueRecord {
        &self.job
    }

    pub(super) fn execution_resource_key(&self) -> Option<&str> {
        self.execution_resource_key.as_deref()
    }
}

/// Exhaustive classification decoded from one compare-and-replay candidate row.
pub(super) enum ReplayCandidateClass {
    Eligible(EligibleReplaySource),
    WorkflowManaged,
    Mismatch { actual: JobQueueRecord },
}

pub(super) fn decode_replay_candidate(
    row: ReplayCandidateRow,
    expected_run_number: i32,
) -> Result<ReplayCandidateClass> {
    let job = row.job.into_record()?;
    let matches_expectation =
        job.status() == JobStatus::Succeeded && job.run_number == expected_run_number;

    match row.candidate_class.as_str() {
        "ELIGIBLE" => {
            if !matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-replay classified a mismatched row as ELIGIBLE",
                ));
            }
            Ok(ReplayCandidateClass::Eligible(EligibleReplaySource {
                job,
                execution_resource_key: row.execution_resource_key,
            }))
        }
        "WORKFLOW_MANAGED" => {
            if !matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-replay classified a mismatched row as WORKFLOW_MANAGED",
                ));
            }
            Ok(ReplayCandidateClass::WorkflowManaged)
        }
        "MISMATCH" => {
            if matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-replay classified a matching row as MISMATCH",
                ));
            }
            Ok(ReplayCandidateClass::Mismatch { actual: job })
        }
        _ => Err(invalid_candidate_classification_error(
            "compare-and-replay returned an unknown candidate_class",
        )),
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Duration, Utc};
    use serde_json::json;
    use sqlx::types::Uuid;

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
            id: Uuid::from_u128(20),
            job_type: "jobs.test.replay_candidate".into(),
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

    fn assert_inconsistent(result: Result<ReplayCandidateClass>) {
        let Err(Error::QueryError(error)) = result else {
            panic!("expected inconsistent classification query error");
        };
        assert_eq!(error.category(), QueryErrorCategory::Internal);
        assert_eq!(error.code(), "job.invalid_candidate_classification");
    }

    #[test]
    fn decodes_every_replay_candidate_class() {
        let eligible = decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("SUCCEEDED", 2),
                execution_resource_key: Some("resource-a".into()),
                candidate_class: "ELIGIBLE".into(),
            },
            2,
        )
        .expect("decode eligible replay source");
        let ReplayCandidateClass::Eligible(eligible) = eligible else {
            panic!("expected Eligible");
        };
        let locked = LockedEligibleReplaySource::from_locked_eligible(eligible);
        assert_eq!(locked.job().status(), JobStatus::Succeeded);
        assert_eq!(locked.execution_resource_key(), Some("resource-a"));

        let workflow = decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("SUCCEEDED", 2),
                execution_resource_key: None,
                candidate_class: "WORKFLOW_MANAGED".into(),
            },
            2,
        )
        .expect("decode workflow-managed replay source");
        assert!(matches!(workflow, ReplayCandidateClass::WorkflowManaged));

        let mismatch = decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                execution_resource_key: None,
                candidate_class: "MISMATCH".into(),
            },
            2,
        )
        .expect("decode mismatched replay source");
        let ReplayCandidateClass::Mismatch { actual } = mismatch else {
            panic!("expected Mismatch");
        };
        assert_eq!(actual.status(), JobStatus::DeadLettered);
    }

    #[test]
    fn rejects_contradictory_replay_candidate_classifications() {
        assert_inconsistent(decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                execution_resource_key: None,
                candidate_class: "ELIGIBLE".into(),
            },
            2,
        ));
        assert_inconsistent(decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("SUCCEEDED", 3),
                execution_resource_key: None,
                candidate_class: "WORKFLOW_MANAGED".into(),
            },
            2,
        ));
        assert_inconsistent(decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("SUCCEEDED", 2),
                execution_resource_key: None,
                candidate_class: "MISMATCH".into(),
            },
            2,
        ));
        assert_inconsistent(decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("SUCCEEDED", 2),
                execution_resource_key: None,
                candidate_class: "BOGUS".into(),
            },
            2,
        ));
    }
}
