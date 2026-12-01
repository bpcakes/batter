use sqlx::types::Uuid;

use crate::{DbPool, DbTx, Error, Result};

use super::super::errors::{
    lease_owner_mismatch_error, unstarted_claim_release_not_applicable_error,
};
use super::super::row_decode::parse_job_stage;
use super::super::rows::{JobLeaseStateRow, RawPgTimestamp};
use super::super::types::{JobLeaseIdentity, JobLeaseState};
use super::super::workflows::on_claim_released;
use super::attempts::{ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART, AttemptExecution};
use super::events::{
    RequeuedEventPayload, RequeuedJobEvent,
    insert_requeued_event_tx as insert_job_requeued_event_tx,
};
use super::lifecycle_timeouts::{cap_job_row_lock_timeout_tx, restore_job_row_lock_timeout_tx};

#[derive(Clone, Copy)]
pub(super) struct UnstartedClaimIdentity<'a> {
    pub job_id: Uuid,
    pub run_number: i32,
    pub attempt: i32,
    pub worker_id: &'a str,
    pub claim_generation: i64,
}

impl<'a> UnstartedClaimIdentity<'a> {
    const fn from_live_lease(identity: JobLeaseIdentity<'a>) -> Self {
        Self {
            job_id: identity.job_id(),
            run_number: identity.run_number(),
            attempt: identity.attempt(),
            worker_id: identity.worker_id(),
            claim_generation: identity.claim_generation(),
        }
    }

    const fn should_reset_started_at(self) -> bool {
        self.attempt == 1
    }
}

pub(super) enum TryReleaseUnstartedClaimResult {
    Released,
    NotApplicable,
}

async fn lock_and_classify_unstarted_claim_tx(
    tx: &mut DbTx<'_>,
    identity: UnstartedClaimIdentity<'_>,
) -> Result<()> {
    // Only the exact live claim may acquire a lock. A miss can still have
    // diagnostic evidence, but no subsequent read can grant the missing lock.
    let locked_job = sqlx::query_scalar!(
        "SELECT id FROM job_queue
         WHERE id = $1 AND run_number = $2 AND status = 'LEASED'
           AND attempt = $3 AND worker_id = $4 AND claim_generation = $5
           AND lease_expires_at > clock_timestamp()
           AND lease_expires_at < TIMESTAMPTZ '262143-01-01 00:00:00+00'
         FOR NO KEY UPDATE",
        identity.job_id,
        identity.run_number,
        identity.attempt,
        identity.worker_id,
        identity.claim_generation,
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("lock unstarted job claim for release", error)
    })?;

    // Read the queue, attempt and legacy start evidence in one snapshot for
    // both paths. A reclaimed job's attempt belongs to its new identity.
    let row = sqlx::query!(
        "SELECT
            jq.status::text AS \"status!\",
            jq.attempt,
            jq.next_run_at AS \"next_run_at: RawPgTimestamp\",
            jq.reap_deferred_until AS \"reap_deferred_until: RawPgTimestamp\",
            jq.lease_expires_at AS \"lease_expires_at: RawPgTimestamp\",
            jq.last_heartbeat_at AS \"last_heartbeat_at: RawPgTimestamp\",
            jq.worker_id,
            jq.started_at AS \"started_at: RawPgTimestamp\",
            jq.finished_at AS \"finished_at: RawPgTimestamp\",
            jq.stage,
            ja.claim_origin AS \"attempt_claim_origin?\",
            ja.execution_started_persisted_at AS \"execution_started_persisted_at?: RawPgTimestamp\",
            (
                SELECT je.occurred_at
                FROM job_events je
                WHERE je.job_id = jq.id
                  AND je.run_number = jq.run_number
                  AND je.attempt = jq.attempt
                  AND je.event_type = 'STAGE_CHANGED'
                  AND je.stage = 'running'
                ORDER BY je.id ASC
                LIMIT 1
            ) AS \"legacy_execution_started_persisted_at?: RawPgTimestamp\"
         FROM job_queue jq
         LEFT JOIN job_attempts ja
           ON ja.job_id = jq.id
          AND ja.run_number = jq.run_number
          AND ja.attempt = jq.attempt
         WHERE jq.id = $1 AND jq.run_number = $2 AND jq.claim_generation = $3",
        identity.job_id,
        identity.run_number,
        identity.claim_generation,
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("classify unstarted job claim for release", error)
    })?
    .ok_or_else(unstarted_claim_release_not_applicable_error)?;

    let lease = JobLeaseStateRow {
        status: row.status,
        attempt: row.attempt,
        next_run_at: row.next_run_at,
        reap_deferred_until: row.reap_deferred_until,
        lease_expires_at: row.lease_expires_at,
        last_heartbeat_at: row.last_heartbeat_at,
        worker_id: row.worker_id,
        started_at: row.started_at,
        finished_at: row.finished_at,
    }
    .into_state()?;
    let JobLeaseState::Leased {
        owner,
        attempt,
        heartbeat,
        ..
    } = lease
    else {
        return Err(unstarted_claim_release_not_applicable_error());
    };
    if owner.as_str() != identity.worker_id {
        return Err(lease_owner_mismatch_error());
    }
    if attempt.get() != identity.attempt {
        return Err(unstarted_claim_release_not_applicable_error());
    }

    let stage = parse_job_stage(row.stage)?;
    let execution = AttemptExecution::decode(
        stage,
        row.attempt_claim_origin,
        row.execution_started_persisted_at,
        row.legacy_execution_started_persisted_at,
        heartbeat,
    )?;

    match execution {
        AttemptExecution::PrestartUnstarted => locked_job
            .map(|_| ())
            .ok_or_else(unstarted_claim_release_not_applicable_error),
        AttemptExecution::UnstartedOrNonRunning
        | AttemptExecution::StartedWithoutRenewalHeartbeat { .. }
        | AttemptExecution::StartedWithRenewalHeartbeat { .. } => {
            Err(unstarted_claim_release_not_applicable_error())
        }
    }
}

#[derive(Clone, Copy)]
enum ReleaseAuthority {
    LiveWorker,
    ExpiredLeaseReaper,
}

async fn release_unstarted_job_queue_row_tx(
    tx: &mut DbTx<'_>,
    identity: UnstartedClaimIdentity<'_>,
    retry_delay_ms: i32,
    authority: ReleaseAuthority,
) -> Result<u64> {
    let rows_affected = sqlx::query!(
        "UPDATE job_queue
         SET status = 'PENDING',
             attempt = attempt - 1,
             lease_expires_at = NULL,
             last_heartbeat_at = NULL,
             worker_id = NULL,
             next_run_at = now() + ($6::bigint * interval '1 millisecond'),
             started_at = CASE
                WHEN $5 THEN NULL
                ELSE started_at
             END,
             status_reason = NULL,
             last_error_code = NULL,
             last_error_message = NULL,
             output = NULL,
             updated_at = now()
         WHERE id = $1
           AND run_number = $2
           AND attempt = $3
           AND status = 'LEASED'
           AND worker_id = $4
           AND claim_generation = $8
           AND ($9 OR lease_expires_at > clock_timestamp())
           AND EXISTS (
                SELECT 1
                FROM job_attempts ja
                WHERE ja.job_id = $1
                  AND ja.run_number = $2
                  AND ja.attempt = $3
                  AND ja.claim_origin = $7
                  AND ja.execution_started_persisted_at IS NULL
           )
           AND NOT EXISTS (
                SELECT 1
                FROM job_events je
                WHERE je.job_id = $1
                  AND je.run_number = $2
                  AND je.attempt = $3
                  AND je.event_type = 'STAGE_CHANGED'
                  AND je.stage = 'running'
           )",
        identity.job_id,
        identity.run_number,
        identity.attempt,
        identity.worker_id,
        identity.should_reset_started_at(),
        i64::from(retry_delay_ms.max(0)),
        ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART,
        identity.claim_generation,
        matches!(authority, ReleaseAuthority::ExpiredLeaseReaper),
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("release unstarted job claim", error))?
    .rows_affected();

    Ok(rows_affected)
}

async fn delete_attempt_row_tx(
    tx: &mut DbTx<'_>,
    identity: UnstartedClaimIdentity<'_>,
) -> Result<()> {
    sqlx::query!(
        "DELETE FROM job_attempts
         WHERE job_id = $1
           AND run_number = $2
           AND attempt = $3
           AND claim_origin = $4
           AND execution_started_persisted_at IS NULL",
        identity.job_id,
        identity.run_number,
        identity.attempt,
        ATTEMPT_CLAIM_ORIGIN_WORKER_PRESTART,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("delete unstarted job attempt", error))?;

    Ok(())
}

pub(super) async fn try_release_unstarted_job_claim_tx(
    tx: &mut DbTx<'_>,
    identity: UnstartedClaimIdentity<'_>,
    reason: &str,
    retry_delay_ms: i32,
) -> Result<TryReleaseUnstartedClaimResult> {
    let updated = release_unstarted_job_queue_row_tx(
        tx,
        identity,
        retry_delay_ms,
        ReleaseAuthority::ExpiredLeaseReaper,
    )
    .await?;
    if updated == 0 {
        return Ok(TryReleaseUnstartedClaimResult::NotApplicable);
    }

    finish_unstarted_job_claim_release_tx(tx, identity, reason).await?;

    Ok(TryReleaseUnstartedClaimResult::Released)
}

async fn finish_unstarted_job_claim_release_tx(
    tx: &mut DbTx<'_>,
    identity: UnstartedClaimIdentity<'_>,
    reason: &str,
) -> Result<()> {
    on_claim_released(tx, identity.job_id, identity.should_reset_started_at()).await?;
    delete_attempt_row_tx(tx, identity).await?;
    insert_job_requeued_event_tx(
        tx,
        RequeuedJobEvent {
            job_id: identity.job_id,
            completed_run_number: identity.run_number,
            attempt: Some(identity.attempt),
            stage: None,
            progress_done: None,
            progress_total: None,
            payload: RequeuedEventPayload::Basic { reason },
        },
        "insert unstarted-claim requeued event",
    )
    .await?;

    Ok(())
}

async fn release_unstarted_job_claim_tx(
    tx: &mut DbTx<'_>,
    identity: JobLeaseIdentity<'_>,
    reason: &str,
    retry_delay_ms: i32,
) -> Result<()> {
    let identity = UnstartedClaimIdentity::from_live_lease(identity);
    let previous_lock_timeout = cap_job_row_lock_timeout_tx(
        tx,
        "cap unstarted job claim release row-lock acquisition timeout",
    )
    .await?;
    lock_and_classify_unstarted_claim_tx(tx, identity).await?;
    // The queue UPDATE also locks the execution-resource claim in its trigger.
    let updated = release_unstarted_job_queue_row_tx(
        tx,
        identity,
        retry_delay_ms,
        ReleaseAuthority::LiveWorker,
    )
    .await?;
    restore_job_row_lock_timeout_tx(
        tx,
        &previous_lock_timeout,
        "restore unstarted job claim release row-lock timeout",
    )
    .await?;

    if updated == 0 {
        return Err(unstarted_claim_release_not_applicable_error());
    }

    finish_unstarted_job_claim_release_tx(tx, identity, reason).await
}

async fn rollback_release(tx: DbTx<'_>, operation: Error) -> Error {
    match tx.rollback().await {
        Ok(()) => operation,
        Err(rollback) => Error::RollbackFailure(Box::new(crate::RollbackFailure {
            operation,
            rollback,
        })),
    }
}

/// Releases an exact live worker lease before execution has started.
///
/// A replaced generation returns the unstarted-release refusal before decoding
/// the replacement. An unreadable expiry on the caller's generation is diagnosed
/// without locking the job row. An expired
/// exact claim can still report a malformed attempt through
/// [`QueryError::lease_decode_error`](crate::QueryError::lease_decode_error).
///
/// Acquisition of the job lock and the queue update (including the resource
/// release trigger) use a lock timeout of at most five seconds. On lock
/// contention and acknowledged rollback, the query error retains
/// [`PostgresLockNotAvailable`](crate::QueryErrorKind::PostgresLockNotAvailable)
/// and SQLSTATE `55P03`. A later call with the same identity checks the live
/// lease again.
pub async fn release_unstarted_job_claim(
    pool: &DbPool,
    identity: JobLeaseIdentity<'_>,
    reason: &str,
    retry_delay_ms: i32,
) -> Result<()> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| Error::ConnectionError(error.to_string()))?;

    if let Err(error) =
        release_unstarted_job_claim_tx(&mut tx, identity, reason, retry_delay_ms).await
    {
        return Err(rollback_release(tx, error).await);
    }

    tx.commit()
        .await
        .map_err(|error| Error::commit_unconfirmed("commit release unstarted job claim", error))?;

    Ok(())
}
