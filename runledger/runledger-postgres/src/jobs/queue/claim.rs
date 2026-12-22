use std::collections::HashSet;

use runledger_core::jobs::JobType;
use sqlx::Connection as _;
use sqlx::types::Uuid;

use crate::{DbPool, DbTx, Error, Result};

use super::super::errors::validate_positive_lease_duration;
use super::super::rows::JobQueueRow;
use super::super::types::JobQueueRecord;
use super::super::workflows::on_claimed;
use super::attempts::{ATTEMPT_CLAIM_ORIGIN_DIRECT, ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART};

const MIN_RESOURCE_HEAD_WINDOW: i64 = 1_024;
const MAX_RESOURCE_HEAD_WINDOW: i64 = 16_384;
const RESOURCE_HEAD_WINDOW_PER_CLAIM: i64 = 64;
const MAX_KEYED_CLAIM_ATTEMPTS: usize = 3;

#[derive(Clone, Copy)]
enum AttemptClaimOrigin {
    Direct,
    WorkerPrestart,
}

struct ClaimRequest<'a> {
    worker_id: &'a str,
    lease_duration_seconds: i32,
    limit: i64,
    allowed_job_types: Option<&'a [JobType<'a>]>,
    claim_origin: AttemptClaimOrigin,
}

impl AttemptClaimOrigin {
    const fn as_db_value(self) -> &'static str {
        match self {
            Self::Direct => ATTEMPT_CLAIM_ORIGIN_DIRECT,
            Self::WorkerPrestart => ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART,
        }
    }
}

pub async fn claim_jobs(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
) -> Result<Vec<JobQueueRecord>> {
    claim_jobs_inner(
        pool,
        worker_id,
        lease_duration_seconds,
        limit,
        None,
        AttemptClaimOrigin::Direct,
    )
    .await
}

pub async fn claim_jobs_for_types(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
    allowed_job_types: &[JobType<'_>],
) -> Result<Vec<JobQueueRecord>> {
    claim_jobs_inner(
        pool,
        worker_id,
        lease_duration_seconds,
        limit,
        Some(allowed_job_types),
        AttemptClaimOrigin::Direct,
    )
    .await
}

/// Claims jobs whose unstarted claim can be released or reaped without spending the attempt
/// until `mark_job_running` stores the start. Pass a fresh `worker_id` on every call so a
/// late start or release cannot match a later claim that reused the attempt number.
pub async fn claim_prestart_jobs(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
) -> Result<Vec<JobQueueRecord>> {
    claim_jobs_inner(
        pool,
        worker_id,
        lease_duration_seconds,
        limit,
        None,
        AttemptClaimOrigin::WorkerPrestart,
    )
    .await
}

/// Like [`claim_prestart_jobs`], for the given job types only.
pub async fn claim_prestart_jobs_for_types(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
    allowed_job_types: &[JobType<'_>],
) -> Result<Vec<JobQueueRecord>> {
    claim_jobs_inner(
        pool,
        worker_id,
        lease_duration_seconds,
        limit,
        Some(allowed_job_types),
        AttemptClaimOrigin::WorkerPrestart,
    )
    .await
}

async fn claim_jobs_inner(
    pool: &DbPool,
    worker_id: &str,
    lease_duration_seconds: i32,
    limit: i64,
    allowed_job_types: Option<&[JobType<'_>]>,
    claim_origin: AttemptClaimOrigin,
) -> Result<Vec<JobQueueRecord>> {
    validate_positive_lease_duration(lease_duration_seconds)?;
    if matches!(allowed_job_types, Some([])) {
        return Ok(Vec::new());
    }

    let request = ClaimRequest {
        worker_id,
        lease_duration_seconds,
        limit,
        allowed_job_types,
        claim_origin,
    };
    let mut conn = pool
        .acquire()
        .await
        .map_err(|error| Error::ConnectionError(error.to_string()))?;

    for _ in 0..MAX_KEYED_CLAIM_ATTEMPTS {
        let mut tx = conn
            .begin()
            .await
            .map_err(|error| Error::ConnectionError(error.to_string()))?;
        let candidates = fetch_claim_candidates(&mut tx, &request).await?;
        if candidates.is_empty() {
            tx.rollback()
                .await
                .map_err(|error| Error::ConnectionError(error.to_string()))?;
            return Ok(Vec::new());
        }

        let has_keyed_candidate = candidates
            .iter()
            .any(|candidate| candidate.has_execution_resource_key);
        let claim_ids = if !has_keyed_candidate {
            candidates
                .into_iter()
                .map(|candidate| candidate.id)
                .collect()
        } else {
            // Release workflow_steps and passed-over job locks before inserting
            // job_execution_resource_claims: job completions delete resource claims
            // before locking workflow_runs, so waiting on resource claims while
            // holding step locks can deadlock with concurrent run mutations.
            tx.rollback()
                .await
                .map_err(|error| Error::ConnectionError(error.to_string()))?;
            tx = conn
                .begin()
                .await
                .map_err(|error| Error::ConnectionError(error.to_string()))?;

            let candidate_ids = candidates
                .into_iter()
                .map(|candidate| candidate.id)
                .collect::<Vec<_>>();
            let claim_ids = acquire_keyed_claim_ids_tx(&mut tx, &candidate_ids, &request).await?;
            if claim_ids.is_empty() {
                tx.rollback()
                    .await
                    .map_err(|error| Error::ConnectionError(error.to_string()))?;
                continue;
            }
            claim_ids
        };

        let claimed = lease_claimed_rows_tx(&mut tx, &claim_ids, &request).await?;
        if !claimed.is_empty() {
            record_claim_side_effects_tx(&mut tx, &claimed, &request).await?;
        }

        tx.commit()
            .await
            .map_err(|error| Error::commit_unconfirmed("commit job claim", error))?;

        return Ok(claimed);
    }

    Ok(Vec::new())
}

async fn lease_claimed_rows_tx(
    tx: &mut DbTx<'_>,
    claim_ids: &[Uuid],
    request: &ClaimRequest<'_>,
) -> Result<Vec<JobQueueRecord>> {
    if claim_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query_as!(
        JobQueueRow,
        "UPDATE job_queue
         SET status = 'LEASED',
             attempt = attempt + 1,
             worker_id = $1,
             lease_expires_at = now() + make_interval(secs => $2::int4),
             last_heartbeat_at = now(),
             started_at = COALESCE(started_at, now()),
             updated_at = now()
         WHERE id = ANY($3::uuid[])
         RETURNING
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
            next_run_at,
            lease_expires_at,
            last_heartbeat_at,
            worker_id,
            started_at,
            finished_at,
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
            updated_at",
        request.worker_id,
        request.lease_duration_seconds,
        claim_ids,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs update", error))?;

    let claimed: Vec<JobQueueRecord> = rows
        .into_iter()
        .map(JobQueueRow::into_record)
        .collect::<Result<_>>()?;

    Ok(claimed)
}

async fn record_claim_side_effects_tx(
    tx: &mut DbTx<'_>,
    claimed: &[JobQueueRecord],
    request: &ClaimRequest<'_>,
) -> Result<()> {
    let job_ids = claimed.iter().map(|job| job.id).collect::<Vec<_>>();
    on_claimed(tx, &job_ids).await?;

    sqlx::query!(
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
         WHERE id = ANY($1::uuid[])",
        &job_ids,
        request.worker_id,
        request.claim_origin.as_db_value(),
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs attempt insert", error))?;

    sqlx::query!(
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
         WHERE id = ANY($1::uuid[])",
        &job_ids,
        request.worker_id,
        request.lease_duration_seconds,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs event insert", error))?;

    Ok(())
}

struct ClaimCandidate {
    id: Uuid,
    has_execution_resource_key: bool,
}

struct AcquiredClaimCandidate {
    id: Uuid,
    acquired_resource: bool,
}

#[allow(
    clippy::allow_attributes_without_reason,
    reason = "SQLx query macro expansion contains generated allow attributes without lint reasons"
)]
async fn fetch_claim_candidates(
    tx: &mut DbTx<'_>,
    request: &ClaimRequest<'_>,
) -> Result<Vec<ClaimCandidate>> {
    let resource_head_window = resource_head_window_limit(request.limit);
    let allowed_job_types = request.allowed_job_types.map(super::job_type_strings);
    let query_result = sqlx::query_file_as!(
        ClaimCandidate,
        "src/jobs/queue/claim_ids.sql",
        request.limit,
        allowed_job_types.as_deref(),
        resource_head_window,
    )
    .fetch_all(&mut **tx)
    .await;

    query_result
        .map_err(|error| Error::from_query_sqlx_with_context("claim jobs candidate list", error))
}

#[allow(
    clippy::allow_attributes_without_reason,
    reason = "SQLx query macro expansion contains generated allow attributes without lint reasons"
)]
async fn acquire_keyed_claim_ids_tx(
    tx: &mut DbTx<'_>,
    candidate_ids: &[Uuid],
    request: &ClaimRequest<'_>,
) -> Result<Vec<Uuid>> {
    let allowed_job_types = request.allowed_job_types.map(super::job_type_strings);
    let acquired = sqlx::query_as!(
        AcquiredClaimCandidate,
        r#"WITH locked_jobs AS MATERIALIZED (
            SELECT
                jq.id,
                jq.execution_resource_key,
                jq.run_number,
                jq.attempt,
                jq.priority,
                jq.next_run_at,
                jq.created_at
            FROM job_queue jq
            WHERE jq.id = ANY($1::uuid[])
              AND jq.status = 'PENDING'
              AND jq.next_run_at <= now()
              AND ($4::text[] IS NULL OR jq.job_type = ANY($4::text[]))
              AND (
                  jq.execution_resource_key IS NULL
                  OR NOT EXISTS (
                      SELECT 1
                      FROM job_execution_resource_claims rc
                      WHERE rc.resource_key = jq.execution_resource_key
                  )
              )
            ORDER BY jq.id ASC
            FOR UPDATE OF jq SKIP LOCKED
        ),
        acquired AS (
            INSERT INTO job_execution_resource_claims (
                resource_key,
                job_id,
                run_number,
                attempt,
                worker_id,
                lease_expires_at
            )
            SELECT
                execution_resource_key,
                id,
                run_number,
                attempt + 1,
                $2,
                now() + make_interval(secs => $3::int4)
            FROM locked_jobs
            WHERE execution_resource_key IS NOT NULL
            ORDER BY execution_resource_key
            ON CONFLICT DO NOTHING
            RETURNING job_id
        )
        SELECT
            lj.id AS "id!",
            (lj.execution_resource_key IS NOT NULL) AS "acquired_resource!"
        FROM locked_jobs lj
        WHERE lj.execution_resource_key IS NULL
           OR lj.id IN (SELECT job_id FROM acquired)
        ORDER BY
            lj.priority DESC,
            lj.next_run_at ASC,
            lj.created_at ASC,
            lj.id ASC"#,
        candidate_ids,
        request.worker_id,
        request.lease_duration_seconds,
        allowed_job_types.as_deref(),
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs resource acquire", error))?;

    if acquired.is_empty() {
        return Ok(Vec::new());
    }

    let acquired_ids = acquired.iter().map(|row| row.id).collect::<Vec<_>>();
    let claimable_ids = sqlx::query_scalar!(
        r#"SELECT e.id AS "id!"
           FROM unnest($1::uuid[]) WITH ORDINALITY AS e(id, ord)
           WHERE (SELECT 1 FROM workflow_steps ws WHERE ws.job_id = e.id) IS NULL
              OR EXISTS (
                  SELECT 1
                  FROM workflow_steps ws
                  WHERE ws.job_id = e.id
                  FOR NO KEY UPDATE SKIP LOCKED
              )
           ORDER BY e.ord ASC"#,
        &acquired_ids,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim jobs workflow step lock", error))?;

    if claimable_ids.len() < acquired.len() && !claimable_ids.is_empty() {
        let claimable_set = claimable_ids.iter().copied().collect::<HashSet<_>>();
        let dropped_keyed_ids = acquired
            .iter()
            .filter(|row| row.acquired_resource && !claimable_set.contains(&row.id))
            .map(|row| row.id)
            .collect::<Vec<_>>();
        if !dropped_keyed_ids.is_empty() {
            sqlx::query!(
                "DELETE FROM job_execution_resource_claims
                 WHERE job_id = ANY($1::uuid[])",
                &dropped_keyed_ids,
            )
            .execute(&mut **tx)
            .await
            .map_err(|error| {
                Error::from_query_sqlx_with_context("claim jobs release skipped resources", error)
            })?;
        }
    }

    Ok(claimable_ids)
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
    // Claims of jobs still LEASED are skipped before LIMIT: a reaper can leave many expired
    // leases for their owner, and those must not hide a claim that can be released.
    let released = sqlx::query(
        "WITH expired AS MATERIALIZED (
            SELECT resource_key
            FROM job_execution_resource_claims held
            WHERE (
                release_after IS NOT NULL
                AND release_after <= clock_timestamp()
            )
            OR (
                release_after IS NULL
                AND lease_expires_at <= clock_timestamp()
                AND NOT EXISTS (
                    SELECT 1
                    FROM job_queue jq
                    WHERE jq.id = held.job_id
                      AND jq.run_number = held.run_number
                      AND jq.attempt = held.attempt
                      AND jq.worker_id = held.worker_id
                      AND jq.status = 'LEASED'
                )
            )
            ORDER BY COALESCE(release_after, lease_expires_at) ASC, resource_key ASC
            FOR UPDATE SKIP LOCKED
            LIMIT $1
         )
         DELETE FROM job_execution_resource_claims claim
         USING expired
         WHERE claim.resource_key = expired.resource_key
           AND (
               claim.release_after IS NOT NULL
               OR NOT EXISTS (
                   SELECT 1
                   FROM job_queue jq
                   WHERE jq.id = claim.job_id
                     AND jq.run_number = claim.run_number
                     AND jq.attempt = claim.attempt
                     AND jq.worker_id = claim.worker_id
                     AND jq.status = 'LEASED'
               )
           )",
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
