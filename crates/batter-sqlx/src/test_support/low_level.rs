//! Adoption and manual cleanup of resources provisioned by a native harness.

use postgres_test_harness::{BoxError, PostgresHarness, RootSpec, StepSpec};

use super::{
    ConnectionPlan, DatabaseFixture, FixtureError, FixtureSuite, FixtureTemplate, TemplateTarget,
    endpoint, template,
};

pub use super::endpoint::{harness_admin_connect_options, harness_connect_options};
pub use super::template::template_connect_options;

/// Manually ordered fixture operations on an already started native harness.
/// The caller awaits finish and drain and owns cancellation during acquisition.
/// Use [`FixtureSuite::provision`] for admission before startup and [`FixtureSuite::start`]
/// when the run must retain producers and cleanup across waiter cancellation.
pub struct ManualFixtureSuite {
    suite: FixtureSuite,
}

impl ManualFixtureSuite {
    /// Migration: this adopts a running native harness as the former `FixtureSuite::new` did.
    pub fn new(harness: PostgresHarness) -> Self {
        let endpoint = endpoint::SuiteEndpoint::new(&harness);
        Self {
            suite: FixtureSuite::from_parts(harness, endpoint),
        }
    }

    /// Hand the adopted harness and all retained templates to the protected run.
    pub fn into_suite(self) -> FixtureSuite {
        self.suite
    }

    /// Retain a template so unchanged inputs reuse upstream initialization.
    ///
    /// The adapter owns the target’s one-slot pool and awaits closure before
    /// returning an initializer result or propagating its panic.
    /// This manual path propagates initializer panics. Cancelling preparation
    /// can leave an initializing template outside upstream deferred drain. Use [`super::FixtureScope::template`] inside [`FixtureSuite::start`] for
    /// owned preparation and panic-to-abort handling. Neither path joins detached
    /// initializer operations or promises cleanup of initializer-owned live pools.
    /// Both return [`FixtureError::Endpoint`] for an ambient `PG*` variable or
    /// an unusable admin URL before looking up a cached template.
    /// On a cache miss, both pass the initializer a [`TemplateTarget`] built
    /// from the harness's own parse of its admin URL and the template's
    /// database name issued directly by the native provisioner. If a client `PG*` variable
    /// appeared since the lookup, the harness aborts the template before
    /// invoking the caller's initializer.
    ///
    /// Migration: for manual `FixtureSuite::template`, use `ManualFixtureSuite::template`.
    /// Migration: replace `FnOnce(String)` or an owned `TemplateTarget` callback
    /// with `async |target| { ... }` borrowing the target. The returned
    /// [`FixtureTemplate`] replaces the harness’s `DatabaseTemplate`.
    pub async fn template(
        &mut self,
        spec: RootSpec,
        initializer: impl AsyncFnOnce(&TemplateTarget) -> Result<(), BoxError>,
    ) -> Result<FixtureTemplate, FixtureError> {
        // Refuse before the lookup: the harness can return a cached template
        // without polling the initializer.
        let endpoint = self.suite.endpoint.checked()?;
        let template = self
            .suite
            .harness
            .template_target(spec, move |target| {
                template::initialize(endpoint, target, initializer)
            })
            .await
            .map_err(FixtureError::Harness)?;
        Ok(self.suite.templates.retain(template))
    }

    /// Manually prepare a child; the caller must keep polling until closure
    /// and abort or seal complete. Cancellation may require a project sweep.
    /// Migration: `FixtureSuite::derive` moved to `ManualFixtureSuite::derive`.
    /// Prefer [`super::FixtureScope::derive`] inside the owned run.
    pub async fn derive(
        &mut self,
        parent: &FixtureTemplate,
        spec: StepSpec,
        initializer: impl AsyncFnOnce(&TemplateTarget) -> Result<(), BoxError>,
    ) -> Result<FixtureTemplate, FixtureError> {
        // The endpoint refusal comes first on every template entry point.
        let endpoint = self.suite.endpoint.checked()?;
        let parent = self.suite.templates.get(parent)?.clone();
        let template = parent
            .derive_target(spec, move |target| {
                template::initialize(endpoint, target, initializer)
            })
            .await
            .map_err(FixtureError::Harness)?;
        Ok(self.suite.templates.retain(template))
    }

    /// Low-level acquisition: the caller owns finish and suite drain on every path.
    /// Prefer `start` for assertion-bearing bodies and partial acquisitions.
    /// Constructs every declared pool before checking one connection per pool;
    /// SQLx maintains minimum connections in the background.
    /// Migration: use `FixtureScope::empty` for the former `FixtureSuite::empty`.
    pub async fn empty(&self, plan: &ConnectionPlan) -> Result<DatabaseFixture, FixtureError> {
        plan.validate(
            self.suite
                .harness
                .connection_limits()
                .connections_per_database(),
        )?;
        let endpoint = self.suite.endpoint.checked()?;
        let lease = self
            .suite
            .harness
            .empty_database()
            .await
            .map_err(FixtureError::Harness)?;
        DatabaseFixture::connect(&endpoint, lease, plan).await
    }

    /// Low-level clone acquisition, validating capacity and retained template identity.
    /// Prefer `start` when cleanup must survive a body error or panic.
    ///
    /// Migration: replace `&postgres_test_harness::DatabaseTemplate` with a
    /// [`FixtureTemplate`] obtained from this suite’s `template`,
    /// [`super::FixtureScope::derive`], or [`Self::derive`].
    /// Migration: move manual `FixtureSuite::from_template` to this type.
    pub async fn from_template(
        &self,
        template: &FixtureTemplate,
        plan: &ConnectionPlan,
    ) -> Result<DatabaseFixture, FixtureError> {
        plan.validate(
            self.suite
                .harness
                .connection_limits()
                .connections_per_database(),
        )?;
        let endpoint = self.suite.endpoint.checked()?;
        let template = self.suite.templates.get(template)?;
        let lease = template.database().await.map_err(FixtureError::Harness)?;
        DatabaseFixture::connect(&endpoint, lease, plan).await
    }

    /// Drain submissions accepted before this call. Call after producers finish.
    /// External harness shutdown is separate and does not replace this barrier.
    /// Migration: manual `FixtureSuite::drain` moved here.
    pub async fn drain(&self) -> Result<(), FixtureError> {
        self.suite
            .harness
            .drain_deferred_cleanup()
            .await
            .map_err(FixtureError::Harness)
    }
}
