//! Replica-safe `PostgreSQL` storage for Runlimit quotas and outcome-aware attempts.
//! [`PostgresGcraLimiter`] and [`attempts::PostgresAttemptLimiter`] each use
//! independently opt-in migrations; existing fixed-window consumers need no
//! new schema or workflow changes.
//!
//! [`PostgresLimiter`] implements the same anchored fixed-window model as the
//! in-memory backend: the first admitted check starts a window, and subsequent
//! checks share that window until it expires. `PostgreSQL`'s clock is the sole
//! time authority, so callers on different hosts do not need synchronized
//! clocks. Atomic batches use set-based lock, preflight, and update phases, so
//! their number of SQL phases does not grow with the batch size. Single checks
//! use the same separate logical-key, counter-row, and capacity-shard lock
//! phases so every statement that tests row absence starts after the logical
//! key lock has been acquired.
//! [`PostgresLimiter`] implements [`runlimit_core::Limiter`] for async generic
//! adapters.
//! The optional `serde` feature enables validated [`PostgresConfig`] loading
//! and the corresponding `runlimit-core` policy and response metadata.
//!
//! # Installation
//!
//! Call [`PostgresLimiter::migrate`] before serving traffic. It can share
//! `SQLx`'s `_sqlx_migrations` table with application migrations only when every
//! participating [`Migrator`] configures
//! [`Migrator::set_ignore_missing`] to `true`.
//! A strict application migrator will reject Runlimit's migration versions as
//! unknown. The first migration creates `runlimit_fixed_windows` in the
//! connection's default schema.
//!
//! [`MIGRATOR`] is the raw bundled migrator with `SQLx`'s strict defaults. It is
//! intended for an exclusively managed migration history and connection. It
//! does not add [`PostgresLimiter::migrate`]'s protection against returning a
//! possibly session-locked connection to a pool after an error or cancellation.
//! Applications that retain a strict host migrator should vendor the bundled
//! Runlimit SQL as application-owned migrations, in order, using
//! [`CREATE_RUNLIMIT_FIXED_WINDOWS_SQL`] and
//! [`SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL`] followed by
//! [`BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL`] instead of invoking either
//! Runlimit migrator against the shared history.
//!
//! # Storage capacity
//!
//! Every counter belongs to one of [`CAPACITY_SHARD_COUNT`] persistent shards.
//! The migration-maintained ledger enforces
//! [`HARD_MAX_ROWS_PER_SHARD`] even for older replicas, while
//! [`PostgresConfig::maximum_rows_per_shard`] lets current replicas fail closed
//! at a lower operational bound. A full shard denies only new storage keys;
//! existing rows remain usable and active rows are never evicted. Expiry alone
//! does not release a row. Capacity becomes reusable only after
//! [`PostgresLimiter::cleanup_expired`] commits its deletion.
//!
//! # Failure semantics
//!
//! After validation, a full [`PostgresAdmissionLimit`] returns [`CheckError::Overloaded`]
//! before pool acquisition. It consumes no quota and creates no reservation.
//! Batches wrap this error in [`BatchCheckError::Check`].
//!
//! Pre-commit database failures and pre-commit timeouts mean the transaction
//! did not commit. A
//! [`CheckError::CommitOutcomeUnknown`] or [`CheckError::CommitTimedOut`] error
//! means `PostgreSQL` may have committed even though the client did not receive
//! confirmation. Fail closed in both cases, and do not blindly retry a check
//! that may already have consumed quota; [`CheckError::consumption`] names the
//! certainty. A decision is always built from the database response before the
//! transaction is finalized, so a malformed response is reported as a
//! pre-commit failure and never as a possibly committed one.
//! Once the database has produced a denial, an explicit rollback failure or
//! deadline cannot replace that valid decision; the connection is discarded so
//! closing it rolls back the non-mutating denied transaction.
//! Dropping a check or cleanup future prevents the backend from reporting its
//! outcome; if cancellation races with commit, callers must likewise treat the
//! outcome as unknown. Prefer this backend's configured acquisition and
//! operation budgets to a shorter outer timeout.
//!
//! The advisory-lock `v1` domain and derivation are a cross-replica protocol.
//! They must not be changed in place: replicas from a rolling deployment must
//! calculate identical lock IDs for the same persistent counter. `PostgreSQL`'s
//! advisory-lock namespace is shared by every application in the same database.
//! An unrelated or deliberately held matching `bigint` lock therefore blocks
//! the affected Runlimit key until the operation deadline; use a trusted
//! database boundary and restrict advisory-lock privileges for unrelated roles.
//! The persisted capacity-shard derivation is likewise a cross-replica
//! protocol: it XORs the leading bytes of the policy fingerprint and opaque
//! subject key. Changing the derivation or shard count requires a new storage
//! protocol and migration.
//!
//! # Integration tests
//!
//! The database tests are opt-in:
//!
//! ```text
//! RUNLIMIT_POSTGRES_TEST_DATABASE_URL=postgresql:///runlimit_test \
//! cargo test -p runlimit-postgres --tests -- --ignored --test-threads=1
//! ```

use std::future::Future;

use runlimit_core::{BatchDecision, Check, Decision, FixedWindowPolicy, Limiter, Observer};
use sqlx::migrate::Migrator;

mod admission;
mod admission_limit;
pub mod attempts;
mod base;
mod gcra;
pub use gcra::{
    CREATE_RUNLIMIT_GCRA_SQL, GCRA_MIGRATOR, INDEX_RUNLIMIT_GCRA_SHARD_EXPIRY_SQL,
    PostgresGcraLimiter,
};
mod config;
mod errors;
mod maintenance;
mod pending;
mod protocol;
mod schema;
mod statements;
mod transaction;

pub use admission_limit::{InvalidAdmissionLimit, PostgresAdmissionLimit};
pub use config::{PostgresConfig, PostgresConfigError};
pub use errors::{
    BatchCheckError, CheckError, CheckPhase, CleanupPhase, MaintenanceError, MigrateError,
    StorageInvariantError,
};
pub use protocol::{CAPACITY_SHARD_COUNT, HARD_MAX_ROWS_PER_SHARD};
pub use schema::{PostgresSchema, PostgresSchemaError, SchemaPolicyError};

use admission::{Admission, BatchSqlInput, batch_decision, run_check_transaction, single_decision};
use base::{BundledHistory, PgLimiterBase};
use maintenance::run_cleanup_transaction;

/// SQL for the immutable `20260723000000_create_runlimit_fixed_windows`
/// migration.
///
/// Strict host migrators can copy this SQL into their application-owned
/// migration stream instead of running [`MIGRATOR`] against a shared
/// `_sqlx_migrations` history. Apply it before
/// [`SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL`].
///
/// Unlike [`PostgresLimiter::migrate`], this does not check or pin the schema: run
/// it on a connection whose `search_path` is the schema the limiters take as
/// their [`PostgresSchema`], then `pg_temp` (for example
/// `SET search_path = "quotas", pg_temp`), so the tables are created where
/// they read.
pub const CREATE_RUNLIMIT_FIXED_WINDOWS_SQL: &str =
    include_str!("../migrations/20260723000000_create_runlimit_fixed_windows.sql");

/// SQL for the additive
/// `20260725000000_set_runlimit_fixed_windows_fillfactor` migration.
///
/// Strict host migrators can copy this SQL into their application-owned
/// migration stream after [`CREATE_RUNLIMIT_FIXED_WINDOWS_SQL`]. The
/// application remains responsible for assigning versions that fit its own
/// migration history. Run it under the same `search_path` as
/// [`CREATE_RUNLIMIT_FIXED_WINDOWS_SQL`].
pub const SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL: &str =
    include_str!("../migrations/20260725000000_set_runlimit_fixed_windows_fillfactor.sql");

/// SQL for the additive
/// `20260726000000_bound_runlimit_fixed_window_cardinality` migration.
///
/// This migration assigns every persisted counter to one of 256 stable
/// capacity shards and installs a trigger-maintained row-count ledger. Apply it
/// after [`SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL`], under the same
/// `search_path` as [`CREATE_RUNLIMIT_FIXED_WINDOWS_SQL`].
pub const BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL: &str =
    include_str!("../migrations/20260726000000_bound_runlimit_fixed_window_cardinality.sql");

/// Raw bundled migrations required by [`PostgresLimiter`].
///
/// This value retains `SQLx`'s strict missing-version behavior and is suitable
/// only for an exclusively managed migration history and connection. For a
/// pooled application that shares `_sqlx_migrations`, prefer
/// [`PostgresLimiter::migrate`] and configure every other participating
/// [`Migrator`] to set [`Migrator::set_ignore_missing`] to `true`.
///
/// Unlike [`PostgresLimiter::migrate`], this does not check or pin the schema: run
/// it on a connection whose `search_path` is the schema the limiters take as
/// their [`PostgresSchema`], then `pg_temp` (for example
/// `SET search_path = "quotas", pg_temp`), so the tables are created where
/// they read.
#[expect(
    clippy::disallowed_types,
    reason = "sqlx::migrate! embeds each migration as a sqlx::SqlStr"
)]
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// A replica-safe rate limiter backed by a `PostgreSQL` pool.
///
/// Cloning this value is cheap because [`sqlx::PgPool`] is internally reference
/// counted.
#[derive(Clone)]
pub struct PostgresLimiter {
    base: PgLimiterBase<dyn Observer>,
}

crate::base::impl_limiter!(PostgresLimiter, Observer);

impl PostgresLimiter {
    /// Applies the bundled Runlimit database migrations.
    ///
    /// Unrelated successful versions in `_sqlx_migrations` are ignored, which
    /// permits a shared migration history only when every other participating
    /// `SQLx` migrator also sets [`Migrator::set_ignore_missing`] to `true`.
    /// Known Runlimit versions still receive `SQLx`'s checksum validation.
    /// Applications that keep a strict host migrator should instead vendor the
    /// bundled SQL into their application-owned migration stream.
    ///
    /// The migration runs in the limiter's [`PostgresSchema`] on one
    /// connection whose session `search_path` names only that schema, so the
    /// tables and the `_sqlx_migrations` history are created there. That
    /// connection is always closed afterwards, never returned to the pool.
    ///
    /// # Errors
    ///
    /// Returns [`MigrateError::InvalidSchema`] when the schema is missing,
    /// lacks `USAGE` or lets `PUBLIC` create in it, and
    /// [`MigrateError::Migration`] when migration metadata cannot be read or
    /// `PostgreSQL` rejects a migration.
    ///
    /// Migration: `migrate` used to return `sqlx::migrate::MigrateError`;
    /// that error is now [`MigrateError::Migration`].
    pub async fn migrate(&self) -> Result<(), MigrateError> {
        self.base.migrate(BundledHistory::FixedWindow).await
    }

    /// Checks and, when allowed, consumes one fixed-window quota.
    /// A denied decision leaves the stored counter unchanged.
    ///
    /// # Errors
    ///
    /// If the configured [`PostgresAdmissionLimit`] is full, the check returns
    /// [`CheckError::Overloaded`] before requesting a pool connection and consumes no quota.
    /// Before commit, pool acquisition and operation deadlines or a `57014` statement
    /// timeout yield [`CheckError::TimedOutBeforeCommit`]. A `55P03` lock timeout retains
    /// its native cause in [`CheckError::DefinitelyNotConsumed`].
    /// [`CheckError::CommitOutcomeUnknown`] and [`CheckError::CommitTimedOut`] mean
    /// quota may have been consumed. See [`CheckError::consumption`].
    pub async fn check(&self, check: &Check<'_>) -> Result<Decision, CheckError> {
        self.base
            .observed_check(check, || {
                self.run_checks(std::slice::from_ref(check), single_decision)
            })
            .await
    }

    /// Atomically checks and consumes every quota in the nonempty `checks`.
    ///
    /// Rows are acquired in a deterministic storage-key order to avoid
    /// deadlocks between overlapping batches. Returned allowed decisions retain
    /// the caller's input order. An empty batch, repeated occurrences of the
    /// same storage key, and mixed quota modes are rejected before a
    /// connection is acquired.
    ///
    /// New keys lock their capacity-ledger rows in shard order. If the earliest
    /// caller-ordered failure is the configured shard bound, the batch returns
    /// [`runlimit_core::Denial::StorageCapacity`] with no retry delay and
    /// changes neither quota nor storage. Existing and expired target rows
    /// need no new slot.
    ///
    /// If any check is denied, the backend attempts an explicit rollback and
    /// the returned denial index is the earliest denied item in caller order.
    /// A rollback error or deadline does not replace the denial because no
    /// counter was changed; instead, the connection is discarded so socket
    /// closure rolls the transaction back.
    ///
    /// # Errors
    ///
    /// Invalid batches return [`BatchCheckError::InvalidBatch`] without consuming quota.
    /// [`BatchCheckError::Check`] wraps database errors or [`CheckError::Overloaded`].
    /// Overload occurs locally before pool acquisition and consumes no quota.
    pub async fn check_all(&self, checks: &[Check<'_>]) -> Result<BatchDecision, BatchCheckError> {
        self.base
            .observed_batch(checks, || {
                self.run_checks(checks, |admission| batch_decision(checks.len(), admission))
            })
            .await
    }

    async fn run_checks<D>(
        &self,
        checks: &[Check<'_>],
        build: impl FnOnce(Admission) -> Result<D, CheckError>,
    ) -> Result<D, CheckError> {
        let input = BatchSqlInput::from_checks(checks);
        let mut connection = self.base.check_connection().await?;
        let result = run_check_transaction(
            &mut connection,
            &input,
            checks,
            self.base.config().maximum_rows_per_shard(),
            build,
        )
        .await;
        connection.finish(result)
    }

    /// Deletes at most `maximum_rows` expired windows and releases their
    /// capacity-ledger slots in the same transaction.
    ///
    /// Cleanup uses `FOR UPDATE SKIP LOCKED`, so it does not wait behind active
    /// checks and cannot remove a row concurrently being renewed. A zero limit
    /// performs no database work.
    ///
    /// # Errors
    ///
    /// Returns an error if `PostgreSQL` rejects the maintenance transaction or
    /// if either [`PostgresConfig::pool_acquire_timeout`] or the fresh
    /// [`PostgresConfig::operation_timeout`] budget is exceeded. A commit error
    /// or commit timeout means rows may have been removed; inspect
    /// [`MaintenanceError::may_have_removed_rows`]. Cleanup only targets
    /// already-expired rows and never consumes quota.
    pub async fn cleanup_expired(&self, maximum_rows: u32) -> Result<u64, MaintenanceError> {
        self.base
            .observed_cleanup(maximum_rows, run_cleanup_transaction)
            .await
    }
}

impl Limiter for PostgresLimiter {
    type Policy = FixedWindowPolicy;
    type CheckError = CheckError;
    type CheckAllError = BatchCheckError;

    fn check(
        &self,
        check: &Check<'_>,
    ) -> impl Future<Output = Result<Decision, Self::CheckError>> + Send {
        PostgresLimiter::check(self, check)
    }

    fn check_all(
        &self,
        checks: &[Check<'_>],
    ) -> impl Future<Output = Result<BatchDecision, Self::CheckAllError>> + Send {
        PostgresLimiter::check_all(self, checks)
    }
}

#[cfg(test)]
fn lazy_pool() -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://runlimit:runlimit@127.0.0.1:1/runlimit")
        .expect("syntactically valid database URL")
}

#[cfg(test)]
#[path = "../tests/support/observer.rs"]
mod test_observer;
#[cfg(test)]
mod tests;
