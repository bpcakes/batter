//! Replica-safe `PostgreSQL` storage for [`PostgresLimiter`], [`PostgresGcraLimiter`] and
//! [`attempts::PostgresAttemptLimiter`]. Run the chosen limiter's migrations before use.
//! Local overload consumes no quota. For uncertain commits, check [`CheckError::consumption`].
//!
//! ```text
//! RUNLIMIT_POSTGRES_TEST_DATABASE_URL=postgresql:///runlimit_test \
//! cargo test -p runlimit-postgres --tests -- --ignored --test-threads=1
//! ```

use runlimit_core::{BatchDecision, Check, Decision, FixedWindowPolicy, Observer};
use sqlx::migrate::Migrator;

mod admission;
mod admission_limit;
pub mod attempts;
mod base;
mod gcra;
pub use gcra::{
    ADMIT_RUNLIMIT_GCRA_SQL, CREATE_RUNLIMIT_GCRA_SQL, GCRA_MIGRATOR,
    INDEX_RUNLIMIT_GCRA_SHARD_EXPIRY_SQL, PostgresGcraLimiter,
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
use maintenance::Maintenance;

/// Initial fixed-window migration SQL; apply before
/// [`SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL`] under [`PostgresSchema`], `pg_temp`.
pub const CREATE_RUNLIMIT_FIXED_WINDOWS_SQL: &str =
    include_str!("../migrations/20260723000000_create_runlimit_fixed_windows.sql");

/// Additive fillfactor migration SQL; apply after [`CREATE_RUNLIMIT_FIXED_WINDOWS_SQL`]
/// under the same `search_path`.
pub const SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL: &str =
    include_str!("../migrations/20260725000000_set_runlimit_fixed_windows_fillfactor.sql");

/// Additive cardinality-ledger migration SQL; apply after
/// [`SET_RUNLIMIT_FIXED_WINDOWS_FILLFACTOR_SQL`] under the same `search_path`.
pub const BOUND_RUNLIMIT_FIXED_WINDOW_CARDINALITY_SQL: &str =
    include_str!("../migrations/20260726000000_bound_runlimit_fixed_window_cardinality.sql");

/// Raw [`PostgresLimiter`] migrator with `SQLx` defaults; prefer
/// [`PostgresLimiter::migrate`]. Run with `search_path` set to [`PostgresSchema`], `pg_temp`.
#[expect(
    clippy::disallowed_types,
    reason = "sqlx::migrate! embeds each migration as a sqlx::SqlStr"
)]
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// Replica-safe fixed-window limiter. Clones share the same [`sqlx::PgPool`].
#[derive(Clone)]
pub struct PostgresLimiter {
    base: PgLimiterBase<dyn Observer>,
}

crate::base::impl_limiter!(PostgresLimiter, Observer, FixedWindowPolicy);

impl PostgresLimiter {
    /// Applies Runlimit migrations on a connection pinned to [`PostgresSchema`] and closes it.
    /// Known versions receive checksum validation. All migrators sharing the history must
    /// enable [`Migrator::set_ignore_missing`]. Strict applications can vendor the SQL instead.
    ///
    /// # Errors
    ///
    /// Returns [`MigrateError::InvalidSchema`] or [`MigrateError::Migration`] on failure.
    pub async fn migrate(&self) -> Result<(), MigrateError> {
        self.base.migrate(BundledHistory::FixedWindow).await
    }

    /// Checks and, when allowed, consumes one fixed-window quota.
    /// A denial is `Ok` and leaves the stored counter unchanged; enforce the [`Decision`].
    ///
    /// # Errors
    ///
    /// Local overload occurs before pool acquisition and consumes no quota. Pre-commit failures
    /// also leave quota untouched. Commit failures or timeouts may consume quota.
    /// See [`CheckError::consumption`] for the outcome.
    pub async fn check(&self, check: &Check<'_>) -> Result<Decision, CheckError> {
        self.base
            .observed_check(check, || {
                self.run_checks(std::slice::from_ref(check), single_decision)
            })
            .await
    }

    /// Atomically checks and consumes every quota in nonempty `checks`, preserving input order.
    /// A denial is `Ok`; inspect the [`BatchDecision`].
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

    /// Deletes up to `maximum_rows` expired windows, skipping locked rows (no-op if zero).
    ///
    /// # Errors
    ///
    /// Inspect [`MaintenanceError::may_have_removed_rows`] on commit errors.
    pub async fn cleanup_expired(&self, maximum_rows: u32) -> Result<u64, MaintenanceError> {
        self.base
            .observed_cleanup(maximum_rows, Maintenance::FixedWindow)
            .await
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
