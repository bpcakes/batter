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

enum UnstartedClaimReleaseDecision {
    Release,
    OwnerMismatch,
    NotApplicable,
}

async fn lock_and_classify_unstarted_claim_tx(
    tx: &mut DbTx<'_>,
    identity: UnstartedClaimIdentity<'_>,
) -> Result<UnstartedClaimReleaseDecision> {
    // Lock the job row before any mutation and apply the same canonical lease
    // and attempt classification used by the reaper so malformed lease rows,
    // missing attempt rows, and prestart attempts carrying a legacy running
    // event fail with a typed JobLeaseDecodeError before erasing evidence.
    let row = sqlx::query!(
        "SELECT
            jq.status::text AS \"status!\",
            jq.attempt,
            jq.claim_generation,
            jq.next_run_at AS \"next_run_at: RawPgTimestamp\",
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
         WHERE jq.id = $1
           AND jq.run_number = $2
         FOR NO KEY UPDATE OF jq",
        identity.job_id,
        identity.run_number,
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("lock unstarted job claim for release", error)
    })?;

    let Some(row) = row else {
        return Ok(UnstartedClaimReleaseDecision::NotApplicable);
    };

    let lease = JobLeaseStateRow {
        status: row.status,
        attempt: row.attempt,
        next_run_at: row.next_run_at,
        lease_expires_at: row.lease_expires_at,
        last_heartbeat_at: row.last_heartbeat_at,
        worker_id: row.worker_id,
        started_at: row.started_at,
        finished_at: row.finished_at,
    }
    .into_state()?;

    let JobLeaseState::Leased {
        owner,
        heartbeat,
        attempt,
        ..
    } = lease
    else {
        return Ok(UnstartedClaimReleaseDecision::NotApplicable);
    };

    if owner.as_str() != identity.worker_id {
        return Ok(UnstartedClaimReleaseDecision::OwnerMismatch);
    }
    if attempt.get() != identity.attempt || row.claim_generation != identity.claim_generation {
        return Ok(UnstartedClaimReleaseDecision::NotApplicable);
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
        AttemptExecution::PrestartUnstarted => Ok(UnstartedClaimReleaseDecision::Release),
        AttemptExecution::UnstartedOrNonRunning
        | AttemptExecution::StartedWithoutRenewalHeartbeat { .. }
        | AttemptExecution::StartedWithRenewalHeartbeat { .. } => {
            Ok(UnstartedClaimReleaseDecision::NotApplicable)
        }
    }
}

async fn release_unstarted_job_queue_row_tx(
    tx: &mut DbTx<'_>,
    identity: UnstartedClaimIdentity<'_>,
    retry_delay_ms: i32,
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
    let updated = release_unstarted_job_queue_row_tx(tx, identity, retry_delay_ms).await?;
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
    let decision = lock_and_classify_unstarted_claim_tx(tx, identity).await?;
    restore_job_row_lock_timeout_tx(
        tx,
        &previous_lock_timeout,
        "restore unstarted job claim release row-lock timeout",
    )
    .await?;

    match decision {
        UnstartedClaimReleaseDecision::Release => {}
        UnstartedClaimReleaseDecision::OwnerMismatch => {
            return Err(lease_owner_mismatch_error());
        }
        UnstartedClaimReleaseDecision::NotApplicable => {
            return Err(unstarted_claim_release_not_applicable_error());
        }
    }

    let updated = release_unstarted_job_queue_row_tx(tx, identity, retry_delay_ms).await?;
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
