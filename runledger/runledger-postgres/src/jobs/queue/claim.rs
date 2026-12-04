use std::collections::HashMap;

use runledger_core::jobs::{JobStatus, JobType};
use sqlx::types::Uuid;

use crate::{DbPool, DbTx, Error, JobLeaseDecodeError, QueryError, QueryErrorCategory, Result};

use super::super::errors::{
    claim_batch_mismatch, validate_positive_lease_duration, validate_worker_id,
};
use super::super::rows::{JobLeaseStateRow, JobQueueRow, RawPgTimestamp};
use super::super::types::{ClaimedJob, JobLeaseState};
use super::super::workflows::on_claimed;
use super::attempts::AttemptClaimOrigin;

const MIN_RESOURCE_HEAD_WINDOW: i64 = 1_024;
const MAX_RESOURCE_HEAD_WINDOW: i64 = 16_384;
const RESOURCE_HEAD_WINDOW_PER_CLAIM: i64 = 64;
const MIN_MALFORMED_HEAD_WINDOW: i64 = 16;
const MAX_MALFORMED_HEAD_WINDOW: i64 = 64;
const MAX_MALFORMED_CLAIM_WARNINGS: usize = 16;

struct ClaimRequest<'a> {
    worker_id: &'a str,
    lease_duration_seconds: i32,
    limit: i64,
    allowed_job_types: Option<&'a [JobType<'a>]>,
    claim_origin: AttemptClaimOrigin,
}

/// Claims due jobs for direct execution.
///
/// Migration: `claim_jobs` previously returned `Vec<JobQueueRecord>`. Use
/// [`ClaimedJob::identity`] for lifecycle writes or [`ClaimedJob::into_record`]
/// when only the owned record is needed.
pub async fn claim_jobs(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
) -> Result<Vec<ClaimedJob>> {
    validate_worker_id(worker_id)?;
    validate_positive_lease_duration(lease_duration_seconds)?;

    claim_jobs_inner(
        pool,
        ClaimRequest {
            worker_id,
            lease_duration_seconds,
            limit,
            allowed_job_types: None,
            claim_origin: AttemptClaimOrigin::Direct,
        },
    )
    .await
}

/// Claims due jobs of the allowed types for direct execution.
///
/// Migration: `claim_jobs_for_types` previously returned `Vec<JobQueueRecord>`. Use
/// [`ClaimedJob::identity`] for lifecycle writes or [`ClaimedJob::into_record`]
/// when only the owned record is needed.
pub async fn claim_jobs_for_types(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
    allowed_job_types: &[JobType<'_>],
) -> Result<Vec<ClaimedJob>> {
    validate_worker_id(worker_id)?;
    validate_positive_lease_duration(lease_duration_seconds)?;

    if allowed_job_types.is_empty() {
        return Ok(Vec::new());
    }

    claim_jobs_inner(
        pool,
        ClaimRequest {
            worker_id,
            lease_duration_seconds,
            limit,
            allowed_job_types: Some(allowed_job_types),
            claim_origin: AttemptClaimOrigin::Direct,
        },
    )
    .await
}

/// Claims due jobs for a worker that will persist the start of execution.
///
/// Migration: `claim_prestart_jobs` previously returned `Vec<JobQueueRecord>`. Use
/// [`ClaimedJob::identity`] for lifecycle writes or [`ClaimedJob::into_record`]
/// when only the owned record is needed.
pub async fn claim_prestart_jobs(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
) -> Result<Vec<ClaimedJob>> {
    validate_worker_id(worker_id)?;
    validate_positive_lease_duration(lease_duration_seconds)?;

    claim_jobs_inner(
        pool,
        ClaimRequest {
            worker_id,
            lease_duration_seconds,
            limit,
            allowed_job_types: None,
            claim_origin: AttemptClaimOrigin::WorkerPrestart,
        },
    )
    .await
}

/// Claims due jobs of the allowed types for a worker that will persist the start of execution.
///
/// Migration: `claim_prestart_jobs_for_types` previously returned `Vec<JobQueueRecord>`. Use
/// [`ClaimedJob::identity`] for lifecycle writes or [`ClaimedJob::into_record`]
/// when only the owned record is needed.
pub async fn claim_prestart_jobs_for_types(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
    allowed_job_types: &[JobType<'_>],
) -> Result<Vec<ClaimedJob>> {
    validate_worker_id(worker_id)?;
    validate_positive_lease_duration(lease_duration_seconds)?;

    if allowed_job_types.is_empty() {
        return Ok(Vec::new());
    }

    claim_jobs_inner(
        pool,
        ClaimRequest {
            worker_id,
            lease_duration_seconds,
            limit,
            allowed_job_types: Some(allowed_job_types),
            claim_origin: AttemptClaimOrigin::WorkerPrestart,
        },
    )
    .await
}

async fn rollback_claim(tx: DbTx<'_>, operation: Error) -> Error {
    match tx.rollback().await {
        Ok(()) => operation,
        Err(rollback) => Error::RollbackFailure(Box::new(crate::RollbackFailure {
            operation,
            rollback,
        })),
    }
}

async fn claim_jobs_inner(pool: &DbPool, request: ClaimRequest<'_>) -> Result<Vec<ClaimedJob>> {
    if request.limit <= 0 {
        return Ok(Vec::new());
    }

    let mut tx = pool
        .begin()
        .await
        .map_err(|error| Error::ConnectionError(error.to_string()))?;

    let claimed = match lease_claimed_rows_tx(&mut tx, &request).await {
        Ok(claimed) => claimed,
        Err(error) => return Err(rollback_claim(tx, error).await),
    };
    tx.commit()
        .await
        .map_err(|error| Error::commit_unconfirmed("commit job claim", error))?;

    Ok(claimed)
}

async fn lease_claimed_rows_tx(
    tx: &mut DbTx<'_>,
    request: &ClaimRequest<'_>,
) -> Result<Vec<ClaimedJob>> {
    let claim_ids = fetch_claim_ids(tx, request).await?;
    let malformed_head_error = inspect_malformed_pending_head_tx(tx, request).await?;
    if claim_ids.is_empty() {
        return match malformed_head_error {
            Some(error) => Err(error),
            None => Ok(Vec::new()),
        };
    }

    // Validate every locked PENDING candidate through the canonical lease
    // decoder before mutating `status`, `worker_id`, `attempt`, or timestamps.
    let mut expected = locked_pending_claims_tx(tx, &claim_ids).await?;

    let updated = sqlx::query!(
        "UPDATE job_queue
         SET status = 'LEASED',
             attempt = attempt + 1,
             worker_id = $1,
             next_run_at = LEAST(next_run_at, now()),
             lease_expires_at = now() + make_interval(secs => $2::int4),
             last_heartbeat_at = now(),
             started_at = COALESCE(started_at, now()),
             updated_at = now()
         WHERE id = ANY($3::uuid[])",
        request.worker_id,
        request.lease_duration_seconds,
        &claim_ids,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs update", error))?;
    if updated.rows_affected() != claim_ids.len() as u64 {
        return Err(claim_batch_mismatch("claim update skipped a selected job"));
    }

    let event_ids = record_claim_side_effects_tx(tx, &claim_ids, &expected, request).await?;
    super::finish_deferred_writes_tx(tx).await?;
    // A separate statement sees writes made by AFTER triggers on the lease and
    // audit statements. The candidate locks are still held. Restrict events
    // to this batch: a prestart release can reuse the same run and attempt.
    let rows = sqlx::query!(
        "SELECT
            id,
            job_type,
            organization_id,
            payload,
            status::text AS \"status!\",
            priority,
            run_number,
            attempt,
            max_attempts,
            timeout_seconds,
            next_run_at AS \"next_run_at: RawPgTimestamp\",
            reap_deferred_until AS \"reap_deferred_until: RawPgTimestamp\",
            lease_expires_at AS \"lease_expires_at: RawPgTimestamp\",
            last_heartbeat_at AS \"last_heartbeat_at: RawPgTimestamp\",
            worker_id,
            started_at AS \"started_at: RawPgTimestamp\",
            finished_at AS \"finished_at: RawPgTimestamp\",
            stage,
            progress_done,
            progress_total,
            progress_pct::float8 AS progress_pct,
            checkpoint,
            output,
            idempotency_key,
            status_reason,
            last_error_code,
            last_error_message,
            created_at,
            updated_at,
            claim_generation
         FROM job_queue jq
         WHERE id = ANY($1::uuid[])
           AND EXISTS (SELECT FROM job_attempts a
               WHERE (a.job_id, a.run_number, a.attempt) = (jq.id, jq.run_number, jq.attempt)
                 AND a.claim_origin = $3)
           AND EXISTS (SELECT FROM job_events e
               WHERE e.id = ANY($2::bigint[]) AND e.event_type = 'LEASED'
                 AND (e.job_id, e.run_number, e.attempt) = (jq.id, jq.run_number, jq.attempt))",
        &claim_ids,
        &event_ids,
        request.claim_origin.as_db_value(),
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("read persisted job claims", error))?;

    if rows.len() != claim_ids.len() {
        return Err(claim_batch_mismatch(
            "missing persisted claim or lease audit row",
        ));
    }
    rows.into_iter()
        .map(|row| {
            let prior = expected
                .remove(&row.id)
                .ok_or_else(|| claim_batch_mismatch("unexpected persisted claim ID"))?;
            if row.worker_id.as_deref() != Some(request.worker_id)
                || row.run_number != prior.run_number
                || prior.attempt.checked_add(1) != Some(row.attempt)
            {
                return Err(claim_batch_mismatch(
                    "persisted lease differs from requested claim",
                ));
            }
            if prior.generation.checked_add(1) != Some(row.claim_generation) {
                return Err(Error::QueryError(QueryError::from_classified(
                    QueryErrorCategory::Internal,
                    "job.claim_generation_not_advanced",
                    "The database did not advance the job claim generation.",
                    "check the job_queue status transition trigger",
                )));
            }
            let record = JobQueueRow {
                id: row.id,
                job_type: row.job_type,
                organization_id: row.organization_id,
                payload: row.payload,
                status: row.status,
                priority: row.priority,
                run_number: row.run_number,
                attempt: row.attempt,
                max_attempts: row.max_attempts,
                timeout_seconds: row.timeout_seconds,
                next_run_at: row.next_run_at,
                reap_deferred_until: row.reap_deferred_until,
                lease_expires_at: row.lease_expires_at,
                last_heartbeat_at: row.last_heartbeat_at,
                worker_id: row.worker_id,
                started_at: row.started_at,
                finished_at: row.finished_at,
                stage: row.stage,
                progress_done: row.progress_done,
                progress_total: row.progress_total,
                progress_pct: row.progress_pct,
                checkpoint: row.checkpoint,
                output: row.output,
                idempotency_key: row.idempotency_key,
                status_reason: row.status_reason,
                last_error_code: row.last_error_code,
                last_error_message: row.last_error_message,
                created_at: row.created_at,
                updated_at: row.updated_at,
            }
            .into_record()?;
            ClaimedJob::from_claim(record, row.claim_generation)
        })
        .collect()
}

struct PendingClaim {
    run_number: i32,
    attempt: i32,
    generation: i64,
}

async fn locked_pending_claims_tx(
    tx: &mut DbTx<'_>,
    claim_ids: &[Uuid],
) -> Result<HashMap<Uuid, PendingClaim>> {
    let rows = sqlx::query!(
        "SELECT id, run_number, claim_generation,
            status::text AS \"status!\",
            attempt,
            next_run_at AS \"next_run_at: RawPgTimestamp\",
            reap_deferred_until AS \"reap_deferred_until: RawPgTimestamp\",
            lease_expires_at AS \"lease_expires_at: RawPgTimestamp\",
            last_heartbeat_at AS \"last_heartbeat_at: RawPgTimestamp\",
            worker_id,
            started_at AS \"started_at: RawPgTimestamp\",
            finished_at AS \"finished_at: RawPgTimestamp\"
         FROM job_queue
         WHERE id = ANY($1::uuid[])",
        claim_ids,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("validate pending claim candidates", error)
    })?;

    let mut expected = HashMap::with_capacity(rows.len());
    for row in rows {
        let state = JobLeaseStateRow {
            status: row.status,
            attempt: row.attempt,
            next_run_at: row.next_run_at,
            reap_deferred_until: row.reap_deferred_until,
            lease_expires_at: row.lease_expires_at,
            last_heartbeat_at: row.last_heartbeat_at,
            worker_id: row.worker_id,
            started_at: row.started_at,
            finished_at: row.finished_at,
        };
        match state.into_state()? {
            JobLeaseState::Pending { .. } => {}
            other => {
                return Err(Error::QueryError(QueryError::from_lease_decode_error(
                    JobLeaseDecodeError::UnexpectedStatus {
                        expected: JobStatus::Pending,
                        actual: other.status(),
                    },
                )));
            }
        }
        expected.insert(
            row.id,
            PendingClaim {
                run_number: row.run_number,
                attempt: row.attempt,
                generation: row.claim_generation,
            },
        );
    }

    Ok(expected)
}

#[allow(
    clippy::allow_attributes_without_reason,
    reason = "SQLx query macro expansion contains generated allow attributes without lint reasons"
)]
async fn inspect_malformed_pending_head_tx(
    tx: &mut DbTx<'_>,
    request: &ClaimRequest<'_>,
) -> Result<Option<Error>> {
    let head_window = malformed_head_window_limit(request.limit);
    let allowed_job_types = request.allowed_job_types.map(|allowed_job_types| {
        allowed_job_types
            .iter()
            .map(|job_type| job_type.as_str().to_owned())
            .collect::<Vec<_>>()
    });
    // Bounded O(1) head inspection over the exact claim-priority order so
    // malformed PENDING rows are identified and logged without mutating them,
    // without letting them consume claim slots, and without scanning the full
    // queue.
    let rows = sqlx::query!(
        "WITH head AS MATERIALIZED (
            SELECT
                jq.id,
                jq.run_number,
                jq.status::text AS status,
                jq.attempt,
                jq.claim_generation,
                jq.next_run_at,
                jq.reap_deferred_until,
                jq.lease_expires_at,
                jq.last_heartbeat_at,
                jq.worker_id,
                jq.started_at,
                jq.finished_at
            FROM job_queue jq
            WHERE jq.status = 'PENDING'
              AND jq.next_run_at <= now()
              AND ($1::text[] IS NULL OR jq.job_type = ANY($1::text[]))
            ORDER BY
                jq.priority DESC,
                jq.next_run_at ASC,
                jq.created_at ASC,
                jq.id ASC
            LIMIT $2
         )
         SELECT
            id AS \"id!\",
            claim_generation AS \"claim_generation!\",
            run_number AS \"run_number!\",
            status AS \"status!\",
            attempt AS \"attempt!\",
            next_run_at AS \"next_run_at!: RawPgTimestamp\",
            reap_deferred_until AS \"reap_deferred_until: RawPgTimestamp\",
            lease_expires_at AS \"lease_expires_at: RawPgTimestamp\",
            last_heartbeat_at AS \"last_heartbeat_at: RawPgTimestamp\",
            worker_id,
            started_at AS \"started_at: RawPgTimestamp\",
            finished_at AS \"finished_at: RawPgTimestamp\"
         FROM head
         WHERE NOT (
             claim_generation < $3
             AND isfinite(next_run_at)
             AND worker_id IS NULL
             AND lease_expires_at IS NULL
             AND last_heartbeat_at IS NULL
             AND finished_at IS NULL
             AND (
                 (attempt = 0 AND started_at IS NULL)
                 OR (
                     attempt > 0
                     AND started_at IS NOT NULL
                     AND isfinite(started_at)
                     AND started_at <= '262142-12-31T23:59:59.999999Z'::timestamptz
                 )
             )
         )",
        allowed_job_types.as_deref(),
        head_window,
        i64::MAX,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("inspect malformed pending claim candidates", error)
    })?;

    let mut first_error = None;
    let mut logged_count = 0usize;
    let mut omitted_count = 0usize;
    for row in rows {
        let job_id = row.id;
        let run_number = row.run_number;
        let attempt = row.attempt;
        let decoded = JobLeaseStateRow {
            status: row.status,
            attempt,
            next_run_at: row.next_run_at,
            reap_deferred_until: row.reap_deferred_until,
            lease_expires_at: row.lease_expires_at,
            last_heartbeat_at: row.last_heartbeat_at,
            worker_id: row.worker_id,
            started_at: row.started_at,
            finished_at: row.finished_at,
        }
        .into_state();
        let error = match decoded {
            Err(error) => error,
            Ok(_) if row.claim_generation == i64::MAX => {
                Error::QueryError(QueryError::from_classified(
                    QueryErrorCategory::Internal,
                    "job.claim_generation_exhausted",
                    "The job cannot issue another claim generation.",
                    "pending job_queue row has reached the maximum claim_generation",
                ))
            }
            Ok(_) => continue,
        };
        if logged_count < MAX_MALFORMED_CLAIM_WARNINGS {
            log_sanitized_malformed_claim_candidate(job_id, run_number, attempt, &error);
            logged_count += 1;
        } else {
            omitted_count += 1;
        }
        if first_error.is_none() {
            first_error = Some(error);
        }
    }
    if omitted_count > 0 {
        tracing::warn!(
            omitted_malformed_pending_candidates = omitted_count,
            "claim skipped additional malformed PENDING candidates beyond per-pass warning cap"
        );
    }

    Ok(first_error)
}

fn log_sanitized_malformed_claim_candidate(
    job_id: Uuid,
    run_number: i32,
    attempt: i32,
    error: &Error,
) {
    if let Error::QueryError(query_error) = error {
        let diagnostics = query_error.sanitized_diagnostics();
        tracing::warn!(
            job_id = %job_id,
            run_number,
            attempt,
            error_code = diagnostics.code(),
            lease_decode_error = ?query_error.lease_decode_error(),
            "claim skipped malformed PENDING job candidate before lease update"
        );
    }
}

fn malformed_head_window_limit(claim_limit: i64) -> i64 {
    claim_limit.clamp(MIN_MALFORMED_HEAD_WINDOW, MAX_MALFORMED_HEAD_WINDOW)
}

async fn record_claim_side_effects_tx(
    tx: &mut DbTx<'_>,
    job_ids: &[Uuid],
    expected: &HashMap<Uuid, PendingClaim>,
    request: &ClaimRequest<'_>,
) -> Result<Vec<i64>> {
    on_claimed(tx, job_ids).await?;

    // Candidate selection and leasing hold these job-row locks until commit.
    // Read each row's run, attempt and stage directly, without parallel arrays
    // or a round trip per job. Any side-effect failure rolls back the whole claim.
    let attempts = sqlx::query!(
        "INSERT INTO job_attempts (
            job_id,
            run_number,
            attempt,
            worker_id,
            leased_at,
            started_at,
            claim_origin,
            execution_started_persisted_at
         )
         SELECT id, run_number, attempt, $2, now(), now(), $3, NULL
         FROM job_queue
         WHERE id = ANY($1::uuid[])
         RETURNING job_id, run_number, attempt",
        job_ids,
        request.worker_id,
        request.claim_origin.as_db_value(),
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs attempt insert", error))?;
    // The unique (job_id, run_number, attempt) constraint rules out duplicates.
    if attempts.len() != job_ids.len()
        || !attempts.iter().all(|row| {
            expected.get(&row.job_id).is_some_and(|prior| {
                prior.run_number == row.run_number
                    && prior.attempt.checked_add(1) == Some(row.attempt)
            })
        })
    {
        return Err(claim_batch_mismatch(
            "job_attempts insert differs from selected claims",
        ));
    }

    sqlx::query_scalar!(
        "INSERT INTO job_events (
            job_id,
            run_number,
            attempt,
            event_type,
            stage,
            payload
         )
         SELECT id,
                run_number,
                attempt,
                'LEASED',
                stage,
                jsonb_build_object('worker_id', $2::text, 'lease_duration_seconds', $3::int4)
         FROM job_queue
         WHERE id = ANY($1::uuid[])
         RETURNING id",
        job_ids,
        request.worker_id,
        request.lease_duration_seconds,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs event insert", error))
}

#[allow(
    clippy::allow_attributes_without_reason,
    reason = "SQLx query macro expansion contains generated allow attributes without lint reasons"
)]
async fn fetch_claim_ids(tx: &mut DbTx<'_>, request: &ClaimRequest<'_>) -> Result<Vec<Uuid>> {
    let resource_head_window = resource_head_window_limit(request.limit);
    let allowed_job_types = request.allowed_job_types.map(|allowed_job_types| {
        allowed_job_types
            .iter()
            .map(|job_type| job_type.as_str().to_owned())
            .collect::<Vec<_>>()
    });
    let query_result = sqlx::query_file_scalar!(
        "src/jobs/queue/claim_ids.sql",
        request.limit,
        request.worker_id,
        request.lease_duration_seconds,
        allowed_job_types.as_deref(),
        resource_head_window,
        i64::MAX,
    )
    .fetch_all(&mut **tx)
    .await;

    query_result
        .map_err(|error| Error::from_query_sqlx_with_context("claim jobs candidate list", error))
}

fn resource_head_window_limit(claim_limit: i64) -> i64 {
    claim_limit
        .saturating_mul(RESOURCE_HEAD_WINDOW_PER_CLAIM)
        .clamp(MIN_RESOURCE_HEAD_WINDOW, MAX_RESOURCE_HEAD_WINDOW)
}

pub(super) async fn release_expired_execution_resource_claims_tx(
    tx: &mut DbTx<'_>,
    limit: i64,
) -> Result<u64> {
    let released = sqlx::query(
        "WITH releasable AS MATERIALIZED (
            SELECT claim.resource_key
            FROM job_execution_resource_claims claim
            WHERE claim.release_after <= clock_timestamp()
               OR (
                   claim.release_after IS NULL
                   AND claim.lease_expires_at <= clock_timestamp()
                   AND NOT EXISTS (
                       SELECT 1
                       FROM job_queue jq
                       WHERE jq.id = claim.job_id
                         AND jq.run_number = claim.run_number
                         AND jq.attempt = claim.attempt
                         AND jq.worker_id = claim.worker_id
                         AND jq.status = 'LEASED'
                   )
               )
            ORDER BY COALESCE(claim.release_after, claim.lease_expires_at), claim.resource_key
            FOR UPDATE OF claim SKIP LOCKED
            LIMIT $1
         )
         DELETE FROM job_execution_resource_claims claim
         USING releasable
         WHERE claim.resource_key = releasable.resource_key",
    )
    .bind(limit)
    .execute(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("release expired execution resource claims", error)
    })?
    .rows_affected();
    Ok(released)
}

#[cfg(test)]
mod tests {
    use super::resource_head_window_limit;

    #[test]
    fn resource_head_window_scales_with_claim_size_within_fixed_bounds() {
        assert_eq!(resource_head_window_limit(1), 1_024);
        assert_eq!(resource_head_window_limit(16), 1_024);
        assert_eq!(resource_head_window_limit(100), 6_400);
        assert_eq!(resource_head_window_limit(i64::MAX), 16_384);
    }
}
