use chrono::{DateTime, Utc};
use sqlx::types::Uuid;

use crate::{DbTx, Error, Result};

use super::super::errors::invalid_candidate_classification_error;
use super::super::queue::advance::JOB_QUEUE_COLUMNS_SQL;
use super::super::rows::JobQueueRow;
use super::super::types::{CompareAndRequeueJob, JobQueueRecord, RequeueableJobStatus};

/// Single SQL `CASE` classification shared by the locking query and the
/// read-only mismatch/rejection query for compare-and-requeue.
///
/// Bind positions:
/// - `$3::text`: expected [`RequeueableJobStatus::as_db_value`]
/// - `$4::int4`: expected `run_number`
const REQUEUE_CANDIDATE_CLASS_LATERAL_SQL: &str = "CROSS JOIN LATERAL (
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
struct RequeueCandidateRow {
    #[sqlx(flatten)]
    job: JobQueueRow,
    candidate_class: String,
}

/// Witness proving the compare-and-requeue target row was locked via
/// `FOR NO KEY UPDATE` under `cls.candidate_class = 'ELIGIBLE'`.
///
/// No constructor is exposed outside this module; only
/// [`lock_compare_and_requeue_candidate_tx`] can produce a value.
pub(super) struct LockedEligibleRequeueCandidate {
    job: JobQueueRecord,
}

impl LockedEligibleRequeueCandidate {
    pub(super) const fn job_id(&self) -> Uuid {
        self.job.id
    }

    pub(super) fn into_job(self) -> JobQueueRecord {
        self.job
    }
}

/// Exhaustive classification decoded from an unlocked compare-and-requeue read.
///
/// [`Self::BecameEligible`] intentionally carries no job payload so callers
/// cannot pass an unlocked observation to mutation and must retry
/// [`lock_compare_and_requeue_candidate_tx`].
pub(super) enum UnlockedRequeueClassification {
    BecameEligible,
    WorkflowManaged,
    NotQuiesced {
        actual: JobQueueRecord,
        retry_after: DateTime<Utc>,
    },
    Mismatch {
        actual: JobQueueRecord,
    },
}

enum DecodedRequeueCandidate {
    Eligible(JobQueueRecord),
    WorkflowManaged,
    NotQuiesced {
        actual: JobQueueRecord,
        retry_after: DateTime<Utc>,
    },
    Mismatch {
        actual: JobQueueRecord,
    },
}

impl UnlockedRequeueClassification {
    fn from_decoded(decoded: DecodedRequeueCandidate) -> Self {
        match decoded {
            DecodedRequeueCandidate::Eligible(_) => Self::BecameEligible,
            DecodedRequeueCandidate::WorkflowManaged => Self::WorkflowManaged,
            DecodedRequeueCandidate::NotQuiesced {
                actual,
                retry_after,
            } => Self::NotQuiesced {
                actual,
                retry_after,
            },
            DecodedRequeueCandidate::Mismatch { actual } => Self::Mismatch { actual },
        }
    }
}

pub(super) async fn lock_compare_and_requeue_candidate_tx(
    tx: &mut DbTx<'_>,
    request: &CompareAndRequeueJob<'_>,
) -> Result<Option<LockedEligibleRequeueCandidate>> {
    // Requeue never changes the job's identity, so NO KEY UPDATE is sufficient
    // and composes with the legacy keyed-enqueue path's KEY SHARE lock.
    let sql = format!(
        "SELECT
            {JOB_QUEUE_COLUMNS_SQL},
            cls.candidate_class
         FROM job_queue
         {REQUEUE_CANDIDATE_CLASS_LATERAL_SQL}
         WHERE job_queue.id = $1
           AND job_queue.organization_id IS NOT DISTINCT FROM $2::uuid
           AND cls.candidate_class = 'ELIGIBLE'
         FOR NO KEY UPDATE OF job_queue"
    );
    // Only fixed SQL fragments are interpolated; request values are bound.
    let row = sqlx::query_as::<_, RequeueCandidateRow>(sqlx::AssertSqlSafe(sql))
        .bind(request.job_id)
        .bind(request.scope.organization_id())
        .bind(request.expected_status.as_db_value())
        .bind(request.expected_run_number)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("lock compare-and-requeue job", error)
        })?;

    let Some(row) = row else {
        return Ok(None);
    };
    match decode_requeue_candidate(row, request.expected_status, request.expected_run_number)? {
        DecodedRequeueCandidate::Eligible(job) => Ok(Some(LockedEligibleRequeueCandidate { job })),
        DecodedRequeueCandidate::WorkflowManaged
        | DecodedRequeueCandidate::NotQuiesced { .. }
        | DecodedRequeueCandidate::Mismatch { .. } => Err(invalid_candidate_classification_error(
            "compare-and-requeue lock query returned a non-eligible row",
        )),
    }
}

pub(super) async fn classify_unlocked_requeue_candidate_tx(
    tx: &mut DbTx<'_>,
    request: &CompareAndRequeueJob<'_>,
) -> Result<Option<UnlockedRequeueClassification>> {
    // A mismatch/no-mutation read deliberately omits row locking so a
    // caller-owned transaction cannot stall a live worker or an operator
    // acting on a rejected row.
    let sql = format!(
        "SELECT
            {JOB_QUEUE_COLUMNS_SQL},
            cls.candidate_class
         FROM job_queue
         {REQUEUE_CANDIDATE_CLASS_LATERAL_SQL}
         WHERE job_queue.id = $1
           AND job_queue.organization_id IS NOT DISTINCT FROM $2::uuid"
    );
    // Only fixed SQL fragments are interpolated; request values are bound.
    let row = sqlx::query_as::<_, RequeueCandidateRow>(sqlx::AssertSqlSafe(sql))
        .bind(request.job_id)
        .bind(request.scope.organization_id())
        .bind(request.expected_status.as_db_value())
        .bind(request.expected_run_number)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("read compare-and-requeue mismatch", error)
        })?;

    row.map(|row| {
        decode_requeue_candidate(row, request.expected_status, request.expected_run_number)
            .map(UnlockedRequeueClassification::from_decoded)
    })
    .transpose()
}

fn decode_requeue_candidate(
    row: RequeueCandidateRow,
    expected_status: RequeueableJobStatus,
    expected_run_number: i32,
) -> Result<DecodedRequeueCandidate> {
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
            Ok(DecodedRequeueCandidate::Eligible(job))
        }
        "WORKFLOW_MANAGED" => {
            if !matches_expectation {
                return Err(invalid_candidate_classification_error(
                    "compare-and-requeue classified a mismatched row as WORKFLOW_MANAGED",
                ));
            }
            Ok(DecodedRequeueCandidate::WorkflowManaged)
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
            Ok(DecodedRequeueCandidate::NotQuiesced {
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
            Ok(DecodedRequeueCandidate::Mismatch { actual: job })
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

    fn assert_inconsistent(result: Result<DecodedRequeueCandidate>) {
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
        let DecodedRequeueCandidate::Eligible(job) = eligible else {
            panic!("expected Eligible");
        };
        assert_eq!(job.id, Uuid::from_u128(10));
        assert_eq!(job.status(), JobStatus::DeadLettered);
        assert!(matches!(
            UnlockedRequeueClassification::from_decoded(DecodedRequeueCandidate::Eligible(job)),
            UnlockedRequeueClassification::BecameEligible
        ));

        let workflow = decode_requeue_candidate(
            RequeueCandidateRow {
                job: base_job_row("DEAD_LETTERED", 2),
                candidate_class: "WORKFLOW_MANAGED".into(),
            },
            RequeueableJobStatus::DeadLettered,
            2,
        )
        .expect("decode workflow-managed");
        assert!(matches!(
            UnlockedRequeueClassification::from_decoded(workflow),
            UnlockedRequeueClassification::WorkflowManaged
        ));

        let mut quiescing_row = base_job_row("CANCELED", 2);
        let retry_after = t + Duration::seconds(45);
        quiescing_row.lease_expires_at = Some(RawPgTimestamp::from(retry_after));
        let not_quiesced = decode_requeue_candidate(
            RequeueCandidateRow {
                job: quiescing_row,
                candidate_class: "NOT_QUIESCED".into(),
            },
            RequeueableJobStatus::Canceled,
            2,
        )
        .expect("decode not quiesced");
        let UnlockedRequeueClassification::NotQuiesced {
            actual,
            retry_after: decoded_retry_after,
        } = UnlockedRequeueClassification::from_decoded(not_quiesced)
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
        let UnlockedRequeueClassification::Mismatch { actual } =
            UnlockedRequeueClassification::from_decoded(mismatch)
        else {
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
