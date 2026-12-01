use runledger_core::jobs::JobStatus;

use crate::{DbTx, Error, Result};

use super::super::errors::invalid_candidate_classification_error;
use super::super::queue::advance::JOB_QUEUE_COLUMNS_SQL;
use super::super::rows::JobQueueRow;
use super::super::types::JobQueueRecord;
use super::CompareAndReplaySucceededJob;

/// Single SQL `CASE` classification shared by the locking query and the
/// read-only mismatch/rejection query for compare-and-replay.
///
/// Bind position:
/// - `$3::int4`: expected `run_number`
const REPLAY_CANDIDATE_CLASS_LATERAL_SQL: &str = "CROSS JOIN LATERAL (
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
struct ReplayCandidateRow {
    #[sqlx(flatten)]
    job: JobQueueRow,
    execution_resource_key: Option<String>,
    candidate_class: String,
}

/// Witness proving the replay source row was locked via `FOR NO KEY UPDATE`
/// under `cls.candidate_class = 'ELIGIBLE'`.
///
/// No constructor is exposed outside this module; only
/// [`lock_eligible_replay_source_tx`] can produce a value.
pub(super) struct LockedEligibleReplaySource {
    job: Box<JobQueueRecord>,
    execution_resource_key: Option<String>,
}

impl LockedEligibleReplaySource {
    pub(super) const fn job(&self) -> &JobQueueRecord {
        &self.job
    }

    pub(super) fn execution_resource_key(&self) -> Option<&str> {
        self.execution_resource_key.as_deref()
    }
}

/// Exhaustive classification decoded from an unlocked compare-and-replay read.
///
/// [`Self::BecameEligible`] intentionally carries no source payload so callers
/// cannot pass an unlocked observation to replay enqueue and must retry
/// [`lock_eligible_replay_source_tx`].
pub(super) enum UnlockedReplayClassification {
    BecameEligible,
    WorkflowManaged,
    Mismatch { actual: Box<JobQueueRecord> },
}

enum DecodedReplayCandidate {
    Eligible {
        job: Box<JobQueueRecord>,
        execution_resource_key: Option<String>,
    },
    WorkflowManaged,
    Mismatch {
        actual: Box<JobQueueRecord>,
    },
}

impl UnlockedReplayClassification {
    fn from_decoded(decoded: DecodedReplayCandidate) -> Self {
        match decoded {
            DecodedReplayCandidate::Eligible { .. } => Self::BecameEligible,
            DecodedReplayCandidate::WorkflowManaged => Self::WorkflowManaged,
            DecodedReplayCandidate::Mismatch { actual } => Self::Mismatch { actual },
        }
    }
}

pub(super) async fn lock_eligible_replay_source_tx(
    tx: &mut DbTx<'_>,
    request: &CompareAndReplaySucceededJob<'_>,
) -> Result<Option<LockedEligibleReplaySource>> {
    // Replay does not change the source's key, so NO KEY UPDATE composes with
    // the replay-lineage foreign-key insert.
    let sql = format!(
        "SELECT
            {JOB_QUEUE_COLUMNS_SQL},
            job_queue.execution_resource_key,
            cls.candidate_class
         FROM job_queue
         {REPLAY_CANDIDATE_CLASS_LATERAL_SQL}
         WHERE job_queue.id = $1
           AND job_queue.organization_id IS NOT DISTINCT FROM $2::uuid
           AND cls.candidate_class = 'ELIGIBLE'
         FOR NO KEY UPDATE OF job_queue"
    );
    // Only fixed SQL fragments are interpolated; request values are bound.
    let row = sqlx::query_as::<_, ReplayCandidateRow>(sqlx::AssertSqlSafe(sql))
        .bind(request.source_job_id)
        .bind(request.scope.organization_id())
        .bind(request.expected_run_number)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("lock successful job replay source", error)
        })?;

    let Some(row) = row else {
        return Ok(None);
    };
    match decode_replay_candidate(row, request.expected_run_number)? {
        DecodedReplayCandidate::Eligible {
            job,
            execution_resource_key,
        } => Ok(Some(LockedEligibleReplaySource {
            job,
            execution_resource_key,
        })),
        DecodedReplayCandidate::WorkflowManaged | DecodedReplayCandidate::Mismatch { .. } => {
            Err(invalid_candidate_classification_error(
                "compare-and-replay lock query returned a non-eligible source row",
            ))
        }
    }
}

pub(super) async fn classify_unlocked_replay_source_tx(
    tx: &mut DbTx<'_>,
    request: &CompareAndReplaySucceededJob<'_>,
) -> Result<Option<UnlockedReplayClassification>> {
    // A rejected or stale observation is read without retaining a row lock in
    // the caller transaction.
    let sql = format!(
        "SELECT
            {JOB_QUEUE_COLUMNS_SQL},
            job_queue.execution_resource_key,
            cls.candidate_class
         FROM job_queue
         {REPLAY_CANDIDATE_CLASS_LATERAL_SQL}
         WHERE job_queue.id = $1
           AND job_queue.organization_id IS NOT DISTINCT FROM $2::uuid"
    );
    // Only fixed SQL fragments are interpolated; request values are bound.
    let row = sqlx::query_as::<_, ReplayCandidateRow>(sqlx::AssertSqlSafe(sql))
        .bind(request.source_job_id)
        .bind(request.scope.organization_id())
        .bind(request.expected_run_number)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("read successful job replay mismatch", error)
        })?;

    row.map(|row| {
        decode_replay_candidate(row, request.expected_run_number)
            .map(UnlockedReplayClassification::from_decoded)
    })
    .transpose()
}

fn decode_replay_candidate(
    row: ReplayCandidateRow,
    expected_run_number: i32,
) -> Result<DecodedReplayCandidate> {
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
            Ok(DecodedReplayCandidate::Eligible {
                job: Box::new(job),
                execution_resource_key: row.execution_resource_key,
            })
        }
        "WORKFLOW_MANAGED" => {
            if !matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-replay classified a mismatched row as WORKFLOW_MANAGED",
                ));
            }
            Ok(DecodedReplayCandidate::WorkflowManaged)
        }
        "MISMATCH" => {
            if matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-replay classified a matching row as MISMATCH",
                ));
            }
            Ok(DecodedReplayCandidate::Mismatch {
                actual: Box::new(job),
            })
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

    use super::super::super::rows::RawPgTimestamp;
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
            next_run_at: RawPgTimestamp::from(t),
            reap_deferred_until: None,
            lease_expires_at: None,
            last_heartbeat_at: None,
            worker_id: None,
            started_at: Some(RawPgTimestamp::from(t)),
            finished_at: Some(RawPgTimestamp::from(t + Duration::seconds(5))),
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

    fn assert_inconsistent(result: Result<DecodedReplayCandidate>) {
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
        let DecodedReplayCandidate::Eligible {
            job,
            execution_resource_key,
        } = eligible
        else {
            panic!("expected Eligible");
        };
        assert_eq!(job.status(), JobStatus::Succeeded);
        assert_eq!(execution_resource_key.as_deref(), Some("resource-a"));
        assert!(matches!(
            UnlockedReplayClassification::from_decoded(DecodedReplayCandidate::Eligible {
                job,
                execution_resource_key,
            }),
            UnlockedReplayClassification::BecameEligible
        ));

        let workflow = decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("SUCCEEDED", 2),
                execution_resource_key: None,
                candidate_class: "WORKFLOW_MANAGED".into(),
            },
            2,
        )
        .expect("decode workflow-managed replay source");
        assert!(matches!(
            UnlockedReplayClassification::from_decoded(workflow),
            UnlockedReplayClassification::WorkflowManaged
        ));

        let mismatch = decode_replay_candidate(
            ReplayCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                execution_resource_key: None,
                candidate_class: "MISMATCH".into(),
            },
            2,
        )
        .expect("decode mismatched replay source");
        let UnlockedReplayClassification::Mismatch { actual } =
            UnlockedReplayClassification::from_decoded(mismatch)
        else {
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
