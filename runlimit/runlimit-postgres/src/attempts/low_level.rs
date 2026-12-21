//! Low-level transaction-owner seam for attempt operations; never use an autocommit
//! executor. Callers must pin `search_path` to `"<schema>", pg_temp`, rollback on any
//! error, cancellation, or stale result, and publish only after acknowledged commit.

use super::{
    PgAttemptClaim, PgAttemptClaimResult, PgAttemptReceipt, completion_query, completion_result,
};
use crate::transaction::{fetch_all_on_caller_pinned, fetch_optional_on_caller_pinned};
use runlimit_core::attempts::{AttemptOutcome, StagedAttemptCompletion};
use sqlx::{Executor, Postgres, Row};
/// Locks and fences a live reservation before application writes; hold the same
/// transaction through [`finish_in`] and commit, rolling back on `Stale` or any error.
///
/// # Errors
///
/// Returns an error on database or deadline failures.
pub async fn claim_in<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    mut receipt: PgAttemptReceipt,
) -> Result<PgAttemptClaimResult, sqlx::Error> {
    let row = fetch_optional_on_caller_pinned(
        super::sql::CLAIM_SQL
            .query()
            .bind(receipt.policy.fingerprint().into_bytes().to_vec())
            .bind(receipt.subject.to_vec())
            .bind(&receipt.token),
        executor,
    )
    .await?;
    let decode = |error| {
        sqlx::Error::Decode(Box::new(crate::CheckError::storage_decode_invariant(
            "decode attempt claim response",
            error,
        )))
    };
    match row {
        Some(row) => {
            receipt.token = row.try_get("lease_token").map_err(decode)?;
            Ok(PgAttemptClaimResult::Claimed(PgAttemptClaim {
                receipt,
                transaction_id: row.try_get("transaction_id").map_err(decode)?,
            }))
        }
        None => Ok(PgAttemptClaimResult::Stale),
    }
}
/// Stages the final outcome in the claim's exact transaction. Callers must rollback on
/// `Stale` or any database error and publish only after acknowledged commit.
///
/// # Errors
///
/// Returns an error on database or deadline failures.
pub async fn finish_in<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    claim: PgAttemptClaim,
    outcome: AttemptOutcome,
) -> Result<StagedAttemptCompletion, sqlx::Error> {
    let rows = fetch_all_on_caller_pinned(
        completion_query(&claim.receipt, outcome, Some(&claim.transaction_id)),
        executor,
    )
    .await?;
    completion_result(&rows, outcome).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}
/// Stages one fenced completion in a caller-owned transaction. Callers must rollback on
/// `Stale` or any error without retrying or publishing application output.
///
/// # Errors
///
/// Returns an error on database or deadline failures.
pub async fn complete_in<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    receipt: PgAttemptReceipt,
    outcome: AttemptOutcome,
) -> Result<StagedAttemptCompletion, sqlx::Error> {
    let rows =
        fetch_all_on_caller_pinned(completion_query(&receipt, outcome, None), executor).await?;
    completion_result(&rows, outcome).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}
