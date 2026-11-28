//! Explicit integration seam for a transaction owner such as Batter.
//! Calling this with an autocommit executor breaks application atomicity.
//! The owner must first call [`pin_in`] in the transaction: these statements
//! run on the owner's executor, where the limiter cannot pin it itself.
//! `pin_in` makes the checks the limiter's own transactions make and pins the
//! transaction's `search_path` to the limiter's schema. After [`claim_in`] and
//! after the owner's own SQL, call [`confirm_in`] before the next of these
//! functions. A receipt matches only under its own schema's pin: pinned to
//! another schema that holds the attempt table, `claim_in` and `complete_in`
//! report it stale; pinned to one without it, they fail as PostgreSQL reports
//! the missing table. They run on the owner's connection and cannot tell
//! databases apart: run them on a connection of the pool whose limiter issued
//! the receipt, since another database's schema of the same name may hold a
//! copy of its reservation.
//! Their catalog functions are still named by their `pg_catalog` names.
//! The owner must reject stale completion, rollback on every error/cancellation,
//! and publish application output only after acknowledged commit. Claim before
//! application writes, then finish with their final authentication outcome in
//! the same transaction. No await follows
//! query decoding; transaction disposition belongs exclusively to the caller.

use super::{
    PgAttemptClaim, PgAttemptClaimResult, PgAttemptReceipt, completion_query, completion_result,
};
use crate::{
    PostgresSchema,
    base::BundledHistory,
    transaction::{
        Confirmation, PinScope, PinnedPath, Pinning, confirm, fetch_all_on_caller_pinned,
        fetch_optional_on_caller_pinned, pin,
    },
};
use runlimit_core::attempts::{AttemptOutcome, StagedAttemptCompletion};
use sqlx::{Executor, Postgres, Row};
/// What [`pin_in`] established on a caller-owned transaction: the checked
/// schema, by identity, and the path it set. Pass it to [`confirm_in`]
/// before a native statement that follows the caller's own SQL.
#[must_use = "a pin is confirmed before native statements that follow the caller's own SQL"]
#[derive(Clone, Debug)]
pub struct TransactionPin(PinnedPath);

/// Checks the limiter's schema on a caller-owned transaction, as the
/// limiter's own transactions do, and pins that transaction's `search_path`
/// to it. Call it first in the transaction, before [`claim_in`] or
/// [`complete_in`], with the schema of the limiter that issued the receipt.
/// After [`claim_in`], whose `UPDATE` can fire triggers, and after the caller's
/// own SQL, call [`confirm_in`] before any further SQL.
///
/// # Errors
/// A schema that is missing, denies the role `USAGE` or lets `PUBLIC` create
/// in it, or a session holding a temporary relation named like
/// `runlimit_attempts`, is a [`sqlx::Error::Configuration`] whose source is the
/// [`SchemaPolicyError`](crate::SchemaPolicyError); other failures are returned
/// as they are. The transaction owner must roll back.
///
/// ```no_run
/// # async fn example(pool: sqlx::PgPool) -> Result<(), sqlx::Error> {
/// use runlimit_postgres::{PostgresSchema, attempts::low_level};
///
/// let schema = PostgresSchema::new("public").expect("a valid schema name");
/// let mut transaction = pool.begin().await?;
/// let pin = low_level::pin_in(&mut *transaction, &schema).await?;
/// // `claim_in`, whose UPDATE can fire triggers, then:
/// low_level::confirm_in(&mut *transaction, &pin).await?;
/// // The application's own writes, then again:
/// low_level::confirm_in(&mut *transaction, &pin).await?;
/// // `finish_in`; when it applies, confirm once more before the commit:
/// low_level::confirm_in(&mut *transaction, &pin).await?;
/// transaction.commit().await?;
/// # Ok(())
/// # }
/// ```
pub async fn pin_in<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    schema: &PostgresSchema,
) -> Result<TransactionPin, sqlx::Error> {
    let pinning = pin(
        executor,
        schema,
        schema.search_path(),
        BundledHistory::Attempts.tables(),
        PinScope::Transaction,
    )
    .await?;
    match pinning {
        Pinning::Pinned(pinned) => Ok(TransactionPin(pinned)),
        Pinning::Refused(error) => Err(sqlx::Error::Configuration(Box::new(error))),
        Pinning::NotPinned => Err(sqlx::Error::Protocol(
            "pinning the limiter schema's search_path returned another value".into(),
        )),
    }
}

/// Confirms, after the caller's own SQL, that `pin` still holds on the
/// transaction: the schema of that name is the one [`pin_in`] checked and
/// still passes, and the path is the one it set. Changes nothing; it rejects
/// drift rather than restoring the path.
///
/// # Errors
/// A check that now fails is a [`sqlx::Error::Configuration`] whose source is
/// the [`SchemaPolicyError`](crate::SchemaPolicyError); another schema under
/// the name, or another path, is a [`sqlx::Error::Protocol`]. The transaction
/// owner must roll back.
pub async fn confirm_in<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    pin: &TransactionPin,
) -> Result<(), sqlx::Error> {
    match confirm(executor, &pin.0).await? {
        Confirmation::Confirmed => Ok(()),
        Confirmation::Refused(error) => Err(sqlx::Error::Configuration(Box::new(error))),
        Confirmation::Drifted => Err(sqlx::Error::Protocol(
            "the transaction's limiter schema or search_path changed after pin_in".into(),
        )),
    }
}

/// Locks and fences a live reservation before application writes. The lease
/// is validated after acquiring the lock, against authoritative server time.
/// Hold the same transaction through [`finish_in`] and final commit. An
/// autocommit executor produces a claim unusable in subsequent transactions.
/// Rolling back the savepoint containing this operation invalidates the
/// claim by reverting its private token rotation; releasing that savepoint
/// retains the lock and the claim remains valid in the outer transaction.
///
/// # Errors
/// Returns database/decode failures; the transaction owner must rollback.
pub async fn claim_in<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    mut receipt: PgAttemptReceipt,
) -> Result<PgAttemptClaimResult, sqlx::Error> {
    let row = fetch_optional_on_caller_pinned(
        super::sql::CLAIM_SQL
            .query()
            .bind(receipt.policy.fingerprint().into_bytes().to_vec())
            .bind(receipt.subject.to_vec())
            .bind(&receipt.token)
            .bind(receipt.schema.search_path()),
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
/// Stages the final outcome after application checks, in the claim's exact
/// transaction. Time elapsed since claim does not invalidate its held lock.
/// A different transaction returns `Stale` without changing state. The owner
/// must rollback on `Stale` and publish only after acknowledged commit.
///
/// # Errors
/// Returns database/decode failures; the transaction owner must rollback.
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
/// Stages one fenced completion in a caller-owned transaction, in one SQL statement.
///
/// # Errors
/// Returns database/decode errors. The transaction owner must rollback;
/// an error does not authorize retrying or publishing application output.
pub async fn complete_in<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    receipt: PgAttemptReceipt,
    outcome: AttemptOutcome,
) -> Result<StagedAttemptCompletion, sqlx::Error> {
    let rows =
        fetch_all_on_caller_pinned(completion_query(&receipt, outcome, None), executor).await?;
    completion_result(&rows, outcome).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}
