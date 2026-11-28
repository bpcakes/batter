//! The pool, runtime bounds and observer every `PostgreSQL` limiter owns, and
//! the one way each of them migrates, reaches a connection and reports.

use std::{fmt, sync::Arc, time::Duration};

use runlimit_core::{
    AdmissionObservation, BatchDecision, Check, CleanupObservation, CleanupOutcome, Decision,
    Observation, Observer, RateLimitPolicy, observe_safely,
};
use sqlx::{PgPool, migrate::Migrator};

use crate::{
    BatchCheckError, CheckError, MaintenanceError, MigrateError, PostgresConfig, PostgresSchema,
    transaction::{
        self, BoundedConnection, Confirmation, ConnectionCancellationGuard, ConnectionOutcome,
        Pinning,
    },
};

/// The state shared by every limiter, generic over its observer trait object.
pub(crate) struct PgLimiterBase<O: ?Sized> {
    pool: PgPool,
    schema: PostgresSchema,
    history: BundledHistory,
    config: PostgresConfig,
    observer: Option<Arc<O>>,
}

impl<O: ?Sized> Clone for PgLimiterBase<O> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            schema: self.schema.clone(),
            history: self.history,
            config: self.config,
            observer: self.observer.clone(),
        }
    }
}

impl<O: ?Sized> PgLimiterBase<O> {
    pub(crate) const fn new(pool: PgPool, schema: PostgresSchema, history: BundledHistory) -> Self {
        Self {
            pool,
            schema,
            history,
            config: PostgresConfig::new(),
            observer: None,
        }
    }

    pub(crate) const fn set_config(&mut self, config: PostgresConfig) {
        self.config = config;
    }

    pub(crate) fn set_observer(&mut self, observer: Arc<O>) {
        self.observer = Some(observer);
    }

    pub(crate) const fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(crate) const fn config(&self) -> PostgresConfig {
        self.config
    }

    pub(crate) const fn schema(&self) -> &PostgresSchema {
        &self.schema
    }

    pub(crate) fn observer(&self) -> Option<&O> {
        self.observer.as_deref()
    }

    /// Formats the limiter called `name`. The observer is reported only as
    /// present or absent, so the output is marked non-exhaustive.
    pub(crate) fn fmt_debug(&self, name: &str, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct(name)
            .field("pool", &self.pool)
            .field("schema", &self.schema)
            .field("config", &self.config)
            .field("has_observer", &self.observer.is_some())
            .finish_non_exhaustive()
    }

    /// Applies one bundled migration `history`, ignoring unrelated versions
    /// in a shared history, in the limiter's schema.
    ///
    /// One acquired connection first discards its temporary objects, checks
    /// the schema and sets its session's `search_path` to the schema alone, so
    /// the migrator, its history table and every migration resolve and create
    /// names only in `pg_catalog` and the schema. It then waits for `SQLx`'s
    /// migration lock and confirms that the schema of that name is still the
    /// one checked before any DDL runs. A fresh migrator over the bundled
    /// migrations runs on that connection without locking again, so only
    /// published SQL runs, under the default history table. It releases every
    /// session-level advisory lock of the connection before returning, holds
    /// an earlier borrower left included, and the connection is then always
    /// closed rather than returned to the pool, since its session keeps the
    /// pinned path.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place the bundled migrations run"
    )]
    pub(crate) async fn migrate(&self) -> Result<(), MigrateError> {
        let bundled = match self.history {
            BundledHistory::FixedWindow => &crate::MIGRATOR,
            BundledHistory::Gcra => &crate::GCRA_MIGRATOR,
            BundledHistory::Attempts => &crate::attempts::ATTEMPTS_MIGRATOR,
        };
        let mut connection = ConnectionCancellationGuard::new(self.pool.acquire().await?);
        // A pooled session may hold session advisory locks an earlier borrower
        // left, SQLx's migration lock among them, and those are reentrant:
        // release every one before any other statement, so no exit leaves
        // another migrator waiting on this session until its close runs on a
        // background task. The session closes afterwards anyway.
        transaction::unlock_all(connection.connection()).await?;
        // It may also hold temporary objects, which PostgreSQL would search
        // ahead of the catalog for type and relation names.
        transaction::discard_temp(connection.connection()).await?;
        // The session's path is the schema alone, so if the schema
        // disappears while the migrator waits for its lock, PostgreSQL has
        // nowhere to create objects and fails instead of using `pg_temp`.
        let pinned = match transaction::pin(
            &mut **connection.connection(),
            &self.schema,
            self.schema.quoted(),
            self.history.tables(),
            transaction::PinScope::Session,
        )
        .await?
        {
            Pinning::Pinned(pinned) => pinned,
            Pinning::Refused(error) => return Err(MigrateError::InvalidSchema(error)),
            Pinning::NotPinned => {
                return Err(sqlx::Error::Protocol(
                    "pinning the limiter schema's search_path returned another value".into(),
                )
                .into());
            }
        };
        // Wait for SQLx's migration lock here, then confirm that the schema of
        // that name is still the one checked before any DDL runs; the
        // migrator then runs without taking the lock again.
        sqlx::migrate::Migrate::lock(&mut **connection.connection()).await?;
        let result = match transaction::confirm(&mut **connection.connection(), &pinned).await {
            Ok(Confirmation::Confirmed) => {
                let mut migrator = Migrator::with_migrations(bundled.iter().cloned().collect());
                migrator.set_ignore_missing(true);
                migrator.set_locking(false);
                migrator
                    .run_direct(None, &mut **connection.connection(), false)
                    .await
                    .map_err(MigrateError::from)
            }
            Ok(Confirmation::Refused(_) | Confirmation::Drifted) => {
                Err(MigrateError::SchemaChanged)
            }
            Err(error) => Err(error.into()),
        };
        // Release SQLx's session lock before reporting, rather than leaving it
        // to the connection's close, which runs on a background task: another
        // migrator must not wait on a migration that already returned. Session
        // advisory locks are reentrant, so release every hold, any an earlier
        // borrower left on this session included; the session closes anyway.
        let unlocked = transaction::unlock_all(connection.connection())
            .await
            .map_err(sqlx::migrate::MigrateError::Execute);
        let result = match (result, unlocked) {
            (result, Ok(())) => result,
            (result, Err(unlock)) => Err(MigrateError::LockNotReleased {
                migration: result.err().map(Box::new),
                unlock,
            }),
        };
        connection.release(ConnectionOutcome::MustClose(result))
    }

    pub(crate) async fn check_connection(
        &self,
    ) -> Result<BoundedConnection<transaction::Check>, CheckError> {
        BoundedConnection::acquire(
            &self.pool,
            self.config,
            self.schema.clone(),
            self.history.tables(),
        )
        .await
    }

    /// A check connection to another limiter's store, for a completion that
    /// takes its store from its receipt.
    pub(crate) async fn check_connection_in(
        &self,
        pool: &PgPool,
        schema: &PostgresSchema,
    ) -> Result<BoundedConnection<transaction::Check>, CheckError> {
        BoundedConnection::acquire(pool, self.config, schema.clone(), self.history.tables()).await
    }

    pub(crate) async fn maintenance_connection(
        &self,
    ) -> Result<BoundedConnection<transaction::Maintenance>, MaintenanceError> {
        BoundedConnection::acquire(
            &self.pool,
            self.config,
            self.schema.clone(),
            self.history.tables(),
        )
        .await
    }
}

/// The migration histories this crate publishes, the only ones
/// [`PgLimiterBase::migrate`] runs.
#[derive(Clone, Copy, Debug)]
pub(crate) enum BundledHistory {
    FixedWindow,
    Gcra,
    Attempts,
}

impl BundledHistory {
    /// The tables this history installs, which every one of its limiter's
    /// transactions requires in the limiter's schema.
    pub(crate) const fn tables(self) -> &'static [&'static str] {
        match self {
            Self::FixedWindow => &["runlimit_fixed_windows", "runlimit_capacity_shards"],
            Self::Gcra => &["runlimit_gcra", "runlimit_gcra_shards"],
            Self::Attempts => &["runlimit_attempts"],
        }
    }
}

/// Quota limiters report through the backend-neutral [`Observer`]. Callbacks
/// run only after the operation has released its connection.
impl PgLimiterBase<dyn Observer> {
    pub(crate) fn observe_check<P: RateLimitPolicy + ?Sized>(
        &self,
        check: &Check<'_, P>,
        result: &Result<Decision, CheckError>,
        elapsed: Duration,
    ) {
        let Some(observer) = self.observer() else {
            return;
        };
        let admission = match result {
            Ok(decision) => AdmissionObservation::from_check(check, decision, elapsed),
            Err(error) => AdmissionObservation::failed_check(check, error.consumption(), elapsed),
        };
        observe_safely(observer, &Observation::Admission(admission));
    }

    pub(crate) fn observe_batch<P: RateLimitPolicy + ?Sized>(
        &self,
        checks: &[Check<'_, P>],
        result: &Result<BatchDecision, BatchCheckError>,
        elapsed: Duration,
    ) {
        let Some(observer) = self.observer() else {
            return;
        };
        let admission = match result {
            Ok(decision) => AdmissionObservation::from_batch(checks, decision, elapsed),
            Err(error) => AdmissionObservation::failed_batch(checks, error.consumption(), elapsed),
        };
        observe_safely(observer, &Observation::Admission(admission));
    }

    pub(crate) fn observe_cleanup(
        &self,
        requested: u32,
        result: &Result<u64, MaintenanceError>,
        elapsed: Duration,
    ) {
        let Some(observer) = self.observer() else {
            return;
        };
        let requested = usize::try_from(requested).unwrap_or(usize::MAX);
        let outcome = match result {
            Ok(removed) => CleanupOutcome::Confirmed { removed: *removed },
            Err(error) if error.may_have_removed_rows() => CleanupOutcome::Unknown,
            Err(_) => CleanupOutcome::NoEffect,
        };
        observe_safely(
            observer,
            &Observation::Cleanup(CleanupObservation::new(requested, outcome, elapsed)),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::postgres::PgPoolOptions;

    use crate::{
        PostgresConfig, PostgresGcraLimiter, PostgresLimiter, attempts::PostgresAttemptLimiter,
    };

    #[tokio::test]
    async fn every_limiter_exposes_the_same_shell() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgresql://runlimit:runlimit@127.0.0.1:1/runlimit")
            .expect("syntactically valid database URL");
        let config = PostgresConfig::new()
            .with_operation_timeout(Duration::from_secs(7))
            .expect("valid operation timeout");

        let fixed_window = PostgresLimiter::new(pool.clone(), crate::schema::unit_test_schema())
            .with_config(config);
        let gcra = PostgresGcraLimiter::new(pool.clone(), crate::schema::unit_test_schema())
            .with_config(config);
        let attempts = PostgresAttemptLimiter::new(pool, crate::schema::unit_test_schema())
            .with_config(config);

        assert_eq!(fixed_window.config(), config);
        assert_eq!(gcra.config(), config);
        assert_eq!(attempts.config(), config);
        for (name, debug) in [
            ("PostgresLimiter", format!("{fixed_window:?}")),
            ("PostgresGcraLimiter", format!("{gcra:?}")),
            ("PostgresAttemptLimiter", format!("{attempts:?}")),
        ] {
            assert!(debug.starts_with(&format!("{name} {{ pool: ")), "{debug}");
            assert!(debug.ends_with("has_observer: false, .. }"), "{debug}");
        }
    }
}
