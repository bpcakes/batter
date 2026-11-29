mod candidate;
#[cfg(test)]
mod tests;

use std::future::Future;

use sqlx::types::Uuid;

use crate::{DbPool, DbTx, Error, Result};

use self::candidate::{
    LockedEligibleReplaySource, MAX_REPLAY_LOCK_CLASSIFICATION_ATTEMPTS,
    REPLAY_CANDIDATE_CLASS_LATERAL_SQL, ReplayCandidateClass, ReplayCandidateRow,
    decode_replay_candidate,
};
use super::errors::{
    compare_and_replay_retry_exhausted_error, invalid_candidate_classification_error,
    job_replay_idempotency_conflict_error, job_replay_missing_existing_error,
    validate_job_replay_request, workflow_requeue_not_supported_error,
};
use super::queue::advance::JOB_QUEUE_COLUMNS_SQL;
use super::queue::{ReplayedJobEnqueue, enqueue_replayed_job_tx};
use super::row_decode::parse_job_status;
use super::transaction_isolation::{
    ReadCommittedTx, begin_owned_read_committed_tx, ensure_read_committed_tx,
    finish_owned_transaction,
};
use super::types::{JobEnqueueDisposition, JobEnqueueOutcome, JobQueueRecord, JobScope};

/// An idempotent request to execute a successful direct job again as a fresh
/// logical job.
///
/// This operation does not mutate the source row. Replay creates a new job ID
/// and copies only the source payload and effective execution settings;
/// progress, checkpoint, output, terminal timestamps, workflow ownership, and
/// the original idempotency key are never copied.
#[derive(Debug, Clone)]
pub struct CompareAndReplaySucceededJob<'a> {
    pub scope: JobScope,
    pub source_job_id: Uuid,
    pub expected_run_number: i32,
    /// Stable identity for one replay action. Retrying the same action must use
    /// the same key; another intentional replay must use a different key.
    pub replay_request_key: &'a str,
    pub reason: &'a str,
}

/// Result of compare-and-replay.
#[derive(Debug, Clone)]
#[must_use = "callers must inspect whether the expected successful job was replayed"]
#[non_exhaustive]
pub enum CompareAndReplaySucceededJobOutcome {
    /// The replay exists. `replay.disposition` distinguishes a newly inserted
    /// replay from an idempotent retry that resolved to the existing replay.
    Replayed {
        source_job_id: Uuid,
        source_run_number: i32,
        replay: JobEnqueueOutcome,
    },
    /// The exactly scoped source exists but no longer matches the successful
    /// run observed by the caller.
    ExpectationMismatch { actual: Box<JobQueueRecord> },
    /// No source job exists in the exact requested scope.
    NotFound,
}

#[derive(sqlx::FromRow)]
struct ExistingReplayRow {
    replay_job_id: Uuid,
    replay_status: Option<String>,
    replay_run_number: Option<i32>,
    replay_reason: String,
}

async fn load_existing_replay_tx(
    tx: &mut DbTx<'_>,
    request: &CompareAndReplaySucceededJob<'_>,
) -> Result<Option<ExistingReplayRow>> {
    // Classify the key and conditionally lock a matching replay in one READ
    // COMMITTED snapshot. A reason conflict still returns the lineage row, but
    // the lateral branch stays empty so the replay job is not locked.
    sqlx::query_as::<_, ExistingReplayRow>(
        "SELECT
            jr.replay_job_id,
            replay.status::text AS replay_status,
            replay.run_number AS replay_run_number,
            jr.reason AS replay_reason
         FROM job_replays jr
         JOIN job_queue source ON source.id = jr.source_job_id
         LEFT JOIN LATERAL (
             SELECT replay.status, replay.run_number
             FROM job_queue replay
             WHERE replay.id = jr.replay_job_id
               AND jr.reason = $5
             FOR NO KEY UPDATE OF replay
         ) replay ON TRUE
         WHERE jr.source_job_id = $1
           AND jr.source_run_number = $2
           AND jr.replay_request_key = $3
           AND source.organization_id IS NOT DISTINCT FROM $4::uuid",
    )
    .bind(request.source_job_id)
    .bind(request.expected_run_number)
    .bind(request.replay_request_key)
    .bind(request.scope.organization_id())
    .bind(request.reason)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("load existing job replay", error))
}

fn existing_replay_outcome(
    request: &CompareAndReplaySucceededJob<'_>,
    existing: ExistingReplayRow,
) -> Result<CompareAndReplaySucceededJobOutcome> {
    let replay_status = existing
        .replay_status
        .ok_or_else(job_replay_missing_existing_error)?;
    let replay_run_number = existing
        .replay_run_number
        .ok_or_else(job_replay_missing_existing_error)?;
    Ok(CompareAndReplaySucceededJobOutcome::Replayed {
        source_job_id: request.source_job_id,
        source_run_number: request.expected_run_number,
        replay: JobEnqueueOutcome {
            job_id: existing.replay_job_id,
            status: parse_job_status(replay_status)?,
            run_number: replay_run_number,
            disposition: JobEnqueueDisposition::Existing,
        },
    })
}

async fn load_or_classify_existing_replay_tx(
    tx: &mut DbTx<'_>,
    request: &CompareAndReplaySucceededJob<'_>,
) -> Result<Option<CompareAndReplaySucceededJobOutcome>> {
    let Some(existing) = load_existing_replay_tx(tx, request).await? else {
        return Ok(None);
    };
    if existing.replay_reason != request.reason {
        return Err(job_replay_idempotency_conflict_error());
    }
    existing_replay_outcome(request, existing).map(Some)
}

async fn lock_eligible_replay_source_tx(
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
        ReplayCandidateClass::Eligible(eligible) => Ok(Some(
            LockedEligibleReplaySource::from_locked_eligible(eligible),
        )),
        ReplayCandidateClass::WorkflowManaged | ReplayCandidateClass::Mismatch { .. } => {
            Err(invalid_candidate_classification_error(
                "compare-and-replay lock query returned a non-eligible source row",
            ))
        }
    }
}

async fn load_replay_source_for_classification_tx(
    tx: &mut DbTx<'_>,
    request: &CompareAndReplaySucceededJob<'_>,
) -> Result<Option<ReplayCandidateClass>> {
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

    row.map(|row| decode_replay_candidate(row, request.expected_run_number))
        .transpose()
}

async fn lock_replay_source_tx<
    BeforeLockAttempt,
    BeforeLockAttemptFuture,
    AfterLockMiss,
    AfterLockMissFuture,
>(
    tx: &mut DbTx<'_>,
    request: &CompareAndReplaySucceededJob<'_>,
    mut before_lock_attempt: BeforeLockAttempt,
    mut after_lock_miss: AfterLockMiss,
) -> Result<std::result::Result<LockedEligibleReplaySource, CompareAndReplaySucceededJobOutcome>>
where
    BeforeLockAttempt: FnMut() -> BeforeLockAttemptFuture,
    BeforeLockAttemptFuture: Future<Output = Result<()>>,
    AfterLockMiss: FnMut() -> AfterLockMissFuture,
    AfterLockMissFuture: Future<Output = Result<()>>,
{
    for _ in 0..MAX_REPLAY_LOCK_CLASSIFICATION_ATTEMPTS {
        before_lock_attempt().await?;
        if let Some(source) = lock_eligible_replay_source_tx(tx, request).await? {
            return Ok(Ok(source));
        }

        after_lock_miss().await?;
        let Some(classification) = load_replay_source_for_classification_tx(tx, request).await?
        else {
            return Ok(Err(CompareAndReplaySucceededJobOutcome::NotFound));
        };
        match classification {
            ReplayCandidateClass::Eligible(_) => {
                // READ COMMITTED gives the locking retry a fresh snapshot. If
                // the source became eligible between statements, retry within
                // the bounded attempt limit.
                continue;
            }
            ReplayCandidateClass::WorkflowManaged => {
                return Err(workflow_requeue_not_supported_error());
            }
            ReplayCandidateClass::Mismatch { actual } => {
                return Ok(Err(
                    CompareAndReplaySucceededJobOutcome::ExpectationMismatch {
                        actual: Box::new(actual),
                    },
                ));
            }
        }
    }

    Err(compare_and_replay_retry_exhausted_error())
}

/// Creates a fresh direct job from an exactly scoped successful source.
///
/// The caller transaction must use `READ COMMITTED`. This function neither
/// commits nor rolls back. Idempotent retries with the same source run,
/// `replay_request_key`, and reason return the existing replay job. Reusing a
/// replay key with a different reason returns
/// `job.replay_idempotency_conflict`.
pub async fn compare_and_replay_succeeded_job_tx(
    tx: &mut DbTx<'_>,
    request: CompareAndReplaySucceededJob<'_>,
) -> Result<CompareAndReplaySucceededJobOutcome> {
    validate_job_replay_request(request.replay_request_key, request.reason)?;
    let mut read_committed_tx = ensure_read_committed_tx(
        tx,
        "successful job compare-and-replay",
        "job.compare_and_replay_unsupported_isolation",
        "Successful job replay requires READ COMMITTED transaction isolation.",
    )
    .await?;

    compare_and_replay_succeeded_job_read_committed_tx(&mut read_committed_tx, request).await
}

async fn compare_and_replay_succeeded_job_read_committed_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    request: CompareAndReplaySucceededJob<'_>,
) -> Result<CompareAndReplaySucceededJobOutcome> {
    compare_and_replay_succeeded_job_read_committed_tx_inner(
        tx,
        request,
        || std::future::ready(Ok::<(), Error>(())),
        || std::future::ready(Ok::<(), Error>(())),
    )
    .await
}

async fn compare_and_replay_succeeded_job_read_committed_tx_inner<
    BeforeLockAttempt,
    BeforeLockAttemptFuture,
    AfterLockMiss,
    AfterLockMissFuture,
>(
    tx: &mut ReadCommittedTx<'_, '_>,
    request: CompareAndReplaySucceededJob<'_>,
    before_lock_attempt: BeforeLockAttempt,
    after_lock_miss: AfterLockMiss,
) -> Result<CompareAndReplaySucceededJobOutcome>
where
    BeforeLockAttempt: FnMut() -> BeforeLockAttemptFuture,
    BeforeLockAttemptFuture: Future<Output = Result<()>>,
    AfterLockMiss: FnMut() -> AfterLockMissFuture,
    AfterLockMissFuture: Future<Output = Result<()>>,
{
    let tx = tx.as_tx();
    if let Some(existing) = load_or_classify_existing_replay_tx(tx, &request).await? {
        return Ok(existing);
    }

    let source =
        match lock_replay_source_tx(tx, &request, before_lock_attempt, after_lock_miss).await? {
            Ok(source) => source,
            Err(outcome) => return Ok(outcome),
        };

    // A concurrent replay with the same request key may have committed while
    // this transaction waited for the source lock.
    if let Some(existing) = load_or_classify_existing_replay_tx(tx, &request).await? {
        return Ok(existing);
    }

    let source_job = source.job();
    let inserted = enqueue_replayed_job_tx(
        tx,
        &ReplayedJobEnqueue {
            job_type: source_job.job_type.as_borrowed(),
            organization_id: source_job.organization_id,
            payload: &source_job.payload,
            priority: source_job.priority,
            max_attempts: source_job.max_attempts,
            timeout_seconds: source_job.timeout_seconds,
            execution_resource_key: source.execution_resource_key(),
            replayed_from_job_id: source_job.id,
            replayed_from_run_number: source_job.run_number,
            replay_request_key: request.replay_request_key,
            reason: request.reason,
        },
    )
    .await?;

    sqlx::query(
        "INSERT INTO job_replays (
            source_job_id,
            source_run_number,
            replay_request_key,
            replay_job_id,
            reason
         )
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(source_job.id)
    .bind(source_job.run_number)
    .bind(request.replay_request_key)
    .bind(inserted.job_id)
    .bind(request.reason)
    .execute(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("record successful job replay", error))?;

    Ok(CompareAndReplaySucceededJobOutcome::Replayed {
        source_job_id: source_job.id,
        source_run_number: source_job.run_number,
        replay: inserted.into_outcome(),
    })
}

/// Pool-owning convenience wrapper for [`compare_and_replay_succeeded_job_tx`].
///
/// Request identity is validated before this function acquires a connection or
/// begins a transaction. The caller-owned transaction API independently runs
/// the same validator so neither entry point can bypass the contract.
pub async fn compare_and_replay_succeeded_job(
    pool: &DbPool,
    request: CompareAndReplaySucceededJob<'_>,
) -> Result<CompareAndReplaySucceededJobOutcome> {
    const OPERATION: &str = "successful job replay";
    const COMMIT_OPERATION: &str = "commit successful job replay transaction";

    validate_job_replay_request(request.replay_request_key, request.reason)?;
    let mut tx = begin_owned_read_committed_tx(pool, OPERATION).await?;
    let result = {
        let mut read_committed_tx = tx.as_read_committed_tx();
        compare_and_replay_succeeded_job_read_committed_tx(&mut read_committed_tx, request).await
    };
    finish_owned_transaction(tx, OPERATION, COMMIT_OPERATION, result).await
}
