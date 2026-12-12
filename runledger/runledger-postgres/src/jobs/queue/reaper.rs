use chrono::{DateTime, Utc};
use runledger_core::jobs::JobFailure;
use serde_json::Value;
use sqlx::types::Uuid;

use crate::{DbPool, DbTx, Error, Result};

use super::super::errors::validate_positive_retry_delay;
use super::super::row_decode::{parse_job_stage, parse_job_type_name};
use super::super::rows::{JobLeaseStateRow, RawPgTimestamp};
use super::super::types::{
    JobLeaseOwner, ReapExpiredLeaseCleanupError, ReapExpiredLeaseCleanupOperation,
    ReapExpiredLeaseDeferredError, ReapExpiredLeasesDetailedResult, ReapExpiredLeasesResult,
    ReapedLeaseDisposition, ReapedLeaseRecord, ReapedTerminalLeaseRecord,
};
use super::super::workflows::release_quiesced_workflow_active_claims_tx;
use super::attempts::AttemptExecution;
use super::claim::release_expired_execution_resource_claims_tx;
use super::failure_transition::{
    DeadLetterSnapshot, ExpiredLeaseTransition, FailureIdentity, LEASE_EXPIRED_FAILURE,
};
use super::release::{
    TryReleaseUnstartedClaimResult, UnstartedClaimIdentity, try_release_unstarted_job_claim_tx,
};

mod batch;

pub async fn reap_expired_leases(
    pool: &DbPool,
    limit: i64,
    default_retry_delay_ms: i32,
) -> Result<i64> {
    validate_positive_retry_delay(default_retry_delay_ms)?;
    let result =
        reap_expired_leases_with_terminal_records(pool, limit, default_retry_delay_ms).await?;
    Ok(result.processed)
}

pub async fn reap_expired_leases_with_terminal_records(
    pool: &DbPool,
    limit: i64,
    default_retry_delay_ms: i32,
) -> Result<ReapExpiredLeasesResult> {
    let result = reap_expired_leases_with_diagnostics(pool, limit, default_retry_delay_ms).await?;
    Ok(result.summary)
}

/// Reaps due leases and reports row failures whose retry deadlines committed.
/// If the database skips or changes a required retry deadline, the batch rolls
/// back and returns `reaper.deferral_not_persisted`.
pub async fn reap_expired_leases_with_diagnostics(
    pool: &DbPool,
    limit: i64,
    default_retry_delay_ms: i32,
) -> Result<ReapExpiredLeasesDetailedResult> {
    validate_positive_retry_delay(default_retry_delay_ms)?;

    let batch = reap_expired_lease_batch(pool, limit, default_retry_delay_ms).await?;
    let cleanup = cleanup_reaped_lease_coordination(pool, limit).await;

    Ok(batch.into_detailed_result(cleanup))
}

async fn reap_expired_lease_batch(
    pool: &DbPool,
    limit: i64,
    default_retry_delay_ms: i32,
) -> Result<ReapExpiredLeaseBatchOutcome> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| Error::ConnectionError(error.to_string()))?;

    // Keep this due-time expression aligned with idx_job_queue_reap_due.
    // 262143 starts the first year above chrono's UTC range. An unreadable
    // expiry is due for diagnosis immediately or at its reported retry, while
    // a decodable future expiry still protects the live worker.
    let rows = sqlx::query!(
        "SELECT
            jq.id,
            jq.run_number,
            jq.status::text AS \"status!\",
            jq.attempt,
            jq.claim_generation,
            jq.max_attempts,
            jq.next_run_at AS \"next_run_at: RawPgTimestamp\",
            jq.reap_deferred_until AS \"reap_deferred_until: RawPgTimestamp\",
            jq.lease_expires_at AS \"lease_expires_at: RawPgTimestamp\",
            jq.last_heartbeat_at AS \"last_heartbeat_at: RawPgTimestamp\",
            jq.started_at AS \"started_at: RawPgTimestamp\",
            jq.finished_at AS \"finished_at: RawPgTimestamp\",
            jq.job_type,
            jq.organization_id,
            jq.payload,
            jq.checkpoint,
            jq.stage,
            jq.worker_id,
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
         CROSS JOIN LATERAL (VALUES (GREATEST(
        CASE WHEN jq.lease_expires_at < (make_date(262143, 1, 1)::timestamp AT TIME ZONE 'UTC')
             THEN jq.lease_expires_at END,
        jq.reap_deferred_until, '-infinity'::timestamptz))) AS reaper(due_at)
         WHERE jq.status = 'LEASED' AND reaper.due_at <= now()
         ORDER BY reaper.due_at, jq.id
         FOR UPDATE OF jq SKIP LOCKED
         LIMIT $1",
        limit,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("reap expired lease lookup", error))?;

    let entries = rows
        .into_iter()
        .map(|db_row| {
            let identity = ReapRowIdentity {
                job_id: db_row.id,
                run_number: db_row.run_number,
                attempt: db_row.attempt,
            };
            let decoded = (|| -> Result<ReapExpiredLeaseRow> {
                let lease = JobLeaseStateRow {
                    status: db_row.status,
                    attempt: db_row.attempt,
                    next_run_at: db_row.next_run_at,
                    reap_deferred_until: db_row.reap_deferred_until,
                    lease_expires_at: db_row.lease_expires_at,
                    last_heartbeat_at: db_row.last_heartbeat_at,
                    worker_id: db_row.worker_id,
                    started_at: db_row.started_at,
                    finished_at: db_row.finished_at,
                }
                .into_leased()?;
                let stage = parse_job_stage(db_row.stage)?;
                let attempt_execution = AttemptExecution::decode(
                    stage,
                    db_row.attempt_claim_origin,
                    db_row.execution_started_persisted_at,
                    db_row.legacy_execution_started_persisted_at,
                    lease.heartbeat,
                )?;
                Ok(ReapExpiredLeaseRow {
                    job_id: db_row.id,
                    run_number: db_row.run_number,
                    attempt: lease.attempt.get(),
                    claim_generation: db_row.claim_generation,
                    max_attempts: db_row.max_attempts,
                    job_type: parse_job_type_name(db_row.job_type)?,
                    organization_id: db_row.organization_id,
                    payload_snapshot: db_row.payload,
                    checkpoint_snapshot: db_row.checkpoint,
                    lease_owner: lease.owner,
                    attempt_execution,
                })
            })();
            match decoded {
                Ok(row) => ReapBatchEntry::Ready(row),
                Err(error) => ReapBatchEntry::Malformed { identity, error },
            }
        })
        .collect();
    let outcome = batch::reap_rows(&mut tx, entries, default_retry_delay_ms).await?;

    tx.commit()
        .await
        .map_err(|error| Error::commit_unconfirmed("commit reap expired lease batch", error))?;

    Ok(outcome)
}

async fn reap_expired_lease_row_with_savepoint_tx(
    tx: &mut DbTx<'_>,
    row: &ReapExpiredLeaseRow,
    default_retry_delay_ms: i32,
    outcome: &mut ReapExpiredLeaseBatchOutcome,
) -> Result<()> {
    sqlx::query!("SAVEPOINT reaper_row")
        .execute(&mut **tx)
        .await
        .map_err(|error| Error::from_query_sqlx_with_context("reap create row savepoint", error))?;

    let disposition = match reap_expired_lease_row_tx(tx, row, default_retry_delay_ms).await {
        Ok(disposition) => disposition,
        Err(error) => {
            let rollback = async {
                sqlx::query!("ROLLBACK TO SAVEPOINT reaper_row")
                    .execute(&mut **tx)
                    .await?;
                sqlx::query!("RELEASE SAVEPOINT reaper_row")
                    .execute(&mut **tx)
                    .await?;
                Ok::<_, sqlx::Error>(())
            }
            .await;
            if let Err(rollback) = rollback {
                return Err(Error::RollbackFailure(Box::new(crate::RollbackFailure {
                    operation: error,
                    rollback,
                })));
            }
            return defer_failed_row(tx, row.identity(), default_retry_delay_ms, outcome, &error)
                .await;
        }
    };

    sqlx::query!("RELEASE SAVEPOINT reaper_row")
        .execute(&mut **tx)
        .await
        .map_err(|error| {
            Error::from_query_sqlx_with_context("reap release row savepoint", error)
        })?;

    outcome.record_reaped_lease(row, &disposition);
    Ok(())
}

async fn defer_failed_row(
    tx: &mut DbTx<'_>,
    identity: ReapRowIdentity,
    default_retry_delay_ms: i32,
    outcome: &mut ReapExpiredLeaseBatchOutcome,
    error: &Error,
) -> Result<()> {
    log_sanitized_row_error(identity, error);
    // Each deferral statement starts after lock preparation or row rollback.
    // Grant the retry interval from that point, preserving worker expiry and
    // the job schedule. The queue trigger owns updated_at (transaction time).
    let deadline = sqlx::query_scalar!(
        "UPDATE job_queue
         SET reap_deferred_until = retry.deadline
         FROM (VALUES (statement_timestamp() + ($3::bigint * interval '1 millisecond'))) AS retry(deadline)
         WHERE id = $1
           AND run_number = $2
           AND status = 'LEASED'
         RETURNING retry.deadline AS \"deadline!\"",
        identity.job_id,
        identity.run_number,
        i64::from(default_retry_delay_ms),
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| Error::from_query_sqlx_with_context("reap defer failed row", error))?;
    let deadline = deadline.ok_or_else(|| deferral_not_persisted(identity.job_id))?;
    outcome.record_deferred_row_error(identity, deadline, error);
    Ok(())
}

fn deferral_not_persisted(job_id: Uuid) -> Error {
    Error::QueryError(crate::QueryError::from_classified(
        crate::QueryErrorCategory::Internal,
        "reaper.deferral_not_persisted",
        "The database did not persist the reaper retry deadline.",
        format!("reap defer failed row: job_id={job_id}"),
    ))
}

async fn cleanup_reaped_lease_coordination(
    pool: &DbPool,
    limit: i64,
) -> ReapExpiredLeaseCleanupOutcome {
    let mut outcome = ReapExpiredLeaseCleanupOutcome::default();
    outcome.record_workflow_active_claim_cleanup(
        cleanup_quiesced_workflow_active_claims(pool, limit).await,
    );
    outcome.record_execution_resource_claim_cleanup(
        cleanup_expired_execution_resource_claims(pool, limit).await,
    );
    outcome
}

async fn cleanup_quiesced_workflow_active_claims(pool: &DbPool, limit: i64) -> Result<u64> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| Error::ConnectionError(error.to_string()))?;
    let released = release_quiesced_workflow_active_claims_tx(&mut tx, limit).await?;
    tx.commit().await.map_err(|error| {
        Error::commit_unconfirmed("commit cleanup quiesced workflow active claims", error)
    })?;
    Ok(released)
}

async fn cleanup_expired_execution_resource_claims(pool: &DbPool, limit: i64) -> Result<u64> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| Error::ConnectionError(error.to_string()))?;
    let released = release_expired_execution_resource_claims_tx(&mut tx, limit).await?;
    tx.commit().await.map_err(|error| {
        Error::commit_unconfirmed("commit cleanup expired execution resource claims", error)
    })?;
    Ok(released)
}

#[derive(Default)]
struct ReapExpiredLeaseBatchOutcome {
    processed: i64,
    reaped_leases: Vec<ReapedLeaseRecord>,
    promised_retries: Vec<(ReapRowIdentity, DateTime<Utc>)>,
    deferred_row_errors: Vec<ReapExpiredLeaseDeferredError>,
}

impl ReapExpiredLeaseBatchOutcome {
    fn record_reaped_lease(
        &mut self,
        row: &ReapExpiredLeaseRow,
        disposition: &ReapExpiredLeaseDisposition,
    ) {
        self.processed += 1;
        self.reaped_leases
            .push(reaped_lease_record(row, disposition));
    }

    fn record_deferred_row_error(
        &mut self,
        identity: ReapRowIdentity,
        deadline: DateTime<Utc>,
        error: &Error,
    ) {
        self.promised_retries.push((identity, deadline));

        if self.deferred_row_errors.len() >= MAX_DEFERRED_ROW_ERRORS {
            return;
        }

        let sanitized = sanitized_deferred_row_error(error);
        self.deferred_row_errors
            .push(ReapExpiredLeaseDeferredError {
                job_id: identity.job_id,
                run_number: identity.run_number,
                attempt: identity.attempt,
                error_code: sanitized.error_code,
                error_message: sanitized.error_message,
                sqlstate: sanitized.sqlstate,
                lease_decode_error: sanitized.lease_decode_error,
            });
    }

    fn into_detailed_result(
        self,
        cleanup: ReapExpiredLeaseCleanupOutcome,
    ) -> ReapExpiredLeasesDetailedResult {
        let Self {
            processed,
            reaped_leases,
            promised_retries,
            deferred_row_errors,
        } = self;
        let ReapExpiredLeaseCleanupOutcome {
            workflow_active_claims_released,
            execution_resource_claims_released,
            cleanup_errors,
        } = cleanup;

        ReapExpiredLeasesDetailedResult {
            summary: ReapExpiredLeasesResult {
                processed,
                terminal_dead_lettered: terminal_dead_lettered_from(&reaped_leases),
            },
            reaped_leases,
            deferred_row_error_count: promised_retries.len(),
            deferred_row_errors,
            workflow_active_claims_released,
            execution_resource_claims_released,
            cleanup_errors,
        }
    }
}

#[derive(Default)]
struct ReapExpiredLeaseCleanupOutcome {
    workflow_active_claims_released: u64,
    execution_resource_claims_released: u64,
    cleanup_errors: Vec<ReapExpiredLeaseCleanupError>,
}

impl ReapExpiredLeaseCleanupOutcome {
    fn record_workflow_active_claim_cleanup(&mut self, result: Result<u64>) {
        let released = self.capture_cleanup_result(
            ReapExpiredLeaseCleanupOperation::WorkflowActiveClaims,
            result,
        );
        self.workflow_active_claims_released = released;
    }

    fn record_execution_resource_claim_cleanup(&mut self, result: Result<u64>) {
        let released = self.capture_cleanup_result(
            ReapExpiredLeaseCleanupOperation::ExecutionResourceClaims,
            result,
        );
        self.execution_resource_claims_released = released;
    }

    fn capture_cleanup_result(
        &mut self,
        operation: ReapExpiredLeaseCleanupOperation,
        result: Result<u64>,
    ) -> u64 {
        match result {
            Ok(released) => released,
            Err(error) => {
                self.cleanup_errors.push(ReapExpiredLeaseCleanupError {
                    operation,
                    error: error.to_string(),
                });
                0
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ReapRowIdentity {
    job_id: Uuid,
    run_number: i32,
    attempt: i32,
}

enum ReapBatchEntry {
    Ready(ReapExpiredLeaseRow),
    Malformed {
        identity: ReapRowIdentity,
        error: Error,
    },
}

struct ReapExpiredLeaseRow {
    job_id: Uuid,
    run_number: i32,
    attempt: i32,
    claim_generation: i64,
    max_attempts: i32,
    job_type: runledger_core::jobs::JobTypeName,
    organization_id: Option<Uuid>,
    payload_snapshot: Value,
    checkpoint_snapshot: Option<Value>,
    lease_owner: JobLeaseOwner,
    attempt_execution: AttemptExecution,
}

impl ReapExpiredLeaseRow {
    const fn identity(&self) -> ReapRowIdentity {
        ReapRowIdentity {
            job_id: self.job_id,
            run_number: self.run_number,
            attempt: self.attempt,
        }
    }
}

struct SanitizedDeferredRowError {
    error_code: String,
    error_message: String,
    sqlstate: Option<String>,
    lease_decode_error: Option<crate::JobLeaseDecodeError>,
}

const MAX_DEFERRED_ROW_ERRORS: usize = 16;

enum ReapExpiredLeaseDisposition {
    ReleasedToPending,
    RetryScheduled {
        retry_delay_ms: i32,
        next_run_at: DateTime<Utc>,
    },
    DeadLetteredTerminal,
}

fn reaped_lease_record(
    row: &ReapExpiredLeaseRow,
    disposition: &ReapExpiredLeaseDisposition,
) -> ReapedLeaseRecord {
    let disposition = match disposition {
        ReapExpiredLeaseDisposition::ReleasedToPending => ReapedLeaseDisposition::ReleasedToPending,
        ReapExpiredLeaseDisposition::RetryScheduled {
            retry_delay_ms,
            next_run_at,
        } => ReapedLeaseDisposition::RetryScheduled {
            retry_delay_ms: *retry_delay_ms,
            next_run_at: *next_run_at,
        },
        ReapExpiredLeaseDisposition::DeadLetteredTerminal => {
            ReapedLeaseDisposition::DeadLetteredTerminal {
                payload: row.payload_snapshot.clone(),
            }
        }
    };

    ReapedLeaseRecord {
        job_id: row.job_id,
        job_type: row.job_type.clone(),
        organization_id: row.organization_id,
        run_number: row.run_number,
        attempt: row.attempt,
        max_attempts: row.max_attempts,
        checkpoint: row.checkpoint_snapshot.clone(),
        worker_id: row.lease_owner.clone(),
        started_without_renewal_heartbeat: row
            .attempt_execution
            .started_without_renewal_heartbeat(),
        failure: lease_expired_failure(),
        disposition,
    }
}

fn terminal_dead_lettered_from(
    reaped_leases: &[ReapedLeaseRecord],
) -> Vec<ReapedTerminalLeaseRecord> {
    reaped_leases
        .iter()
        .filter_map(|record| match &record.disposition {
            ReapedLeaseDisposition::DeadLetteredTerminal { payload } => {
                Some(ReapedTerminalLeaseRecord {
                    job_id: record.job_id,
                    job_type: record.job_type.clone(),
                    organization_id: record.organization_id,
                    run_number: record.run_number,
                    attempt: record.attempt,
                    payload: payload.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

fn lease_expired_failure() -> JobFailure {
    JobFailure::lease_expired(
        LEASE_EXPIRED_FAILURE.code(),
        LEASE_EXPIRED_FAILURE.message(),
    )
}

fn failure_transition_for(row: &ReapExpiredLeaseRow) -> ExpiredLeaseTransition<'_> {
    ExpiredLeaseTransition::new(
        FailureIdentity::new(row.job_id, row.run_number, row.attempt),
        LEASE_EXPIRED_FAILURE,
        DeadLetterSnapshot::new(
            &row.job_type,
            row.organization_id,
            &row.payload_snapshot,
            row.checkpoint_snapshot.as_ref(),
        ),
        row.attempt_execution.started_without_renewal_heartbeat(),
    )
}

fn log_sanitized_row_error(identity: ReapRowIdentity, error: &Error) {
    match error {
        Error::RollbackFailure(_) => log_sanitized_row_non_query_error(
            identity,
            "RollbackFailure",
            "db.rollback_failed",
            "reaper row operation and rollback both failed",
        ),
        Error::CommitUnconfirmed(_) => log_sanitized_row_non_query_error(
            identity,
            "CommitUnconfirmed",
            crate::CommitUnconfirmed::CODE,
            "reaper row processing observed an unconfirmed transaction commit",
        ),
        Error::QueryError(query_error) => {
            let diagnostics = query_error.sanitized_diagnostics();
            tracing::warn!(
                job_id = %identity.job_id,
                run_number = identity.run_number,
                attempt = identity.attempt,
                error_code = diagnostics.code(),
                error_sqlstate = diagnostics.sqlstate().unwrap_or(""),
                error_constraint = diagnostics.constraint().unwrap_or(""),
                lease_decode_error = ?query_error.lease_decode_error(),
                "reaper could not process expired leased job due to row-level query error"
            );
        }
        Error::ConfigError(_) => log_sanitized_row_non_query_error(
            identity,
            "ConfigError",
            "reaper.config_error",
            "reaper row processing failed with a configuration error",
        ),
        Error::ConnectionError(_) => log_sanitized_row_non_query_error(
            identity,
            "ConnectionError",
            "db.connection_failed",
            "reaper row processing failed with a database connection error",
        ),
        Error::MigrationError(_) => log_sanitized_row_non_query_error(
            identity,
            "MigrationError",
            "db.migration_failed",
            "reaper row processing failed with a database migration error",
        ),
    }
}

fn log_sanitized_row_non_query_error(
    identity: ReapRowIdentity,
    variant: &'static str,
    error_code: &'static str,
    message: &'static str,
) {
    tracing::warn!(
        job_id = %identity.job_id,
        run_number = identity.run_number,
        attempt = identity.attempt,
        error_code,
        error_sqlstate = "",
        error_variant = variant,
        error_message = message,
        "reaper could not process expired leased job due to row-level non-query error"
    );
}

fn sanitized_deferred_row_error(error: &Error) -> SanitizedDeferredRowError {
    match error {
        Error::RollbackFailure(_) => SanitizedDeferredRowError {
            error_code: "db.rollback_failed".to_owned(),
            error_message: "Database operation and rollback failed.".to_owned(),
            sqlstate: None,
            lease_decode_error: None,
        },
        Error::CommitUnconfirmed(unconfirmed) => SanitizedDeferredRowError {
            error_code: crate::CommitUnconfirmed::CODE.to_owned(),
            error_message: crate::CommitUnconfirmed::CLIENT_MESSAGE.to_owned(),
            sqlstate: unconfirmed.sqlstate(),
            lease_decode_error: None,
        },
        Error::QueryError(query_error) => SanitizedDeferredRowError {
            error_code: query_error.code().to_owned(),
            error_message: query_error.client_message().to_owned(),
            sqlstate: query_error.sqlstate().map(ToOwned::to_owned),
            lease_decode_error: query_error.lease_decode_error(),
        },
        Error::ConfigError(_) => SanitizedDeferredRowError {
            error_code: "reaper.config_error".to_owned(),
            error_message: "Reaper configuration is invalid.".to_owned(),
            sqlstate: None,
            lease_decode_error: None,
        },
        Error::ConnectionError(_) => SanitizedDeferredRowError {
            error_code: "db.connection_failed".to_owned(),
            error_message: "Database connection failed.".to_owned(),
            sqlstate: None,
            lease_decode_error: None,
        },
        Error::MigrationError(_) => SanitizedDeferredRowError {
            error_code: "db.migration_failed".to_owned(),
            error_message: "Database migration failed.".to_owned(),
            sqlstate: None,
            lease_decode_error: None,
        },
    }
}

fn is_exhausted(row: &ReapExpiredLeaseRow) -> bool {
    row.attempt >= row.max_attempts
}

async fn reap_expired_lease_row_tx(
    tx: &mut DbTx<'_>,
    row: &ReapExpiredLeaseRow,
    default_retry_delay_ms: i32,
) -> Result<ReapExpiredLeaseDisposition> {
    match row.attempt_execution {
        AttemptExecution::PrestartUnstarted => {
            // Re-checks `execution_started_persisted_at IS NULL` in SQL and
            // falls through to normal reaper retry/dead-letter handling if the
            // attempt row transitioned concurrently.
            match try_release_unstarted_job_claim_tx(
                tx,
                UnstartedClaimIdentity {
                    job_id: row.job_id,
                    run_number: row.run_number,
                    attempt: row.attempt,
                    worker_id: row.lease_owner.as_str(),
                    claim_generation: row.claim_generation,
                },
                "LEASE_EXPIRED_BEFORE_RUNNING_PERSISTED",
                0,
            )
            .await?
            {
                TryReleaseUnstartedClaimResult::Released => {
                    return Ok(ReapExpiredLeaseDisposition::ReleasedToPending);
                }
                TryReleaseUnstartedClaimResult::NotApplicable => {}
            }
        }
        AttemptExecution::UnstartedOrNonRunning
        | AttemptExecution::StartedWithoutRenewalHeartbeat { .. }
        | AttemptExecution::StartedWithRenewalHeartbeat { .. } => {}
    }

    let transition = failure_transition_for(row);
    if is_exhausted(row) {
        transition.apply_terminal(tx).await?;
        return Ok(ReapExpiredLeaseDisposition::DeadLetteredTerminal);
    }

    let next_run_at = transition.apply_retry(tx, default_retry_delay_ms).await?;
    Ok(ReapExpiredLeaseDisposition::RetryScheduled {
        retry_delay_ms: default_retry_delay_ms,
        next_run_at,
    })
}
