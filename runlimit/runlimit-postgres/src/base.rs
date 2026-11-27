//! The pool, runtime bounds and observer every `PostgreSQL` limiter owns, and
//! the one way each of them migrates, reaches a connection and reports. Both
//! quota limiters also time, validate, clean up and observe through the
//! wrappers here rather than through copies of their own.

use std::{
    fmt,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use runlimit_core::{
    AdmissionObservation, BatchDecision, Check, CleanupObservation, CleanupOutcome, Decision,
    Observation, Observer, RateLimitPolicy, observe_safely, validate_batch,
};
use sqlx::{PgPool, migrate::Migrator};

use crate::{
    BatchCheckError, CheckError, MaintenanceError, MigrateError, PostgresConfig, PostgresSchema,
    transaction::{
        self, BoundedConnection, ConnectionCancellationGuard, ConnectionOutcome, Maintenance,
        SchemaCheck,
    },
};

/// The state shared by every limiter, generic over its observer trait object.
pub(crate) struct PgLimiterBase<O: ?Sized> {
    pool: PgPool,
    schema: PostgresSchema,
    config: PostgresConfig,
    observer: Option<Arc<O>>,
}

impl<O: ?Sized> Clone for PgLimiterBase<O> {
    fn clone(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            schema: self.schema.clone(),
            config: self.config,
            observer: self.observer.clone(),
        }
    }
}

impl<O: ?Sized> PgLimiterBase<O> {
    pub(crate) const fn new(pool: PgPool, schema: PostgresSchema) -> Self {
        Self {
            pool,
            schema,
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
    /// One acquired connection first checks the schema and pins its
    /// session's `search_path` to it, so the migrator, its history table and
    /// every migration resolve names only in `pg_catalog` and the schema. A
    /// fresh migrator over the bundled migrations runs on that connection,
    /// so only published SQL runs, under the default history table. The
    /// connection is then always closed rather than returned to the pool: its
    /// session keeps the pinned path and, after an error or cancellation, may
    /// hold the migrator's session-scoped lock.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place the bundled migrations run"
    )]
    pub(crate) async fn migrate(&self, history: BundledHistory) -> Result<(), MigrateError> {
        let bundled = match history {
            BundledHistory::FixedWindow => &crate::MIGRATOR,
            BundledHistory::Gcra => &crate::GCRA_MIGRATOR,
            BundledHistory::Attempts => &crate::attempts::ATTEMPTS_MIGRATOR,
        };
        let mut connection = ConnectionCancellationGuard::new(self.pool.acquire().await?);
        match transaction::pin_session(connection.connection(), &self.schema).await? {
            SchemaCheck::Pinned => {}
            SchemaCheck::Refused(error) => return Err(MigrateError::InvalidSchema(error)),
            SchemaCheck::NotPinned => {
                return Err(sqlx::Error::Protocol(
                    "pinning the limiter schema's search_path returned another value".into(),
                )
                .into());
            }
        }
        let mut migrator = Migrator::with_migrations(bundled.iter().cloned().collect());
        migrator.set_ignore_missing(true);
        let result = migrator
            .run_direct(None, &mut **connection.connection(), false)
            .await;
        connection.release(ConnectionOutcome::MustClose(
            result.map_err(MigrateError::from),
        ))
    }

    pub(crate) async fn check_connection(
        &self,
    ) -> Result<BoundedConnection<transaction::Check>, CheckError> {
        BoundedConnection::acquire(&self.pool, self.config, self.schema.clone()).await
    }

    /// Runs one bounded cleanup `transaction` that removes at most
    /// `maximum_rows` rows. A zero limit performs no database work.
    async fn cleanup(
        &self,
        maximum_rows: u32,
        transaction: impl AsyncFnOnce(
            &mut BoundedConnection<Maintenance>,
            u32,
        ) -> Result<u64, ConnectionOutcome<MaintenanceError>>,
    ) -> Result<u64, MaintenanceError> {
        if maximum_rows == 0 {
            return Ok(0);
        }
        let mut connection =
            BoundedConnection::<Maintenance>::acquire(&self.pool, self.config, self.schema.clone())
                .await?;
        let result = transaction(&mut connection, maximum_rows).await;
        connection.finish(result.map(ConnectionOutcome::Reusable))
    }
}

/// The migration histories this crate publishes, the only ones
/// [`PgLimiterBase::migrate`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BundledHistory {
    FixedWindow,
    Gcra,
    Attempts,
}

/// Quota limiters report through the backend-neutral [`Observer`]. Callbacks
/// run only after the operation has released its connection.
///
/// The `observed_*` wrappers are the one timing and reporting path of both
/// quota limiters: each measures wall-clock time around the whole operation,
/// connection acquisition included, and reports its result once. Each takes
/// the operation as a function and builds its future inside, so a caller's
/// future holds the admission state machine once rather than also keeping
/// the moved-in argument.
impl PgLimiterBase<dyn Observer> {
    /// Runs one check's `admission` and reports it.
    pub(crate) async fn observed_check<P: RateLimitPolicy + ?Sized, F>(
        &self,
        check: &Check<'_, P>,
        admission: impl FnOnce() -> F,
    ) -> Result<Decision, CheckError>
    where
        F: Future<Output = Result<Decision, CheckError>>,
    {
        let started = Instant::now();
        let result = admission().await;
        self.observe_check(check, &result, started.elapsed());
        result
    }

    /// Validates `checks`, builds and runs the batch's `admission` only when
    /// they form a valid batch, and reports the batch either way. A rejected
    /// batch never calls `admission`, so it never acquires a connection.
    pub(crate) async fn observed_batch<P: RateLimitPolicy, F>(
        &self,
        checks: &[Check<'_, P>],
        admission: impl FnOnce() -> F,
    ) -> Result<BatchDecision, BatchCheckError>
    where
        F: Future<Output = Result<BatchDecision, CheckError>>,
    {
        let started = Instant::now();
        let result = match validate_batch(checks, self.config.max_batch_size()) {
            Ok(()) => admission().await.map_err(BatchCheckError::from),
            Err(error) => Err(error.into()),
        };
        self.observe_batch(checks, &result, started.elapsed());
        result
    }

    /// Runs one bounded cleanup `transaction` that removes at most
    /// `maximum_rows` rows, and reports it. A zero limit performs no database
    /// work and is reported as confirmed with nothing removed.
    pub(crate) async fn observed_cleanup(
        &self,
        maximum_rows: u32,
        transaction: impl AsyncFnOnce(
            &mut BoundedConnection<Maintenance>,
            u32,
        ) -> Result<u64, ConnectionOutcome<MaintenanceError>>,
    ) -> Result<u64, MaintenanceError> {
        let started = Instant::now();
        let result = self.cleanup(maximum_rows, transaction).await;
        self.observe_cleanup(maximum_rows, &result, started.elapsed());
        result
    }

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
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use runlimit_core::{BatchError, Observation, Observer};
    use sqlx::postgres::PgPoolOptions;

    use crate::{
        BatchCheckError, PostgresConfig, PostgresGcraLimiter, PostgresLimiter,
        attempts::PostgresAttemptLimiter,
    };

    #[derive(Default)]
    struct RecordingObserver(Mutex<Vec<String>>);

    impl Observer for RecordingObserver {
        fn observe(&self, observation: &Observation<'_>) {
            let entry = match observation {
                Observation::Admission(admission) => {
                    format!("{:?} {:?}", admission.outcome(), admission.consumption())
                }
                Observation::Cleanup(cleanup) => {
                    format!("cleanup {} {:?}", cleanup.requested(), cleanup.outcome())
                }
                Observation::Capacity(_) => "capacity".to_owned(),
            };
            self.0.lock().unwrap().push(entry);
        }
    }

    // The pool points at a closed port, so either path reaching for a
    // connection would fail instead of returning these results.
    #[tokio::test]
    async fn both_quota_limiters_validate_skip_and_observe_through_one_path() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgresql://runlimit:runlimit@127.0.0.1:1/runlimit")
            .expect("syntactically valid database URL");
        let fixed_window_observer = Arc::new(RecordingObserver::default());
        let gcra_observer = Arc::new(RecordingObserver::default());
        let fixed_window = PostgresLimiter::new(pool.clone(), crate::schema::unit_test_schema())
            .with_observer(fixed_window_observer.clone());
        let gcra = PostgresGcraLimiter::new(pool, crate::schema::unit_test_schema())
            .with_observer(gcra_observer.clone());

        assert!(matches!(
            fixed_window.check_all(&[]).await,
            Err(BatchCheckError::InvalidBatch(BatchError::EmptyBatch))
        ));
        assert!(matches!(
            gcra.check_all(&[]).await,
            Err(BatchCheckError::InvalidBatch(BatchError::EmptyBatch))
        ));
        assert_eq!(fixed_window.cleanup_expired(0).await.unwrap(), 0);
        assert_eq!(gcra.cleanup_expired(0).await.unwrap(), 0);

        let observed = fixed_window_observer.0.lock().unwrap().clone();
        assert_eq!(
            observed,
            ["Failed NotConsumed", "cleanup 0 Confirmed { removed: 0 }"]
        );
        assert_eq!(*gcra_observer.0.lock().unwrap(), observed);
    }

    /// An admission whose future is large and holds its state across an
    /// await.
    async fn large_admission<T>(outcome: T) -> T {
        let state = [7_u8; 4096];
        tokio::task::yield_now().await;
        std::hint::black_box(&state);
        outcome
    }

    // Each wrapper builds the admission future inside itself, so its own
    // future holds that state machine once instead of also keeping a moved-in
    // copy, which once doubled every check future past Tokio's boxing size.
    #[tokio::test]
    async fn the_observed_wrappers_hold_the_admission_future_once() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgresql://runlimit:runlimit@127.0.0.1:1/runlimit")
            .expect("syntactically valid database URL");
        let base =
            super::PgLimiterBase::<dyn Observer>::new(pool, crate::schema::unit_test_schema());
        let hasher = runlimit_core::KeyHasher::new([1; 32]).expect("valid test secret");
        let policy = runlimit_core::FixedWindowPolicy::new(
            runlimit_core::PolicyId::new("size").expect("valid policy id"),
            runlimit_core::ScopeId::new("subject").expect("valid scope id"),
            1,
            Duration::from_secs(1),
        )
        .expect("valid policy");
        let check = runlimit_core::Check::new(hasher.hash_for(&policy, "subject"));
        let checks = [runlimit_core::Check::new(
            hasher.hash_for(&policy, "subject"),
        )];
        let error = || crate::CheckError::storage_invariant("never run");
        let inner = std::mem::size_of_val(&large_admission(Err::<(), _>(error())));
        let check_size =
            std::mem::size_of_val(&base.observed_check(&check, || large_admission(Err(error()))));
        let batch_size =
            std::mem::size_of_val(&base.observed_batch(&checks, || large_admission(Err(error()))));
        for (name, size) in [("check", check_size), ("batch", batch_size)] {
            assert!(
                size < inner + 1024,
                "observed_{name} future is {size} bytes around a {inner}-byte admission"
            );
        }
    }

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
