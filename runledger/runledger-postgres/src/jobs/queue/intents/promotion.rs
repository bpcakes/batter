use runledger_core::jobs::JobType;
use serde_json::Value;
use sqlx::types::Uuid;

use super::{IntentFence, JOB_ENQUEUE_INTENT_PROMOTION_TRANSACTION_TIMEOUT};
use crate::error::SanitizedQueryErrorDiagnostics;
use crate::jobs::errors::validate_page_limit;
use crate::jobs::queue::enqueue::{
    IntentEnqueueResolution, JOB_ENQUEUE_REQUEST_VERSION, PreparedKeyedEnqueue,
    enqueue_job_from_intent_tx,
};
use crate::jobs::queue::job_type_strings;
use crate::jobs::row_decode::{parse_job_stage, parse_job_type_name};
use crate::jobs::rows::SupportedJobEnqueueIntentPromotionRow;
use crate::jobs::transaction_isolation::{
    ReadCommittedTx, begin_owned_read_committed_tx, finish_owned_transaction,
};
use crate::jobs::transaction_settings::cap_local_transaction_timeout_tx;
use crate::jobs::types::{JobEnqueue, JobEnqueueDisposition, JobEnqueueIntentPromotionReport};
use crate::{DbPool, Error, QueryError, QueryErrorCategory, Result};

const PROMOTE_OPERATION: &str = "promote job enqueue intents";
const PROMOTE_COMMIT_OPERATION: &str = "commit promote job enqueue intents transaction";
// A failed row assigns two subtransaction IDs (the row savepoint and the
// rollback's replacement subtransaction). Capping at 24 leaves 16 IDs of
// headroom below PostgreSQL's 64 cached-subtransaction threshold. The enqueue
// path must not add nested savepoints without revisiting this bound. Larger
// batches also retain more intent, definition, and existing-job locks until
// the outer transaction commits.
const PROMOTION_BATCH_LIMIT_MAX: i64 = 24;

enum IntentPromotionDisposition {
    Inserted,
    Existing,
    Conflicted,
    DefinitionBecameUnavailable,
    RetryDeferred,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IntentPromotionFailureAction {
    Conflict {
        code: &'static str,
        client_message: &'static str,
    },
    RetryDeferred {
        code: &'static str,
        client_message: &'static str,
    },
    Propagate,
}

impl JobEnqueueIntentPromotionReport {
    fn record(&mut self, disposition: IntentPromotionDisposition) {
        match disposition {
            IntentPromotionDisposition::Inserted => {
                self.inserted_jobs += 1;
                self.total_promoted += 1;
            }
            IntentPromotionDisposition::Existing => {
                self.existing_jobs += 1;
                self.total_promoted += 1;
            }
            IntentPromotionDisposition::Conflicted => self.conflicted += 1,
            IntentPromotionDisposition::DefinitionBecameUnavailable => {
                self.definition_became_unavailable += 1;
            }
            IntentPromotionDisposition::RetryDeferred => self.retry_deferred += 1,
        }
    }
}

/// Promotes up to 24 eligible intents for enabled, allowed types per pass (limit 1–1,000).
/// An idle pass takes no fence. Row failures can be deferred independently. Lock waits are capped
/// at 5 seconds and the transaction at 25 seconds, subject to stricter session timeouts.
pub async fn promote_job_enqueue_intents_for_types(
    pool: &DbPool,
    allowed_job_types: &[JobType<'_>],
    limit: i64,
) -> Result<JobEnqueueIntentPromotionReport> {
    validate_page_limit(limit)?;
    if allowed_job_types.is_empty() {
        return Ok(JobEnqueueIntentPromotionReport::default());
    }
    let limit = limit.min(PROMOTION_BATCH_LIMIT_MAX);

    let allowed_job_types = job_type_strings(allowed_job_types);
    if !has_eligible_job_enqueue_intents(pool, &allowed_job_types).await? {
        return Ok(JobEnqueueIntentPromotionReport::default());
    }

    let mut tx = begin_owned_read_committed_tx(pool, PROMOTE_OPERATION).await?;
    let operation_result = {
        let mut read_committed_tx = tx.as_read_committed_tx();
        promote_job_enqueue_intents_read_committed_tx(
            &mut read_committed_tx,
            &allowed_job_types,
            limit,
        )
        .await
    };
    finish_owned_transaction(
        tx,
        PROMOTE_OPERATION,
        PROMOTE_COMMIT_OPERATION,
        operation_result,
    )
    .await
}

async fn has_eligible_job_enqueue_intents(
    pool: &DbPool,
    allowed_job_types: &[String],
) -> Result<bool> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
            SELECT 1
            FROM job_enqueue_intents intent
            INNER JOIN job_definitions definition
               ON definition.job_type = intent.job_type
              AND definition.is_enabled = true
            WHERE intent.status = 'PENDING'
              AND intent.enqueue_request_version = $2
              AND intent.next_promotion_at <= now()
              AND intent.job_type = ANY($1::text[])
         )",
    )
    .bind(allowed_job_types)
    .bind(JOB_ENQUEUE_REQUEST_VERSION)
    .fetch_one(pool)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("check eligible job enqueue intents", error)
    })
}

async fn promote_job_enqueue_intents_read_committed_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    allowed_job_types: &[String],
    limit: i64,
) -> Result<JobEnqueueIntentPromotionReport> {
    cap_local_transaction_timeout_tx(
        tx.as_tx(),
        JOB_ENQUEUE_INTENT_PROMOTION_TRANSACTION_TIMEOUT,
        "cap transaction timeout for job enqueue intent promotion",
    )
    .await?;
    IntentFence::Promotion.acquire(tx.as_tx()).await?;

    let candidates =
        claim_pending_intent_promotion_candidates(tx, allowed_job_types, limit).await?;
    let mut report = JobEnqueueIntentPromotionReport::default();
    report.mark_batch_size(candidates.len(), limit);
    for candidate in candidates {
        report.record(promote_intent_with_savepoint(tx, candidate).await?);
    }
    log_intent_promotion_report(&report);

    Ok(report)
}

async fn claim_pending_intent_promotion_candidates(
    tx: &mut ReadCommittedTx<'_, '_>,
    allowed_job_types: &[String],
    limit: i64,
) -> Result<Vec<SupportedJobEnqueueIntentPromotionRow>> {
    sqlx::query_as!(
        SupportedJobEnqueueIntentPromotionRow,
        "SELECT
            intent.id,
            intent.job_type,
            intent.organization_id,
            intent.payload,
            intent.priority,
            intent.max_attempts,
            intent.timeout_seconds,
            intent.next_run_at,
            intent.idempotency_key,
            intent.stage,
            intent.execution_resource_key
         FROM job_enqueue_intents intent
         INNER JOIN job_definitions definition
            ON definition.job_type = intent.job_type
           AND definition.is_enabled = true
         WHERE intent.status = 'PENDING'
           AND intent.enqueue_request_version = $3
           AND intent.next_promotion_at <= now()
           AND intent.job_type = ANY($1::text[])
         ORDER BY intent.next_promotion_at, intent.created_at, intent.id
         LIMIT $2
         FOR NO KEY UPDATE OF intent SKIP LOCKED",
        &allowed_job_types,
        limit,
        JOB_ENQUEUE_REQUEST_VERSION,
    )
    .fetch_all(&mut **tx.as_tx())
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("claim job enqueue intents", error))
}

async fn promote_intent_with_savepoint(
    tx: &mut ReadCommittedTx<'_, '_>,
    candidate: SupportedJobEnqueueIntentPromotionRow,
) -> Result<IntentPromotionDisposition> {
    let intent_id = candidate.id;
    sqlx::query("SAVEPOINT promote_intent_row")
        .execute(&mut **tx.as_tx())
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("create intent promotion savepoint", error)
        })?;

    let promotion_result = promote_intent_candidate_tx(tx, candidate).await;
    let disposition = match promotion_result {
        Ok(disposition) => disposition,
        Err(error) => classified_intent_promotion_failure(tx, intent_id, error).await?,
    };

    sqlx::query("RELEASE SAVEPOINT promote_intent_row")
        .execute(&mut **tx.as_tx())
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("release intent promotion savepoint", error)
        })?;
    Ok(disposition)
}

async fn classified_intent_promotion_failure(
    tx: &mut ReadCommittedTx<'_, '_>,
    intent_id: Uuid,
    error: Error,
) -> Result<IntentPromotionDisposition> {
    rollback_intent_promotion_savepoint(tx).await?;
    match classify_intent_promotion_failure(&error) {
        IntentPromotionFailureAction::Conflict {
            code,
            client_message,
        } => {
            mark_intent_conflicted_tx(tx, intent_id, code, client_message).await?;
            log_query_intent_promotion_failure(intent_id, &error, "conflicted");
            Ok(IntentPromotionDisposition::Conflicted)
        }
        IntentPromotionFailureAction::RetryDeferred {
            code,
            client_message,
        } => {
            mark_intent_retry_deferred_tx(tx, intent_id, code, client_message).await?;
            log_query_intent_promotion_failure(intent_id, &error, "retry_deferred");
            Ok(IntentPromotionDisposition::RetryDeferred)
        }
        IntentPromotionFailureAction::Propagate => Err(error),
    }
}

fn log_intent_promotion_report(report: &JobEnqueueIntentPromotionReport) {
    if report.total_promoted > 0
        || report.conflicted > 0
        || report.definition_became_unavailable > 0
        || report.retry_deferred > 0
    {
        tracing::info!(
            inserted_jobs = report.inserted_jobs,
            existing_jobs = report.existing_jobs,
            conflicted = report.conflicted,
            definition_became_unavailable = report.definition_became_unavailable,
            retry_deferred = report.retry_deferred,
            "processed durable job enqueue intents"
        );
    }
}

async fn ensure_intent_snapshot_matches_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    intent_id: Uuid,
    current_enqueue_request: &Value,
) -> Result<()> {
    // Compare against the already-locked source rows so the persisted snapshots
    // never leave PostgreSQL. Rust `Value` equality does not model PostgreSQL
    // numeric normalization.
    let matches = sqlx::query_scalar::<_, bool>(
        "SELECT enqueue_request = $2::jsonb
         FROM job_enqueue_intents
         WHERE id = $1",
    )
    .bind(intent_id)
    .bind(current_enqueue_request)
    .fetch_one(&mut **tx.as_tx())
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("compare job enqueue intent snapshot", error)
    })?;

    if matches {
        Ok(())
    } else {
        Err(intent_snapshot_mismatch_error(intent_id))
    }
}

async fn promote_intent_candidate_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    row: SupportedJobEnqueueIntentPromotionRow,
) -> Result<IntentPromotionDisposition> {
    let job_type = parse_job_type_name(row.job_type)?;
    let enqueue = JobEnqueue {
        job_type: job_type.as_borrowed(),
        organization_id: row.organization_id,
        payload: &row.payload,
        priority: row.priority,
        max_attempts: row.max_attempts,
        timeout_seconds: row.timeout_seconds,
        next_run_at: row.next_run_at,
        idempotency_key: Some(&row.idempotency_key),
        stage: Some(parse_job_stage(row.stage)?),
    };
    let execution_resource_key = row.execution_resource_key.as_deref();
    let keyed = PreparedKeyedEnqueue::new(&enqueue, &row.idempotency_key, execution_resource_key)?;
    ensure_intent_snapshot_matches_tx(tx, row.id, &keyed.enqueue_request).await?;

    match enqueue_job_from_intent_tx(tx, &enqueue, keyed, execution_resource_key).await? {
        IntentEnqueueResolution::Enqueued(outcome) => {
            mark_intent_promoted_tx(tx, row.id, outcome.job_id).await?;
            Ok(match outcome.disposition {
                JobEnqueueDisposition::Inserted => IntentPromotionDisposition::Inserted,
                JobEnqueueDisposition::Existing => IntentPromotionDisposition::Existing,
            })
        }
        IntentEnqueueResolution::DefinitionUnavailable { code } => {
            let diagnostics = SanitizedQueryErrorDiagnostics::from_code(code);
            log_intent_promotion_failure(row.id, diagnostics, "definition_became_unavailable");
            Ok(IntentPromotionDisposition::DefinitionBecameUnavailable)
        }
        IntentEnqueueResolution::Conflict {
            code,
            client_message,
        } => {
            mark_intent_conflicted_tx(tx, row.id, code, client_message).await?;
            let diagnostics = SanitizedQueryErrorDiagnostics::from_code(code);
            log_intent_promotion_failure(row.id, diagnostics, "conflicted");
            Ok(IntentPromotionDisposition::Conflicted)
        }
    }
}

fn log_query_intent_promotion_failure(
    intent_id: Uuid,
    error: &Error,
    promotion_outcome: &'static str,
) {
    let Error::QueryError(error) = error else {
        return;
    };
    log_intent_promotion_failure(intent_id, error.sanitized_diagnostics(), promotion_outcome);
}

fn log_intent_promotion_failure(
    intent_id: Uuid,
    diagnostics: SanitizedQueryErrorDiagnostics<'_>,
    promotion_outcome: &'static str,
) {
    tracing::warn!(
        intent_id = %intent_id,
        error_code = diagnostics.code(),
        error_sqlstate = diagnostics.sqlstate().unwrap_or("none"),
        error_constraint = diagnostics.constraint().unwrap_or("none"),
        promotion_outcome,
        "durable job enqueue intent promotion did not complete"
    );
}

async fn rollback_intent_promotion_savepoint(tx: &mut ReadCommittedTx<'_, '_>) -> Result<()> {
    sqlx::query("ROLLBACK TO SAVEPOINT promote_intent_row")
        .execute(&mut **tx.as_tx())
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("rollback intent promotion savepoint", error)
        })
        .map(|_| ())
}

fn classify_intent_promotion_failure(error: &Error) -> IntentPromotionFailureAction {
    let error = match error {
        Error::QueryError(error) => error,
        Error::ConfigError(_)
        | Error::ConnectionError(_)
        | Error::MigrationError(_)
        | Error::CommitUnconfirmed(_)
        | Error::RollbackFailure(_) => {
            return IntentPromotionFailureAction::Propagate;
        }
    };
    match error.code() {
        "job.intent_invalid_persisted_row"
        | "job.invalid_job_type"
        | "job.invalid_execution_resource_key"
        | "job.invalid_stage" => IntentPromotionFailureAction::Conflict {
            code: error.code(),
            client_message: error.client_message(),
        },
        _ => IntentPromotionFailureAction::RetryDeferred {
            code: error.code(),
            client_message: error.client_message(),
        },
    }
}

async fn mark_intent_promoted_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    intent_id: Uuid,
    job_id: Uuid,
) -> Result<()> {
    let result = sqlx::query!(
        "UPDATE job_enqueue_intents
         SET status = 'PROMOTED',
             promotion_attempts = promotion_attempts + 1,
             last_attempted_at = now(),
             promoted_job_id = $2,
             promoted_at = now(),
             conflicted_at = NULL,
             last_error_code = NULL,
             last_error_message = NULL
         WHERE id = $1
           AND status = 'PENDING'",
        intent_id,
        job_id,
    )
    .execute(&mut **tx.as_tx())
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("mark job enqueue intent promoted", error)
    })?;
    ensure_one_intent_updated(result.rows_affected(), intent_id, "promote")
}

async fn mark_intent_conflicted_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    intent_id: Uuid,
    error_code: &str,
    error_message: &str,
) -> Result<()> {
    let result = sqlx::query!(
        "UPDATE job_enqueue_intents
         SET status = 'CONFLICTED',
             promotion_attempts = promotion_attempts + 1,
             last_attempted_at = now(),
             promoted_job_id = NULL,
             promoted_at = NULL,
             conflicted_at = now(),
             last_error_code = $2,
             last_error_message = $3
         WHERE id = $1
           AND status = 'PENDING'",
        intent_id,
        error_code,
        error_message,
    )
    .execute(&mut **tx.as_tx())
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("mark job enqueue intent conflicted", error)
    })?;
    ensure_one_intent_updated(result.rows_affected(), intent_id, "conflict")
}

async fn mark_intent_retry_deferred_tx(
    tx: &mut ReadCommittedTx<'_, '_>,
    intent_id: Uuid,
    error_code: &str,
    error_message: &str,
) -> Result<()> {
    let result = sqlx::query!(
        "UPDATE job_enqueue_intents
         SET promotion_attempts = promotion_attempts + 1,
             last_attempted_at = now(),
             next_promotion_at = now()
                 + LEAST(
                     interval '4 minutes',
                     interval '1 second'
                         * power(2.0, LEAST(promotion_attempts, 9)::double precision)
                 )
                 + random() * LEAST(
                     interval '1 minute',
                     interval '0.25 seconds'
                         * power(2.0, LEAST(promotion_attempts, 9)::double precision)
                 ),
             last_error_code = $2,
             last_error_message = $3
         WHERE id = $1
           AND status = 'PENDING'",
        intent_id,
        error_code,
        error_message,
    )
    .execute(&mut **tx.as_tx())
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("defer failed job enqueue intent promotion", error)
    })?;
    ensure_one_intent_updated(result.rows_affected(), intent_id, "defer")
}

fn ensure_one_intent_updated(rows_affected: u64, intent_id: Uuid, operation: &str) -> Result<()> {
    if rows_affected == 1 {
        return Ok(());
    }
    Err(Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Internal,
        "job.intent_transition_failed",
        "Job enqueue intent could not be updated.",
        format!(
            "job enqueue intent {operation} transition for {intent_id} affected {rows_affected} rows"
        ),
    )))
}

fn intent_snapshot_mismatch_error(intent_id: Uuid) -> Error {
    Error::QueryError(QueryError::from_classified(
        QueryErrorCategory::Internal,
        "job.intent_snapshot_mismatch",
        "Job enqueue intent request snapshot is inconsistent.",
        format!("job enqueue intent {intent_id} does not match its canonical request snapshot"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn promotion_query_error(code: &'static str, client_message: &'static str) -> Error {
        Error::QueryError(QueryError::from_classified(
            QueryErrorCategory::Internal,
            code,
            client_message,
            "test intent promotion failure",
        ))
    }

    #[test]
    fn query_failure_diagnostics_expose_only_sanitized_fields() {
        let error = QueryError::from_sqlx(
            sqlx::Error::Protocol("test promotion protocol failure".to_owned()),
            Some("promote test intent"),
        );

        let diagnostics = error.sanitized_diagnostics();

        assert_eq!(diagnostics.code(), "db.query_failed");
        assert_eq!(diagnostics.sqlstate(), None);
        assert_eq!(diagnostics.constraint(), None);
        let debug = format!("{diagnostics:?}");
        assert!(!debug.contains("promote test intent"));
        assert!(!debug.contains("test promotion protocol failure"));
    }

    #[test]
    fn promotion_failure_action_matrix_is_exhaustive() {
        for code in [
            "job.intent_invalid_persisted_row",
            "job.invalid_job_type",
            "job.invalid_execution_resource_key",
            "job.invalid_stage",
        ] {
            let error = promotion_query_error(code, "terminal persisted intent");

            assert_eq!(
                classify_intent_promotion_failure(&error),
                IntentPromotionFailureAction::Conflict {
                    code,
                    client_message: "terminal persisted intent",
                },
                "terminal query error must win over the deferred fallback for {code}"
            );
        }

        for code in [
            "job.idempotency_conflict_missing_existing",
            "job.intent_snapshot_mismatch",
            "job.future_row_error",
        ] {
            let error = promotion_query_error(code, "repairable intent failure");

            assert_eq!(
                classify_intent_promotion_failure(&error),
                IntentPromotionFailureAction::RetryDeferred {
                    code,
                    client_message: "repairable intent failure",
                },
                "query error must remain retryable for {code}"
            );
        }

        for error in [
            Error::ConfigError("test config failure".to_owned()),
            Error::ConnectionError("test connection failure".to_owned()),
            Error::MigrationError("test migration failure".to_owned()),
            Error::commit_unconfirmed("test commit", sqlx::Error::PoolClosed),
            Error::RollbackFailure(Box::new(crate::RollbackFailure {
                operation: promotion_query_error("job.not_found", "original classification"),
                rollback: sqlx::Error::PoolClosed,
            })),
        ] {
            assert_eq!(
                classify_intent_promotion_failure(&error),
                IntentPromotionFailureAction::Propagate
            );
        }
    }
}
