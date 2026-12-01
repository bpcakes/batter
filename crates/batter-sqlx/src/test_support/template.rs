//! Fixture templates and the typed target their initializers prepare.

use std::{fmt, future::Future, sync::Arc};

use postgres_test_harness::{BoxError, DatabaseTemplate, TemplateFingerprint};
use sqlx::postgres::PgConnectOptions;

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
///     .template(template_spec(&[], "empty-v1"), |_target| async { Ok(()) })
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
/// Built from the suite's one parse of the harness admin URL and the name the
/// harness recorded, exactly as fixture pools are, so the initializer never
/// handles URL text that SQLx could read differently from the harness. The
/// process environment is checked again, and the options built, just before
/// the initializer runs; later calls return clones of those options.
///
/// Migration: 0.0.1 initializers took the harness URL as a `String`. Replace
/// `|url| async move { PgPoolOptions::new().connect(&url).await? .. }` with
/// `|target| async move { PgPoolOptions::new().connect_with(target.connect_options()).await? .. }`.
///
/// ```no_run
/// use batter_sqlx::test_support::{FixtureSuite, TemplateTarget};
/// use postgres_test_harness::TemplateSpec;
/// use sqlx::postgres::PgPoolOptions;
/// # async fn example(mut suite: FixtureSuite, spec: TemplateSpec) -> Result<(), Box<dyn std::error::Error>> {
/// let template = suite
///     .template(spec, |target: TemplateTarget| async move {
///         let pool = PgPoolOptions::new()
///             .max_connections(1)
///             .connect_with(target.connect_options())
///             .await?;
///         sqlx::query("CREATE TABLE items (id bigint PRIMARY KEY)")
///             .execute(&pool)
///             .await?;
///         pool.close().await;
///         Ok(())
///     })
///     .await?;
/// # drop(template);
/// # Ok(()) }
/// ```
pub struct TemplateTarget {
    database: String,
    /// Built when the target is, right after the environment check, so caller
    /// code never runs SQLx's environment-reading constructor.
    options: PgConnectOptions,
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
        Ok(Self { database, options })
    }

    /// The template database being initialized.
    pub fn database_name(&self) -> &str {
        &self.database
    }

    /// SQLx options for the template database, every endpoint field set
    /// explicitly as for fixture pools: host or Unix socket, port, the harness
    /// admin login, plaintext transport, `application_name` and startup
    /// `options`. A caller that changes the host or database afterwards
    /// leaves the template.
    pub fn connect_options(&self) -> PgConnectOptions {
        self.options.clone()
    }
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
pub(super) async fn initialize<F, Fut>(
    endpoint: Arc<HarnessEndpoint>,
    harness_url: String,
    initializer: F,
) -> Result<(), BoxError>
where
    F: FnOnce(TemplateTarget) -> Fut,
    Fut: Future<Output = Result<(), BoxError>>,
{
    let target = TemplateTarget::new(&endpoint, &harness_url)?;
    initializer(target).await
}

#[cfg(test)]
mod tests;
