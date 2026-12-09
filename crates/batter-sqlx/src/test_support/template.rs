use std::{fmt, panic::AssertUnwindSafe, sync::Arc};

use futures_util::FutureExt;
use postgres_test_harness::{BoxError, DatabaseTemplate, TemplateFingerprint};
use sqlx::{
    Executor, PgPool, Postgres,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use super::{FixtureError, LeaseDatabaseMismatch};

/// Suite-owned identity handle for a retained template database.
/// Issued by `template` or `derive`; the suite retains the native template lock,
/// and clones carry only the identity checked by `from_template` and `derive`.
///
/// ```no_run
/// use batter_sqlx::test_support::{ConnectionPlan, FixtureError, FixtureScope, template_spec};
/// use sqlx::postgres::PgPoolOptions;
/// # async fn example(scope: &mut FixtureScope) -> Result<(), FixtureError> {
/// let template = scope
///     .template(template_spec(&[], "empty-v1"), |_| Box::pin(async { Ok(()) }))
///     .await?;
/// let plan = ConnectionPlan::new(vec![PgPoolOptions::new().max_connections(1)], 0)?;
/// let fixture = scope.from_template(&template, &plan).await?;
/// assert_ne!(fixture.database_name(), template.database_name());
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

/// Borrowed template database passed to an initializer, backed by a one-slot pool.
/// Use [`Self::executor`] or [`Self::migrate`]; the adapter closes the pool before
/// returning to the harness on success, error, or panic.
///
/// ```no_run
/// use batter_sqlx::test_support::{FixtureError, FixtureScope, template_spec};
/// # async fn example(scope: &mut FixtureScope) -> Result<(), FixtureError> {
/// scope.template(template_spec(&[], "items-v1"), |target| Box::pin(async move {
///     sqlx::query("CREATE TABLE items (id bigint PRIMARY KEY)")
///         .execute(target.executor())
///         .await?;
///     Ok(())
/// })).await?;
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
    fn new(harness_url: &str) -> Result<Self, sqlx::Error> {
        let options: PgConnectOptions = harness_url.parse()?;
        let database = options
            .get_database()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| sqlx::Error::Configuration(Box::new(LeaseDatabaseMismatch)))?
            .to_owned();
        let path_database = harness_url
            .split(['?', '#'])
            .next()
            .and_then(|location| location.split_once("://").map(|(_, rest)| rest))
            .and_then(|rest| rest.rsplit_once('/').map(|(_, db)| db))
            .filter(|db| !db.is_empty() && !db.contains('%'));
        if path_database.is_some_and(|expected| expected != database) {
            return Err(sqlx::Error::Configuration(Box::new(LeaseDatabaseMismatch)));
        }
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(options);
        Ok(Self { database, pool })
    }

    /// The template database being initialized.
    pub fn database_name(&self) -> &str {
        &self.database
    }

    /// Execute SQL on the template's adapter-owned pool.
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

/// Native connect options for a caller-owned connection to this target.
/// Never `Debug`-format the result (it includes the password), and close every opened
/// connection before returning. Prefer [`TemplateTarget::executor`] and [`TemplateTarget::migrate`].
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

// Each registry entry owns one identity Arc shared only with handles it issued (including cache hits).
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

pub(super) async fn initialize(
    harness_url: String,
    initializer: impl AsyncFnOnce(&TemplateTarget) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    let target = TemplateTarget::new(&harness_url)?;
    initialize_target(target, initializer).await
}

async fn initialize_target(
    target: TemplateTarget,
    initializer: impl AsyncFnOnce(&TemplateTarget) -> Result<(), BoxError>,
) -> Result<(), BoxError> {
    let result = AssertUnwindSafe(async { initializer(&target).await })
        .catch_unwind()
        .await;
    target.pool.close().await;
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(test)]
mod tests;
