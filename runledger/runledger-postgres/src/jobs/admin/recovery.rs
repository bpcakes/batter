use std::future::Future;

use runledger_core::jobs::{JobStatus, WorkflowStepStatus};
use sqlx::types::Uuid;

use crate::{DbPool, DbTx, Error, JobLeaseDecodeError, QueryError, QueryErrorKind, Result};

use super::super::errors::{
    compare_and_requeue_retry_exhausted_error, invalid_job_state_error, job_not_found_error,
    workflow_requeue_not_supported_error,
};
use super::super::queue::advance::{AdvanceJobToNextRun, advance_locked_job_to_next_run_tx};
use super::super::queue::events::{
    RequeuedEventPayload, RequeuedJobEvent, insert_requeued_event_tx,
};
use super::super::rows::{JobLeaseStateRow, JobQueueRow, RawPgTimestamp};
use super::super::transaction_isolation::{
    ReadCommittedTx, begin_owned_read_committed_tx, ensure_read_committed_tx,
    finish_owned_transaction,
};
use super::super::types::{
    CanceledJobLease, CompareAndRequeueJob, CompareAndRequeueJobOutcome, JobCancellationScope,
    JobLeaseState, JobPriorAttempt, JobQueueRecord,
};
use super::super::workflows::on_terminal;
use super::requeue_candidate::{
    LockedEligibleRequeueCandidate, MAX_REQUEUE_LOCK_CLASSIFICATION_ATTEMPTS,
    UnlockedRequeueClassification, classify_unlocked_requeue_candidate_tx,
    lock_compare_and_requeue_candidate_tx,
};

async fn rollback_cancellation(tx: DbTx<'_>, operation: Error) -> Error {
    match tx.rollback().await {
        Ok(()) => operation,
        Err(rollback) => Error::RollbackFailure(Box::new(crate::RollbackFailure {
            operation,
            rollback,
        })),
    }
}

async fn classify_missing_job_cancellation(
    tx: &mut DbTx<'_>,
    scope: JobCancellationScope,
    job_id: Uuid,
) -> Result<Error> {
    let (is_admin, organization_id) = cancellation_scope_predicate(scope);
    let exists = sqlx::query_scalar!(
        "SELECT EXISTS (
            SELECT 1
            FROM job_queue
            WHERE id = $1
              AND ($2 OR organization_id IS NOT DISTINCT FROM $3)
         ) AS \"exists!\"",
        job_id,
        is_admin,
        organization_id,
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("classify missing job cancellation", error)
    })?;
    Ok(if !exists {
        job_not_found_error()
    } else {
        invalid_job_state_error()
    })
}

const fn cancellation_scope_predicate(scope: JobCancellationScope) -> (bool, Option<Uuid>) {
    match scope {
        JobCancellationScope::Global => (false, None),
        JobCancellationScope::Organization(organization_id) => (false, Some(organization_id)),
        JobCancellationScope::Admin => (true, None),
    }
}

/// Cancels a pending or leased job within an explicit authorization scope.
/// Owns a READ COMMITTED transaction independently of the session default.
/// A begin failure retains its SQLx source under the fixed internal
/// [`QueryErrorKind::TransactionBeginFailed`] classification, never a statement-level
/// business/validation code. A failed operation is rolled back explicitly; if rollback
/// also fails, [`crate::Error::RollbackFailure`] retains both causes. A commit error is
/// the separate [`crate::Error::CommitUnconfirmed`] outcome: it does not prove that
/// cancellation failed, that it rolled back, or that replay is safe.
pub async fn cancel_job_with_scope(
    pool: &DbPool,
    scope: JobCancellationScope,
    job_id: Uuid,
    reason: Option<&str>,
) -> Result<JobQueueRecord> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await
        .map_err(|error| {
            Error::QueryError(QueryError::from_sqlx_with_kind(
                QueryErrorKind::TransactionBeginFailed,
                "begin job cancellation",
                error,
            ))
        })?;
    let record = match cancel_job_with_scope_tx(&mut tx, scope, job_id, reason).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            let error = classify_missing_job_cancellation(&mut tx, scope, job_id)
                .await
                .unwrap_or_else(|error| error);
            return Err(rollback_cancellation(tx, error).await);
        }
        Err(error) => return Err(rollback_cancellation(tx, error).await),
    };

    tx.commit()
        .await
        .map_err(|error| Error::commit_unconfirmed("commit job cancellation", error))?;

    Ok(record)
}

/// Cancels a pending or leased job using the legacy nullable scope.
///
/// `Some(organization_id)` matches that exact organization, while `None` is an
/// admin wildcard across global and organization-owned jobs.
pub async fn cancel_job(
    pool: &DbPool,
    organization_id: Option<Uuid>,
    job_id: Uuid,
    reason: Option<&str>,
) -> Result<JobQueueRecord> {
    let scope = match organization_id {
        Some(organization_id) => JobCancellationScope::Organization(organization_id),
        None => JobCancellationScope::Admin,
    };
    cancel_job_with_scope(pool, scope, job_id, reason).await
}

async fn lock_cancel_source_lease_tx(
    tx: &mut DbTx<'_>,
    scope: JobCancellationScope,
    job_id: Uuid,
) -> Result<Option<CanceledJobLease>> {
    let (is_admin, organization_id) = cancellation_scope_predicate(scope);
    // Lock and validate the pre-update lease row before cancellation clears
    // status, worker_id, and last_heartbeat_at so contradictory LEASED/PENDING
    // rows (such as a LEASED row missing lease_expires_at) cannot be erased
    // into a valid-looking CanceledJobLease::PendingAfterAttempt.
    let row = sqlx::query_as!(
        JobLeaseStateRow,
        "SELECT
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
         WHERE id = $1
           AND ($2 OR organization_id IS NOT DISTINCT FROM $3)
           AND status IN ('PENDING', 'LEASED')
         FOR NO KEY UPDATE",
        job_id,
        is_admin,
        organization_id,
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("lock job for cancellation", error))?;

    let Some(row) = row else {
        return Ok(None);
    };

    let expected_canceled_lease = match row.into_state()? {
        JobLeaseState::Pending {
            prior_attempt: None,
            ..
        } => CanceledJobLease::PendingUnstarted,
        JobLeaseState::Pending {
            prior_attempt: Some(prior_attempt),
            ..
        } => CanceledJobLease::PendingAfterAttempt(prior_attempt),
        JobLeaseState::Leased {
            expiry,
            started_at,
            attempt,
            ..
        } => {
            let prior_attempt = JobPriorAttempt::new(attempt.get(), started_at)
                .expect("validated JobAttemptNumber is positive");
            CanceledJobLease::Leased {
                prior_attempt,
                quiescence_until: expiry,
            }
        }
        other => {
            return Err(Error::QueryError(QueryError::from_lease_decode_error(
                JobLeaseDecodeError::UnexpectedStatus {
                    expected: JobStatus::Pending,
                    actual: other.status(),
                },
            )));
        }
    };

    Ok(Some(expected_canceled_lease))
}

pub(crate) async fn cancel_job_with_scope_tx(
    tx: &mut DbTx<'_>,
    scope: JobCancellationScope,
    job_id: Uuid,
    reason: Option<&str>,
) -> Result<Option<JobQueueRecord>> {
    let Some(expected_canceled_lease) = lock_cancel_source_lease_tx(tx, scope, job_id).await?
    else {
        return Ok(None);
    };
    let Some(record) = update_canceled_job_tx(tx, scope, job_id, reason).await? else {
        return Ok(None);
    };
    let JobLeaseState::Canceled { canceled_lease, .. } = record.lease else {
        return Err(Error::QueryError(QueryError::from_lease_decode_error(
            JobLeaseDecodeError::UnexpectedStatus {
                expected: JobStatus::Canceled,
                actual: record.status(),
            },
        )));
    };
    if canceled_lease != expected_canceled_lease {
        return Err(Error::QueryError(QueryError::from_classified(
            crate::QueryErrorCategory::Internal,
            "job.cancel_lease_transition_mismatch",
            "Job cancellation observed an unexpected lease state transition.",
            "post-update CANCELED lease provenance did not match locked source lease",
        )));
    }
    let attempt = canceled_lease.attempt();
    let quiescence_until = canceled_lease.quiescence_until();

    sqlx::query!(
        "UPDATE job_attempts
         SET finished_at = now()
         WHERE job_id = $1
           AND run_number = $2
           AND attempt = $3
           AND finished_at IS NULL",
        record.id,
        record.run_number,
        attempt,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("close canceled attempt", error))?;

    let event_attempt = (attempt > 0).then_some(attempt);
    sqlx::query!(
        "INSERT INTO job_events (
            job_id,
            run_number,
            attempt,
            event_type,
            payload
         )
         VALUES (
            $1,
            $2,
            $3,
            'CANCELED',
            jsonb_strip_nulls(jsonb_build_object(
                'reason', $4::text,
                'lease_quiesces_at', $5::timestamptz
            ))
         )",
        record.id,
        record.run_number,
        event_attempt,
        record.status_reason.as_deref(),
        quiescence_until,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("insert canceled event", error))?;

    on_terminal(
        tx,
        record.id,
        WorkflowStepStatus::Canceled,
        record.status_reason.as_deref(),
        None,
        None,
        None,
    )
    .await?;

    Ok(Some(record))
}

async fn update_canceled_job_tx(
    tx: &mut DbTx<'_>,
    scope: JobCancellationScope,
    job_id: Uuid,
    reason: Option<&str>,
) -> Result<Option<JobQueueRecord>> {
    let (is_admin, organization_id) = cancellation_scope_predicate(scope);
    // Preserve a live lease's original expiry as a cancellation-quiescence
    // marker. Status fencing rejects every subsequent worker write immediately,
    // while compare-and-requeue waits until this marker has passed before it
    // can start a new run. Pending jobs already have a NULL marker.
    let row = sqlx::query_as!(
        JobQueueRow,
        "UPDATE job_queue
         SET status = 'CANCELED',
             last_heartbeat_at = NULL,
             worker_id = NULL,
             finished_at = now(),
             output = NULL,
             status_reason = COALESCE($4, 'CANCELED'),
             updated_at = now()
         WHERE id = $1
           AND ($2 OR organization_id IS NOT DISTINCT FROM $3)
           AND status IN ('PENDING', 'LEASED')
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
            updated_at",
        job_id,
        is_admin,
        organization_id,
        reason,
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("cancel job", error))?;

    row.map(JobQueueRow::into_record).transpose()
}

async fn update_compare_and_requeue_candidate_tx(
    tx: &mut DbTx<'_>,
    locked: &LockedEligibleRequeueCandidate,
    request: &CompareAndRequeueJob<'_>,
) -> Result<JobQueueRecord> {
    advance_locked_job_to_next_run_tx(
        tx,
        &AdvanceJobToNextRun {
            job_id: locked.job_id(),
            preserve_missing_resume_state: request.state_policy.preserves_progress_and_checkpoint(),
            progress_done: None,
            progress_total: None,
            checkpoint: None,
            next_run_at: None,
            status_reason: Some(request.reason),
        },
        "compare and requeue job",
    )
    .await
}

/// Atomically requeues an exactly observed canceled or dead-lettered job in an
/// internally owned `READ COMMITTED` transaction.
///
/// Prefer this convenience API when recovery does not need to compose with
/// other database changes. Use [`compare_and_requeue_job_tx`] when the mutation
/// must be part of a caller-owned transaction.
///
/// Every normal [`CompareAndRequeueJobOutcome`] is committed before it is
/// returned. Database errors are rolled back before returning to the caller.
pub async fn compare_and_requeue_job(
    pool: &DbPool,
    request: CompareAndRequeueJob<'_>,
) -> Result<CompareAndRequeueJobOutcome> {
    const OPERATION: &str = "compare-and-requeue";
    const COMMIT_OPERATION: &str = "commit compare-and-requeue transaction";

    let mut tx = begin_owned_read_committed_tx(pool, OPERATION).await?;
    let result = {
        let mut read_committed_tx = tx.as_read_committed_tx();
        compare_and_requeue_job_read_committed_tx(&mut read_committed_tx, request).await
    };
    finish_owned_transaction(tx, OPERATION, COMMIT_OPERATION, result).await
}

/// Atomically requeues an exactly scoped canceled or dead-lettered job only if
/// its terminal status and run number still match the caller's observation.
/// `state_policy` explicitly controls whether committed progress/checkpoint
/// state is carried into the new run or cleared.
///
/// The caller transaction must use `READ COMMITTED`. A mismatch against a live
/// row is read without taking a row lock. If cancellation fenced a leased
/// handler whose original lease window is still active, this returns
/// [`CompareAndRequeueJobOutcome::CancellationNotQuiesced`] instead of starting
/// an overlapping run.
///
/// The caller owns `tx`; this function neither commits nor rolls it back.
/// Missing rows, stale expectations, active cancellation fences, and workflow
/// rejections do not leave the job row locked in the caller transaction.
pub async fn compare_and_requeue_job_tx(
    tx: &mut DbTx<'_>,
    request: CompareAndRequeueJob<'_>,
) -> Result<CompareAndRequeueJobOutcome> {
    let mut read_committed_tx = ensure_read_committed_tx(
        tx,
        "job compare-and-requeue",
        "job.compare_and_requeue_unsupported_isolation",
        "Job compare-and-requeue requires READ COMMITTED transaction isolation.",
    )
    .await?;

    compare_and_requeue_job_read_committed_tx(&mut read_committed_tx, request).await
}

async fn compare_and_requeue_job_read_committed_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    request: CompareAndRequeueJob<'_>,
) -> Result<CompareAndRequeueJobOutcome> {
    compare_and_requeue_job_read_committed_tx_inner(
        tx,
        request,
        || std::future::ready(Ok::<(), Error>(())),
        || std::future::ready(Ok::<(), Error>(())),
    )
    .await
}

async fn compare_and_requeue_job_read_committed_tx_inner<
    BeforeLockAttempt,
    BeforeLockAttemptFuture,
    AfterLockMiss,
    AfterLockMissFuture,
>(
    tx: &mut ReadCommittedTx<'_, '_>,
    request: CompareAndRequeueJob<'_>,
    mut before_lock_attempt: BeforeLockAttempt,
    mut after_lock_miss: AfterLockMiss,
) -> Result<CompareAndRequeueJobOutcome>
where
    BeforeLockAttempt: FnMut() -> BeforeLockAttemptFuture,
    BeforeLockAttemptFuture: Future<Output = Result<()>>,
    AfterLockMiss: FnMut() -> AfterLockMissFuture,
    AfterLockMissFuture: Future<Output = Result<()>>,
{
    let tx = tx.as_tx();
    let locked = {
        let mut locked = None;
        for _ in 0..MAX_REQUEUE_LOCK_CLASSIFICATION_ATTEMPTS {
            before_lock_attempt().await?;
            if let Some(candidate) = lock_compare_and_requeue_candidate_tx(tx, &request).await? {
                locked = Some(candidate);
                break;
            }

            after_lock_miss().await?;
            let Some(classification) = classify_unlocked_requeue_candidate_tx(tx, &request).await?
            else {
                return Ok(CompareAndRequeueJobOutcome::NotFound);
            };
            match classification {
                UnlockedRequeueClassification::BecameEligible => {
                    // READ COMMITTED gives each statement a fresh snapshot. The
                    // row became eligible after the locking read missed it, so
                    // retry within the bounded attempt limit.
                    continue;
                }
                UnlockedRequeueClassification::WorkflowManaged => {
                    return Err(workflow_requeue_not_supported_error());
                }
                UnlockedRequeueClassification::NotQuiesced {
                    actual,
                    retry_after,
                } => {
                    return Ok(CompareAndRequeueJobOutcome::CancellationNotQuiesced {
                        actual: Box::new(actual),
                        retry_after,
                    });
                }
                UnlockedRequeueClassification::Mismatch { actual } => {
                    return Ok(CompareAndRequeueJobOutcome::ExpectationMismatch {
                        actual: Box::new(actual),
                    });
                }
            }
        }
        locked.ok_or_else(compare_and_requeue_retry_exhausted_error)?
    };
    let after = update_compare_and_requeue_candidate_tx(tx, &locked, &request).await?;
    let before = locked.into_job();

    let attempt = before.attempt();
    let event_attempt = (attempt > 0).then_some(attempt);
    let event_id = insert_requeued_event_tx(
        tx,
        RequeuedJobEvent {
            job_id: before.id,
            completed_run_number: before.run_number,
            attempt: event_attempt,
            stage: None,
            progress_done: None,
            progress_total: None,
            payload: RequeuedEventPayload::CompareAndRequeue {
                reason: request.reason,
                state_policy: request.state_policy,
            },
        },
        "insert compare-and-requeue event",
    )
    .await?;

    Ok(CompareAndRequeueJobOutcome::Requeued {
        before: Box::new(before),
        after: Box::new(after),
        event_id,
    })
}

#[cfg(test)]
mod tests;
