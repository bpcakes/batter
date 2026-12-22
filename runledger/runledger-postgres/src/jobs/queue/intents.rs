use chrono::{DateTime, Utc};
use runledger_core::jobs::JobType;
use sqlx::types::Uuid;

use super::super::errors::validate_page_limit;
use super::super::rows::JobEnqueueIntentOutcomeRow;
use super::super::stored_json::validate_json;
use super::super::transaction_isolation::{
    ReadCommittedExecutor, ReadCommittedTx, begin_owned_read_committed_tx,
    ensure_read_committed_executor, finish_owned_transaction,
};
use super::super::transaction_settings::{
    PostgresTimeout, cap_local_lock_timeout_tx, cap_local_statement_timeout_tx,
    set_local_lock_timeout_tx, set_local_statement_timeout_tx,
};
use super::super::types::{
    JobEnqueue, JobEnqueueIntent, JobEnqueueIntentDisposition, JobEnqueueIntentOutcome,
    JobEnqueueIntentOutcomeState, JobEnqueueIntentStatus,
};
use super::enqueue::{JOB_ENQUEUE_REQUEST_VERSION, PreparedKeyedEnqueue};
use crate::{DbPool, DbTx, Error, PgTransactionalExecutor, QueryError, QueryErrorCategory, Result};

mod promotion;
mod read;

pub use promotion::promote_job_enqueue_intents_for_types;
pub use read::{
    get_job_enqueue_intent_metrics, get_job_enqueue_intent_metrics_with_scope,
    list_job_enqueue_intents, list_job_enqueue_intents_with_scope,
};

const RECORD_OPERATION: &str = "record job enqueue intent";
const RECORD_COMMIT_OPERATION: &str = "commit record job enqueue intent transaction";
// The two-int advisory key space is distinct from the bigint key space used by
// workflow release locks. Advisory locks remain database-global, so a rare key
// collision with embedding-application locks only over-serializes work.
const RUNLEDGER_ADVISORY_LOCK_NAMESPACE: i32 = 0x7275_6e6c;
const JOB_ENQUEUE_INTENT_RETENTION_LOCK: i32 = 0x696e_7465;
const JOB_ENQUEUE_INTENT_PROMOTION_LOCK_TIMEOUT: PostgresTimeout = PostgresTimeout::from_secs(5);
const JOB_ENQUEUE_INTENT_PROMOTION_TRANSACTION_TIMEOUT: PostgresTimeout =
    PostgresTimeout::from_secs(25);
const JOB_ENQUEUE_INTENT_RETENTION_FENCE_LOCK_TIMEOUT: PostgresTimeout =
    PostgresTimeout::from_secs(30);
const JOB_ENQUEUE_INTENT_RETENTION_LOCK_TIMEOUT: PostgresTimeout = PostgresTimeout::from_secs(5);
const JOB_ENQUEUE_INTENT_RETENTION_STATEMENT_TIMEOUT: PostgresTimeout =
    PostgresTimeout::from_secs(35);
// These ordering constraints are the liveness contract between the shared and
// exclusive sides of the fence. Keep them compile-time checked when tuning.
const _: () = assert!(
    JOB_ENQUEUE_INTENT_PROMOTION_TRANSACTION_TIMEOUT.milliseconds()
        > JOB_ENQUEUE_INTENT_PROMOTION_LOCK_TIMEOUT.milliseconds()
);
const _: () = assert!(
    JOB_ENQUEUE_INTENT_RETENTION_FENCE_LOCK_TIMEOUT.milliseconds()
        > JOB_ENQUEUE_INTENT_PROMOTION_TRANSACTION_TIMEOUT.milliseconds()
);
const _: () = assert!(
    JOB_ENQUEUE_INTENT_RETENTION_STATEMENT_TIMEOUT.milliseconds()
        > JOB_ENQUEUE_INTENT_RETENTION_FENCE_LOCK_TIMEOUT.milliseconds()
);
const JOB_ENQUEUE_INTENT_RETENTION_BATCH_LIMIT_MAX: usize = 1_000;

struct PreparedIntent<'a> {
    enqueue: &'a JobEnqueue<'a>,
    execution_resource_key: Option<&'a str>,
    keyed: PreparedKeyedEnqueue<'a>,
}

/// Records an intent under `READ COMMITTED` before the caller locks any queue rows.
/// Duplicate keys can wait for a concurrent recorder. The intent stays protected from deletion
/// through commit, though promotion can change the returned status before then.
pub async fn record_job_enqueue_intent_tx(
    tx: &mut DbTx<'_>,
    intent: &JobEnqueueIntent<'_>,
) -> Result<JobEnqueueIntentOutcome> {
    record_job_enqueue_intent_in_transaction(tx, intent).await
}

pub(crate) async fn record_job_enqueue_intent_in_transaction<
    T: PgTransactionalExecutor + ?Sized,
>(
    tx: &mut T,
    intent: &JobEnqueueIntent<'_>,
) -> Result<JobEnqueueIntentOutcome> {
    let prepared = prepare_intent(intent)?;
    let mut tx = ensure_read_committed_executor(
        tx,
        RECORD_OPERATION,
        "job.intent_idempotency_unsupported_isolation",
        "Job enqueue intent recording requires READ COMMITTED transaction isolation.",
    )
    .await?;
    record_job_enqueue_intent_read_committed_tx(&mut tx, &prepared).await
}

/// Records an intent in an owned transaction. Promotion may change its status after return.
pub async fn record_job_enqueue_intent(
    pool: &DbPool,
    intent: &JobEnqueueIntent<'_>,
) -> Result<JobEnqueueIntentOutcome> {
    let prepared = prepare_intent(intent)?;
    let mut tx = begin_owned_read_committed_tx(pool, RECORD_OPERATION).await?;
    let operation_result = {
        let mut read_committed_tx = tx.as_read_committed_tx();
        record_job_enqueue_intent_read_committed_tx(&mut read_committed_tx, &prepared).await
    };
    finish_owned_transaction(
        tx,
        RECORD_OPERATION,
        RECORD_COMMIT_OPERATION,
        operation_result,
    )
    .await
}

async fn record_job_enqueue_intent_read_committed_tx<T: PgTransactionalExecutor + ?Sized>(
    tx: &mut ReadCommittedExecutor<'_, T>,
    prepared: &PreparedIntent<'_>,
) -> Result<JobEnqueueIntentOutcome> {
    let enqueue = prepared.enqueue;
    for resolution_attempt in 0..2 {
        if let Some(row) = insert_intent_if_absent(tx, prepared).await? {
            return intent_outcome(&row, JobEnqueueIntentDisposition::Inserted);
        }

        match load_conflicting_intent_outcome(tx, prepared, resolution_attempt).await? {
            Some(outcome) => return Ok(outcome),
            None => continue,
        }
    }

    Err(intent_conflict_missing_existing_error(
        enqueue.job_type.as_str(),
    ))
}

async fn insert_intent_if_absent<T: PgTransactionalExecutor + ?Sized>(
    tx: &mut ReadCommittedExecutor<'_, T>,
    prepared: &PreparedIntent<'_>,
) -> Result<Option<JobEnqueueIntentOutcomeRow>> {
    let result = match prepared.enqueue.organization_id {
        Some(id) => insert_org_scoped_intent(tx, prepared, id).await,
        None => insert_unscoped_intent(tx, prepared).await,
    };
    result.map_err(|error| Error::from_query_sqlx_with_context(RECORD_OPERATION, error))
}

macro_rules! intent_insert {
    ($name:ident, $values_and_index:literal $(, $organization_id:ident)? $(,)?) => {
        async fn $name<T: PgTransactionalExecutor + ?Sized>(
            tx: &mut ReadCommittedExecutor<'_, T>,
            prepared: &PreparedIntent<'_>,
            $($organization_id: Uuid,)?
        ) -> sqlx::Result<Option<JobEnqueueIntentOutcomeRow>> {
            let enqueue = prepared.enqueue;
            sqlx::query_as!(
                JobEnqueueIntentOutcomeRow,
                "INSERT INTO job_enqueue_intents (
                job_type,
                organization_id,
                payload,
                priority,
                max_attempts,
                timeout_seconds,
                next_run_at,
                idempotency_key,
                stage,
                enqueue_request_version,
                enqueue_request,
                execution_resource_key
             )
             VALUES " + $values_and_index + "
             DO NOTHING
             RETURNING
                id,
                status,
                promoted_job_id,
                TRUE AS \"enqueue_request_matches!\"",
                enqueue.job_type as _,
                $($organization_id,)?
                enqueue.payload,
                enqueue.priority,
                enqueue.max_attempts,
                enqueue.timeout_seconds,
                enqueue.next_run_at,
                prepared.keyed.idempotency_key,
                enqueue.stage_db_value(),
                JOB_ENQUEUE_REQUEST_VERSION,
                &prepared.keyed.enqueue_request,
                prepared.execution_resource_key,
            )
            .fetch_optional(tx.as_tx().executor())
            .await
        }
    };
}

intent_insert!(
    insert_org_scoped_intent,
    "($1, $2, $3::jsonb, $4, $5, $6, $7, $8, $9, $10, $11::jsonb, $12)
             ON CONFLICT (job_type, organization_id, idempotency_key)
             WHERE organization_id IS NOT NULL",
    organization_id,
);

intent_insert!(
    insert_unscoped_intent,
    "($1, NULL, $2::jsonb, $3, $4, $5, $6, $7, $8, $9, $10::jsonb, $11)
             ON CONFLICT (job_type, idempotency_key)
             WHERE organization_id IS NULL",
);

async fn load_conflicting_intent_outcome<T: PgTransactionalExecutor + ?Sized>(
    tx: &mut ReadCommittedExecutor<'_, T>,
    prepared: &PreparedIntent<'_>,
    resolution_attempt: i32,
) -> Result<Option<JobEnqueueIntentOutcome>> {
    let enqueue = prepared.enqueue;
    let existing = load_existing_intent_with_key_share(tx, prepared).await?;
    let Some(existing) = existing else {
        if resolution_attempt == 0 {
            return Ok(None);
        }
        return Err(intent_conflict_missing_existing_error(
            enqueue.job_type.as_str(),
        ));
    };

    if !existing.enqueue_request_matches {
        return Err(intent_idempotency_conflict_error(enqueue.job_type.as_str()));
    }

    intent_outcome(&existing, JobEnqueueIntentDisposition::Existing).map(Some)
}

async fn load_existing_intent_with_key_share<T: PgTransactionalExecutor + ?Sized>(
    tx: &mut ReadCommittedExecutor<'_, T>,
    prepared: &PreparedIntent<'_>,
) -> Result<Option<JobEnqueueIntentOutcomeRow>> {
    let result = super::super::scoped_read::keyed_lookup!(
        JobEnqueueIntentOutcomeRow,
        tx.as_tx().executor(),
        prepared.enqueue,
        &prepared.keyed,
        "SELECT
                id,
                status,
                promoted_job_id,
                enqueue_request",
        r#"AS "enqueue_request_matches!"
             FROM job_enqueue_intents"#,
        "KEY SHARE",
    );
    result.map_err(|error| {
        Error::from_query_sqlx_with_context("load existing job enqueue intent", error)
    })
}

/// Deletes a bounded batch of promoted intents older than the caller's cutoff.
/// For atomic removal of links and jobs, use [`delete_promoted_job_enqueue_intents_for_jobs_tx`].
pub async fn delete_promoted_job_enqueue_intents_before(
    pool: &DbPool,
    cutoff: DateTime<Utc>,
    limit: i64,
) -> Result<u64> {
    validate_page_limit(limit)?;
    let result = sqlx::query!(
        "WITH selected AS (
            SELECT id
            FROM job_enqueue_intents
            WHERE status = 'PROMOTED'
              AND promoted_at < $1
            ORDER BY promoted_at, id
            LIMIT $2
            FOR UPDATE SKIP LOCKED
         )
         DELETE FROM job_enqueue_intents intent
         USING selected
         WHERE intent.id = selected.id",
        cutoff,
        limit,
    )
    .execute(pool)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("delete promoted job enqueue intents", error)
    })?;
    Ok(result.rows_affected())
}

/// As the first lock-taking call in a `READ COMMITTED` transaction, remove promoted links for
/// up to 1,000 exact job IDs and lock the jobs in UUID order. Delete those jobs and commit
/// promptly to release the promotion fence. Roll back the whole transaction on timeout or deadlock.
pub async fn delete_promoted_job_enqueue_intents_for_jobs_tx(
    tx: &mut DbTx<'_>,
    job_ids: &[Uuid],
) -> Result<u64> {
    if job_ids.is_empty() {
        return Ok(0);
    }
    validate_job_enqueue_intent_retention_batch_size(job_ids.len())?;
    let mut tx = ensure_read_committed_executor(
        tx,
        "job enqueue intent retention",
        "job.intent_retention_unsupported_isolation",
        "Job enqueue intent retention requires READ COMMITTED transaction isolation.",
    )
    .await?;
    delete_promoted_job_enqueue_intents_in_retention_critical_section_tx(&mut tx, job_ids).await
}

async fn delete_promoted_job_enqueue_intents_in_retention_critical_section_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    job_ids: &[Uuid],
) -> Result<u64> {
    let previous_statement_timeout = cap_local_statement_timeout_tx(
        tx.as_tx(),
        JOB_ENQUEUE_INTENT_RETENTION_STATEMENT_TIMEOUT,
        "cap statement timeout for job enqueue intent retention",
    )
    .await?;
    let previous_lock_timeout = IntentFence::Retention.acquire(tx.as_tx()).await?;
    // Once the exclusive fence is held, no promotion can extend this section.
    // Restore the shorter per-lock budget before touching intent or job rows.
    cap_local_lock_timeout_tx(
        tx.as_tx(),
        JOB_ENQUEUE_INTENT_RETENTION_LOCK_TIMEOUT,
        "cap lock timeout for job enqueue intent retention critical section",
    )
    .await?;

    let result = sqlx::query!(
        "DELETE FROM job_enqueue_intents
         WHERE status = 'PROMOTED'
           AND promoted_job_id = ANY($1::uuid[])",
        job_ids,
    )
    .execute(&mut **tx.as_tx())
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context(
            "delete promoted job enqueue intents for retained jobs",
            error,
        )
    })?;

    // Intent rows precede job rows in every critical section that can hold both.
    // Keeping that order here lets a duplicate recorder lock its promoted job
    // without cycling against retention.
    lock_retained_jobs_tx(tx.as_tx(), job_ids).await?;

    set_local_lock_timeout_tx(
        tx.as_tx(),
        &previous_lock_timeout,
        "restore lock timeout after job enqueue intent retention critical section",
    )
    .await?;
    set_local_statement_timeout_tx(
        tx.as_tx(),
        &previous_statement_timeout,
        "restore statement timeout after job enqueue intent retention",
    )
    .await?;

    Ok(result.rows_affected())
}

fn validate_job_enqueue_intent_retention_batch_size(batch_size: usize) -> Result<()> {
    if batch_size <= JOB_ENQUEUE_INTENT_RETENTION_BATCH_LIMIT_MAX {
        return Ok(());
    }

    Err(Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.intent_retention_batch_too_large",
        "Job enqueue intent retention batch must contain at most 1,000 job IDs.",
        format!(
            "job enqueue intent retention batch must contain at most \
             {JOB_ENQUEUE_INTENT_RETENTION_BATCH_LIMIT_MAX} job IDs, got {batch_size}"
        ),
    )))
}

async fn lock_retained_jobs_tx(tx: &mut DbTx<'_>, job_ids: &[Uuid]) -> Result<()> {
    sqlx::query(
        "SELECT id
         FROM job_queue
         WHERE id = ANY($1::uuid[])
         ORDER BY id
         FOR UPDATE",
    )
    .bind(job_ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context(
            "lock retained jobs before promoted intent cleanup",
            error,
        )
    })?;
    Ok(())
}

enum IntentFence {
    Promotion,
    Retention,
}

impl IntentFence {
    async fn acquire(self, tx: &mut DbTx<'_>) -> Result<String> {
        let (timeout, cap_context, sql, lock_context) = match self {
            Self::Promotion => (
                JOB_ENQUEUE_INTENT_PROMOTION_LOCK_TIMEOUT,
                "cap lock timeout for job enqueue intent promotion",
                "SELECT pg_advisory_xact_lock_shared($1, $2)
         /* runledger:lock_job_enqueue_intent_promotion */",
                "lock job enqueue intent promotion",
            ),
            Self::Retention => (
                JOB_ENQUEUE_INTENT_RETENTION_FENCE_LOCK_TIMEOUT,
                "cap lock timeout for job enqueue intent retention fence",
                "SELECT pg_advisory_xact_lock($1, $2)
         /* runledger:lock_job_enqueue_intent_retention */",
                "lock job enqueue intent retention",
            ),
        };
        let previous = cap_local_lock_timeout_tx(tx, timeout, cap_context).await?;
        sqlx::query(sql)
            .bind(RUNLEDGER_ADVISORY_LOCK_NAMESPACE)
            .bind(JOB_ENQUEUE_INTENT_RETENTION_LOCK)
            .execute(&mut **tx)
            .await
            .map_err(|error| Error::from_query_sqlx_with_context(lock_context, error))?;
        Ok(previous)
    }
}

fn prepare_intent<'a>(intent: &'a JobEnqueueIntent<'_>) -> Result<PreparedIntent<'a>> {
    let enqueue = intent.as_job_enqueue();
    JobType::try_new(enqueue.job_type.as_str()).map_err(|_| invalid_intent_job_type_error())?;
    let idempotency_key = enqueue
        .idempotency_key
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(intent_idempotency_key_error)?;
    if enqueue.max_attempts.is_some_and(|value| value <= 0) {
        return Err(invalid_intent_max_attempts_error());
    }
    if enqueue.timeout_seconds.is_some_and(|value| value <= 0) {
        return Err(invalid_intent_timeout_error());
    }
    validate_json(enqueue.payload)?;
    let execution_resource_key = intent.execution_resource_key();
    let keyed = PreparedKeyedEnqueue::new(enqueue, idempotency_key, execution_resource_key)?;
    Ok(PreparedIntent {
        enqueue,
        execution_resource_key,
        keyed,
    })
}

fn invalid_intent_job_type_error() -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.invalid_job_type",
        "Job type must not be blank.",
        "job enqueue intent job_type was blank",
    ))
}

fn intent_outcome(
    row: &JobEnqueueIntentOutcomeRow,
    disposition: JobEnqueueIntentDisposition,
) -> Result<JobEnqueueIntentOutcome> {
    let state = match (parse_intent_status(&row.status)?, row.promoted_job_id) {
        (JobEnqueueIntentStatus::Pending, None) => JobEnqueueIntentOutcomeState::Pending,
        (JobEnqueueIntentStatus::Promoted, Some(job_id)) => {
            JobEnqueueIntentOutcomeState::Promoted { job_id }
        }
        (JobEnqueueIntentStatus::Conflicted, None) => JobEnqueueIntentOutcomeState::Conflicted,
        _ => return Err(invalid_intent_row_error()),
    };

    Ok(JobEnqueueIntentOutcome {
        intent_id: row.id,
        state,
        disposition,
    })
}

fn parse_intent_status(status: &str) -> Result<JobEnqueueIntentStatus> {
    status.parse().map_err(|()| invalid_intent_row_error())
}

fn intent_idempotency_key_error() -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.intent_invalid_idempotency_key",
        "Job enqueue intent idempotency key must not be blank.",
        "job enqueue intent idempotency_key was missing or blank",
    ))
}

fn invalid_intent_max_attempts_error() -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.intent_invalid_max_attempts",
        "Job enqueue intent max attempts must be positive.",
        "job enqueue intent max_attempts was not positive",
    ))
}

fn invalid_intent_timeout_error() -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Validation,
        "job.intent_invalid_timeout",
        "Job enqueue intent timeout must be positive.",
        "job enqueue intent timeout_seconds was not positive",
    ))
}

fn intent_idempotency_conflict_error(job_type: &str) -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Conflict,
        "job.intent_idempotency_conflict",
        "Job enqueue intent retry conflicts with the existing idempotency key.",
        format!("job enqueue intent request differs for job_type={job_type}"),
    ))
}

fn intent_conflict_missing_existing_error(job_type: &str) -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Internal,
        "job.intent_idempotency_conflict_missing_existing",
        "Job enqueue intent retry could not be resolved.",
        format!(
            "job enqueue intent insert for job_type={job_type} conflicted but matching row was not found"
        ),
    ))
}

fn invalid_intent_row_error() -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Internal,
        "job.intent_invalid_persisted_row",
        "Job enqueue intent contains invalid persisted state.",
        "job enqueue intent persisted row could not be decoded",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_and_serializes_every_enqueue_intent_outcome_state() {
        let intent_id = Uuid::now_v7();
        let job_id = Uuid::now_v7();

        for (status, promoted_job_id, expected_state) in [
            ("PENDING", None, serde_json::json!({"state": "pending"})),
            (
                "PROMOTED",
                Some(job_id),
                serde_json::json!({"state": "promoted", "job_id": job_id}),
            ),
            (
                "CONFLICTED",
                None,
                serde_json::json!({"state": "conflicted"}),
            ),
        ] {
            let outcome = intent_outcome(
                &JobEnqueueIntentOutcomeRow {
                    id: intent_id,
                    status: status.into(),
                    promoted_job_id,
                    enqueue_request_matches: true,
                },
                JobEnqueueIntentDisposition::Existing,
            )
            .expect("decode valid intent outcome state");

            assert_eq!(
                serde_json::to_value(outcome.state).expect("serialize intent outcome state"),
                expected_state
            );
        }
    }

    #[test]
    fn rejects_impossible_enqueue_intent_outcome_rows() {
        let intent_id = Uuid::now_v7();
        let job_id = Uuid::now_v7();

        for (status, promoted_job_id) in [
            ("PENDING", Some(job_id)),
            ("PROMOTED", None),
            ("CONFLICTED", Some(job_id)),
            ("UNKNOWN", None),
        ] {
            let error = intent_outcome(
                &JobEnqueueIntentOutcomeRow {
                    id: intent_id,
                    status: status.into(),
                    promoted_job_id,
                    enqueue_request_matches: true,
                },
                JobEnqueueIntentDisposition::Existing,
            )
            .expect_err("impossible outcome row must be rejected");
            let Error::QueryError(error) = error else {
                panic!("expected query error");
            };
            assert_eq!(error.code(), "job.intent_invalid_persisted_row");
        }
    }
}
