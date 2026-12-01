//! Fixture templates and the typed target their initializers prepare.

use std::{fmt, panic::AssertUnwindSafe, sync::Arc};

use futures_util::FutureExt;

use postgres_test_harness::{BoxError, DatabaseTemplate, TemplateFingerprint};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Executor, PgPool, Postgres};

use super::FixtureError;
use super::endpoint::HarnessEndpoint;

/// A template database retained by a fixture suite.
///
/// Returned by [`super::FixtureSuite::template`], [`super::FixtureSuite::derive`]
/// and their [`super::FixtureScope`] counterparts, and accepted by their
/// `from_template` and `derive` methods. It exposes only identity: databases
/// are cloned from it through a suite or scope, which checks the endpoint and
/// owns the lease, and children are derived through them too, so every
/// initializer receives a [`TemplateTarget`]. Cloning or returning this handle
/// from a run retains only its identity. The issuing suite or scope owns the
/// native template and its shared PostgreSQL lock.
///
/// Migration: 0.0.1 returned the harness's `DatabaseTemplate`. Replace its
/// `derive(spec, |url| ..)` with `suite.derive(&template, spec, |target| ..)`
/// (or `scope.derive`); `database()` and `prewarm(..)` have no replacement on
/// the fixture path, since their leases would sit outside the suite's
/// capacity and cleanup. Use `suite.from_template` or `scope.from_template`.
///
/// ```no_run
/// use batter_sqlx::test_support::{ConnectionPlan, FixtureSuite, FixtureTemplate, template_spec};
/// use sqlx::postgres::PgPoolOptions;
/// # async fn example(mut suite: FixtureSuite) -> Result<(), Box<dyn std::error::Error>> {
/// let template: FixtureTemplate = suite
///     .template(template_spec(&[], "empty-v1"), async |_| Ok(()))
///     .await?;
/// println!("cloning {}", template.database_name());
/// let plan = ConnectionPlan::new(vec![PgPoolOptions::new().max_connections(1)], 0)?;
/// let fixture = suite.from_template(&template, &plan).await?;
/// fixture.finish(Ok::<(), sqlx::Error>(())).await?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct FixtureTemplate {
    identity: Arc<TemplateIdentity>,
}

struct TemplateIdentity {
    database: String,
    fingerprint: TemplateFingerprint,
}

impl FixtureTemplate {
    /// The template database's name, for catalog observations.
    pub fn database_name(&self) -> &str {
        &self.identity.database
    }

    /// The native fingerprint, including every ancestor of a derived template.
    /// Two suites can issue distinct handles with the same fingerprint.
    pub fn fingerprint(&self) -> TemplateFingerprint {
        self.identity.fingerprint
    }
}

impl fmt::Debug for FixtureTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixtureTemplate")
            .field("database_name", &self.database_name())
            .finish()
    }
}

/// The database a template initializer prepares, on the server the harness
/// provisioned it on.
///
/// The initializer borrows a one-connection pool bound to the provisioned
/// database. Use [`Self::executor`] for SQL and [`Self::migrate`] for SQLx
/// migrations. The adapter closes the pool before returning to the harness.
///
/// Migration: replace a harness URL `String` or `TemplateTarget::connect_options`
/// and caller-owned pool with SQL executed on the borrowed target.
///
/// ```no_run
/// use batter_sqlx::test_support::FixtureSuite;
/// use postgres_test_harness::TemplateSpec;
/// # async fn example(mut suite: FixtureSuite, spec: TemplateSpec) -> Result<(), Box<dyn std::error::Error>> {
/// let template = suite.template(spec, async |target| {
///     sqlx::query("CREATE TABLE items (id bigint PRIMARY KEY)")
///         .execute(target.executor())
///         .await?;
///     Ok(())
/// }).await?;
/// # drop(template);
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0521
/// use batter_sqlx::test_support::TemplateTarget;
/// fn detach(target: &TemplateTarget) {
///     tokio::spawn(async move { sqlx::query("SELECT 1").execute(target.executor()).await });
/// }
/// ```
pub struct TemplateTarget {
    database: String,
    pool: PgPool,
}

impl TemplateTarget {
    /// The pinned harness hands only its initializer a URL built with its
    /// generated database name as the path. Only that path supplies data.
    fn new(endpoint: &HarnessEndpoint, harness_url: &str) -> Result<Self, sqlx::Error> {
        let url = url::Url::parse(harness_url).ok();
        let database = url
            .as_ref()
            .and_then(|url| url.path().strip_prefix('/'))
            .filter(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
            .ok_or_else(|| sqlx::Error::Configuration(Box::new(super::LeaseDatabaseMismatch)))?
            .to_owned();
        let options = endpoint.fixture_options(&database)?;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options);
        Ok(Self { database, pool })
    }

    /// The template database being initialized.
    pub fn database_name(&self) -> &str {
        &self.database
    }

    /// Execute SQL on the template's pool. Its endpoint and owner stay private.
    ///
    /// Migration: replace `TemplateTarget::connect_options` and pool construction
    /// with `sqlx::query("SELECT 1").execute(target.executor()).await?`.
    pub fn executor(&self) -> impl Executor<'_, Database = Postgres> {
        &self.pool
    }

    /// Apply a SQLx migration bundle on this template, e.g.
    /// `target.migrate(&sqlx::migrate!()).await?`.
    pub async fn migrate(
        &self,
        migrator: &sqlx::migrate::Migrator,
    ) -> Result<(), sqlx::migrate::MigrateError> {
        migrator.run(&self.pool).await
    }
}

/// Resolve native options for a caller-owned connection to this target.
/// Changing these options can retarget the connection. Close every connection
/// you open before returning from the initializer, including on failure.
///
/// Migration: replace `TemplateTarget::connect_options` or
/// `TemplateTarget::low_level_connect_options` with
/// `low_level::template_connect_options(target)` for a custom client.
/// Use [`TemplateTarget::executor`] for fixture SQL.
pub fn template_connect_options(target: &TemplateTarget) -> PgConnectOptions {
    (*target.pool.connect_options()).clone()
}

impl fmt::Debug for TemplateTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateTarget")
            .field("database_name", &self.database)
            .finish_non_exhaustive()
    }
}

/// Each registry owns its native templates. The identity allocation is shared
/// only with handles issued by that entry, including on repeated cache hits.
#[derive(Default)]
pub(super) struct TemplateRegistry {
    entries: Vec<(FixtureTemplate, DatabaseTemplate)>,
}

impl TemplateRegistry {
    pub(super) fn get(&self, handle: &FixtureTemplate) -> Result<&DatabaseTemplate, FixtureError> {
        self.entries
            .iter()
            .find(|(issued, _)| Arc::ptr_eq(&issued.identity, &handle.identity))
            .map(|(_, native)| native)
            .ok_or(FixtureError::UnknownTemplate)
    }

    pub(super) fn retain(&mut self, native: DatabaseTemplate) -> FixtureTemplate {
        let fingerprint = native.fingerprint();
        if let Some((handle, _)) = self
            .entries
            .iter()
            .find(|(handle, _)| handle.fingerprint() == fingerprint)
        {
            return handle.clone();
        }
        let handle = FixtureTemplate {
            identity: Arc::new(TemplateIdentity {
                database: native.database_name().to_owned(),
                fingerprint,
            }),
        };
        self.entries.push((handle.clone(), native));
        handle
    }
}

/// Run `initializer` on the suite endpoint for the native callback's database.
/// A refusal fails initialization, so the harness aborts the template.
pub(super) async fn initialize(
    endpoint: Arc<HarnessEndpoint>,
    harness_url: String,
    initializer: impl AsyncFnOnce(&TemplateTarget) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    let target = TemplateTarget::new(&endpoint, &harness_url)?;
    let result = AssertUnwindSafe(async { initializer(&target).await })
        .catch_unwind()
        .await;
    target.pool.close().await;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(test)]
mod tests;
