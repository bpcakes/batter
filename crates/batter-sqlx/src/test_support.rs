//! Opt-in SQLx test fixture ownership for an externally managed PostgreSQL harness.
//! Prefer [`FixtureSuite::start`] for automatic lease and producer cleanup; callers own
//! server shutdown and external role lifecycles (see [`SessionObserver`] for quiescence).
//!
//! ```no_run
//! use batter_sqlx::test_support::{ConnectionPlan, FixtureSuite, FixtureError};
//! use sqlx::postgres::PgPoolOptions;
//! # async fn example(suite: FixtureSuite) -> Result<(), Box<dyn std::error::Error>> {
//! let run = suite.start(|scope| Box::pin(async move {
//!     let plan = ConnectionPlan::new(vec![PgPoolOptions::new().max_connections(1)], 0)?;
//!     let fixture = scope.empty(&plan).await?;
//!     sqlx::query("SELECT 1").execute(&fixture.pools()[0]).await.map_err(FixtureError::Observe)?;
//!     Ok::<_, FixtureError>(())
//! }));
//! let report = run.into_report().await?;
//! report.into_result()?;
//! # Ok(()) }
//! ```

mod acquisition;
mod plan;
mod report;
mod runner;
mod sessions;
mod template;
mod verification;

pub use plan::{
    AmbientHostAddress, ConnectionPlan, LeaseDatabaseMismatch, PlanDeclaration, PlannedPool,
    PoolKey,
};
pub use sessions::{CleanupPhase, DatabaseProgress, SessionObserver};
pub use template::{FixtureTemplate, TemplateTarget};

/// Low-level fixture escape hatches for custom template clients. Prefer
/// [`TemplateTarget::executor`] and [`TemplateTarget::migrate`] on the
/// canonical path.
pub mod low_level {
    pub use super::template::template_connect_options;
}

pub use report::{
    AcquisitionFailure, BodyFailure, DatabaseCleanup, FixtureReport, FixtureReportRef,
};
pub use runner::{FixtureBody, FixtureDatabase, FixtureRun, FixtureScope};
pub use verification::{
    VerificationLedgerPause, pause_next_verification_ledger_history,
    pause_next_verification_ledger_lock,
};

use std::{fmt, sync::Arc, time::Duration};

use batter_test_support::{TestFailure, finish};
use postgres_test_harness::{
    BoxError, DatabaseLease, FingerprintBuilder, PostgresHarness, TemplateSpec,
};
use sqlx::{PgConnection, PgPool};
pub(crate) use verification::{
    pause_after_verification_ledger_lock, pause_before_verification_ledger_history,
};

/// One ordered migration input; the consumer must execute the declared content.
pub struct MigrationInput<'a> {
    /// Stable migration identity within its bundle.
    pub identity: &'a str,
    /// Migration kind (for example `up` or `simple`).
    pub kind: &'a str,
    /// Exact SQL bytes; filenames alone are insufficient.
    pub sql: &'a [u8],
}

/// An ordered migration bundle, with stable identity and ordered contents.
pub struct MigrationBundle<'a> {
    /// Stable bundle identity.
    pub identity: &'a str,
    /// Migrations in their execution order.
    pub migrations: &'a [MigrationInput<'a>],
}

/// Compute a `TemplateSpec` fingerprint over ordered migration bundles and
/// `setup_revision`; bump `setup_revision` whenever non-SQL initialization changes.
pub fn template_spec(bundles: &[MigrationBundle<'_>], setup_revision: &str) -> TemplateSpec {
    let mut fingerprint =
        FingerprintBuilder::new("batter-sqlx-fixture-v1").add("setup-revision", setup_revision);
    for bundle in bundles {
        fingerprint = fingerprint.add("bundle", bundle.identity);
        for migration in bundle.migrations {
            fingerprint = fingerprint
                .add("migration", migration.identity)
                .add("kind", migration.kind)
                .add("sql", migration.sql);
        }
        fingerprint = fingerprint.add("end-bundle", b"");
    }
    TemplateSpec::new(fingerprint.finish())
}

/// Native causes remain inspectable; formatting never emits their contents.
pub enum FixtureError {
    /// An empty, overflowing or over-budget connection declaration.
    InvalidBudget,
    /// A single run requested more leases than can coexist in its harness.
    BatchCapacity,
    /// The template was not retained by this suite.
    UnknownTemplate,
    /// Upstream acquisition, template or cleanup failure.
    Harness(postgres_test_harness::Error),
    /// Owned producer failed; the same native cause is retained in the run report.
    Acquisition(Arc<postgres_test_harness::Error>),
    /// Producer stopped before delivery. Its native join failure is in the report.
    AcquisitionStopped,
    /// Pool configuration or connectivity check failed while resources remain registered for
    /// cleanup; inspect the final `FixtureReport` for retained causes and cleanup outcomes.
    PoolAcquire(Arc<sqlx::Error>),
    /// Low-level pool configuration or connectivity failure after all opened pools
    /// closed and lease cleanup was awaited. `None` means that cleanup succeeded.
    Connect {
        /// SQLx-typed cause, with the same scope as [`Self::PoolAcquire`].
        source: sqlx::Error,
        /// Cleanup also failed after all opened pools were closed.
        cleanup: Option<postgres_test_harness::Error>,
    },
    /// PostgreSQL observation failed.
    Observe(sqlx::Error),
    /// Waiter/blocker relation or session absence was not observed within the timeout;
    /// for session absence, the database lease stays pending until recovery.
    ObservationTimeout,
    /// Observer targets the disposable database or cannot see that database.
    ObservationTarget,
}

impl fmt::Display for FixtureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BatchCapacity => "fixture batch exceeds simultaneous lease capacity",
            Self::InvalidBudget => "invalid fixture connection budget",
            Self::UnknownTemplate => "template does not belong to this fixture suite",
            Self::Harness(_) => "fixture harness failed",
            Self::Acquisition(_) => "fixture acquisition producer failed",
            Self::AcquisitionStopped => "fixture acquisition producer stopped before delivery",
            Self::PoolAcquire(_) => "fixture pool acquisition failed; driver cleanup pending",
            Self::Connect {
                cleanup: Some(_), ..
            } => "fixture pool acquisition and cleanup failed",
            Self::Connect { .. } => "fixture pool acquisition failed",
            Self::Observe(_) => "fixture PostgreSQL observation failed",
            Self::ObservationTarget => "fixture observation target is invalid",
            Self::ObservationTimeout => "fixture PostgreSQL observation timed out",
        })
    }
}
impl fmt::Debug for FixtureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for FixtureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Harness(error) => Some(error),
            Self::Acquisition(error) => Some(error.as_ref()),
            Self::PoolAcquire(error) => Some(error.as_ref()),
            Self::Connect { source, .. } | Self::Observe(source) => Some(source),
            _ => None,
        }
    }
}

/// Runtime-local fixture suite retaining upstream template handles; the caller owns
/// server shutdown, and cloned harnesses share native admission capacity.
pub struct FixtureSuite {
    harness: PostgresHarness,
    templates: template::TemplateRegistry,
    observer: Option<SessionObserver>,
}

impl FixtureSuite {
    /// Adopt a configured, started harness. Environment parsing stays in consumers.
    pub fn new(harness: PostgresHarness) -> Self {
        Self {
            harness,
            templates: template::TemplateRegistry::default(),
            observer: None,
        }
    }

    /// Require [`SessionObserver`] session-absence verification before owned-run lease cleanup
    /// (does not apply to manual `empty` or `DatabaseFixture::finish`).
    pub fn with_session_observer(mut self, observer: SessionObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Retains a template and closes its pool on return or panic. For deferred cleanup on
    /// panic or cancellation, prefer [`FixtureScope::template`] inside [`Self::start`].
    pub async fn template(
        &mut self,
        spec: TemplateSpec,
        initializer: impl AsyncFnOnce(&TemplateTarget) -> Result<(), BoxError>,
    ) -> Result<FixtureTemplate, FixtureError> {
        plan::reject_ambient_hostaddr().map_err(|source| FixtureError::Connect {
            source,
            cleanup: None,
        })?;
        let template = self
            .harness
            .template(spec, move |url| template::initialize(url, initializer))
            .await
            .map_err(FixtureError::Harness)?;
        Ok(self.templates.retain(template))
    }

    /// Derive a child template from a template retained by this suite.
    /// Propagates initializer panics and cancellation, which can leave an
    /// initializing child outside deferred drain (prefer [`FixtureScope::derive`]).
    pub async fn derive(
        &mut self,
        parent: &FixtureTemplate,
        spec: TemplateSpec,
        initializer: impl AsyncFnOnce(&TemplateTarget) -> Result<(), BoxError>,
    ) -> Result<FixtureTemplate, FixtureError> {
        plan::reject_ambient_hostaddr().map_err(|source| FixtureError::Connect {
            source,
            cleanup: None,
        })?;
        let parent = self.templates.get(parent)?.clone();
        let template = parent
            .derive(spec, move |url| template::initialize(url, initializer))
            .await
            .map_err(FixtureError::Harness)?;
        Ok(self.templates.retain(template))
    }

    /// Manually acquire an empty database and its declared pools; the caller owns
    /// `DatabaseFixture::finish` and suite drain on every path (prefer `start`).
    pub async fn empty(&self, plan: &ConnectionPlan) -> Result<DatabaseFixture, FixtureError> {
        plan.validate(self.harness.connection_limits().connections_per_database())?;
        plan::reject_ambient_hostaddr().map_err(|source| FixtureError::Connect {
            source,
            cleanup: None,
        })?;
        let lease = self
            .harness
            .empty_database()
            .await
            .map_err(FixtureError::Harness)?;
        DatabaseFixture::connect(lease, plan).await
    }

    /// Low-level clone acquisition, validating capacity and retained template identity.
    /// Prefer [`Self::start`] when cleanup must survive a body error or panic.
    pub async fn from_template(
        &self,
        template: &FixtureTemplate,
        plan: &ConnectionPlan,
    ) -> Result<DatabaseFixture, FixtureError> {
        plan.validate(self.harness.connection_limits().connections_per_database())?;
        plan::reject_ambient_hostaddr().map_err(|source| FixtureError::Connect {
            source,
            cleanup: None,
        })?;
        let template = self.templates.get(template)?;
        let lease = template.database().await.map_err(FixtureError::Harness)?;
        DatabaseFixture::connect(lease, plan).await
    }

    /// Drain submissions accepted before this call. Call after producers finish.
    /// External harness shutdown is separate and does not replace this barrier.
    pub async fn drain(&self) -> Result<(), FixtureError> {
        self.harness
            .drain_deferred_cleanup()
            .await
            .map_err(FixtureError::Harness)
    }
}

/// Owned disposable database lease and declared SQLx pools; release active checkouts
/// before calling `finish` (prefer `FixtureSuite::start` to scope cleanup automatically).
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_sqlx::test_support::{ConnectionPlan, FixtureError, FixtureSuite};
/// # async fn example(suite: &FixtureSuite, plan: &ConnectionPlan) -> Result<(), FixtureError> {
/// suite.empty(plan).await?;
/// # Ok(()) }
/// ```
#[must_use = "await DatabaseFixture::finish or use FixtureSuite::start to own cleanup"]
pub struct DatabaseFixture {
    pools: Vec<PgPool>,
    lease: DatabaseLease,
    pool_failures: Vec<Arc<sqlx::Error>>,
    plan: u64,
}

impl DatabaseFixture {
    async fn connect(lease: DatabaseLease, plan: &ConnectionPlan) -> Result<Self, FixtureError> {
        let mut fixture = Self {
            pools: Vec::new(),
            lease,
            pool_failures: Vec::new(),
            plan: plan.id(),
        };
        if let Err(source) = fixture.open_pools(plan).await {
            let cleanup = fixture.dispose().await.err();
            return Err(FixtureError::Connect { source, cleanup });
        }
        Ok(fixture)
    }

    async fn open_pools(&mut self, plan: &ConnectionPlan) -> Result<(), sqlx::Error> {
        let resolved = plan.resolve(self.lease.database_url(), self.lease.database_name())?;
        let pools = plan::construct(resolved, &mut self.pools);
        plan::check(&pools).await
    }

    /// Native pools in `ConnectionPlan` order (closed during `finish`); for
    /// `ConnectionPlan::declare`, select by key with [`Self::pool`].
    pub fn pools(&self) -> &[PgPool] {
        &self.pools
    }

    /// The pool a [`PoolKey`] declared; `None` for a key from another plan.
    /// See [`ConnectionPlan::declare`] for issuing keys.
    pub fn pool(&self, key: PoolKey) -> Option<&PgPool> {
        plan::lookup(&self.pools, self.plan, key)
    }

    /// Disposable database identity for independent catalog observations.
    pub fn database_name(&self) -> &str {
        self.lease.database_name()
    }

    /// Close all pools before awaiting lease cleanup, retaining both body and cleanup errors.
    /// Join operations and release checkouts first; this future is not cancellation-shielded.
    pub async fn finish<T, E>(self, body: Result<T, E>) -> Result<T, TestFailure<E, FixtureError>> {
        finish(body, self.cleanup().await)
    }

    async fn cleanup(self) -> Result<(), FixtureError> {
        self.dispose().await.map_err(FixtureError::Harness)
    }

    async fn dispose(self) -> Result<(), postgres_test_harness::Error> {
        futures_util::future::join_all(self.pools.iter().map(PgPool::close)).await;
        self.lease.cleanup().await
    }
}

/// Observe the exact backend lock relation on `observer`, which must have capacity
/// independent of the waiter pool. Caller owns blocker lifetime and operation joining.
pub async fn observe_blocked(
    observer: &mut PgConnection,
    waiter: i32,
    blocker: i32,
    bound: Duration,
) -> Result<(), FixtureError> {
    let observe = async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                .bind(blocker)
                .bind(waiter)
                .fetch_one(&mut *observer)
                .await
                .map_err(FixtureError::Observe)?;
            if blocked {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(bound, observe)
        .await
        .map_err(|_| FixtureError::ObservationTimeout)?
}
