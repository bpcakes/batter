#[cfg(feature = "metrics-export")]
pub mod collector;
pub mod configuration;
pub mod configured_worker;
pub mod delivery;
pub mod fixture_acquisition;
pub mod fixture_background_session;
pub mod fixture_cleanup_failure;
pub mod fixture_completion;
pub mod fixture_completion_failure;
pub mod fixture_diagnostics;
pub mod fixture_failures;
pub mod fixture_lease_target;
pub mod fixture_login;
pub mod fixture_login_failures;
pub mod fixture_observation;
pub mod fixture_observer_role;
pub mod fixture_owner_loss;
pub mod fixture_retry;
pub mod fixture_retry_gate;
pub mod fixture_run;
pub mod fixture_sessions;
pub mod fixture_startup_session;
pub mod fixture_template_observer;
pub mod fixtures;
pub mod leases;
mod live_endpoint;
#[cfg(feature = "metrics-export")]
pub mod metrics_live;
pub mod migrations;
pub mod native_descendants;
pub mod native_hosted;
pub mod profiled;
pub mod protected_startup;
pub mod retirement;
pub mod startup_process;
pub mod startup_signals;
pub mod transactions;
pub mod worker;

use std::{future::Future, time::Duration};

use postgres_test_harness::{HarnessConfig, PostgresHarness};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

pub type ProbeResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn harness_config() -> Result<HarnessConfig, postgres_test_harness::BoxError> {
    Ok(HarnessConfig::new("batter_compat")?
        .with_cleanup_on_start(false)
        .with_connection_budget(16)?
        .with_connections_per_database(8)?
        .with_operation_timeout(Duration::from_secs(20))?)
}

pub async fn harness() -> Result<PostgresHarness, postgres_test_harness::BoxError> {
    let (url, _) = live_endpoint::from_process()?;
    Ok(
        PostgresHarness::start(harness_config()?.with_admin_database_url(url.expose_secret()))
            .await?,
    )
}

pub async fn suite()
-> Result<batter::sqlx::test_support::FixtureSuite, postgres_test_harness::BoxError> {
    use batter::sqlx::test_support::{FixtureEndpoint, FixtureSuite};
    let (url, _) = live_endpoint::from_process()?;
    Ok(FixtureSuite::provision(
        harness_config()?,
        FixtureEndpoint::parse(url.expose_secret())?,
    )
    .await?)
}

/// A diagnostic pool from options derived through the harness's own endpoint
/// parse. A refused endpoint returns on the same path as a connect failure, so
/// callers keep their awaited lease cleanup.
pub async fn pool(options: Result<PgConnectOptions, sqlx::Error>) -> Result<PgPool, sqlx::Error> {
    diagnostic_pool(options, 4).await
}

/// An observer pool on the harness's administrative database, at most
/// `max_connections` wide, from the harness's own endpoint parse.
pub async fn admin_pool(
    harness: &PostgresHarness,
    max_connections: u32,
) -> Result<PgPool, sqlx::Error> {
    diagnostic_pool(
        batter::sqlx::test_support::low_level::harness_admin_connect_options(harness),
        max_connections,
    )
    .await
}

/// Every diagnostic pool fails a blocked acquire after ten seconds instead of
/// SQLx's default, so a stuck observer surfaces inside the probe's bound.
async fn diagnostic_pool(
    options: Result<PgConnectOptions, sqlx::Error>,
    max_connections: u32,
) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options?)
        .await
}

pub async fn with_database<F, Fut>(body: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: Future<Output = ProbeResult> + Send + 'static,
{
    with_database_bound(Duration::from_secs(30), body).await;
}

pub async fn with_database_bound<F, Fut>(bound: Duration, body: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: Future<Output = ProbeResult> + Send + 'static,
{
    let result = fixture_run::run_with_bound(bound, move |scope, _observer| {
        Box::pin(async move {
            let plan = batter::sqlx::test_support::ConnectionPlan::new(
                vec![
                    batter_example_reference_service::config::PoolSettings::new(
                        4,
                        0,
                        Duration::from_secs(10),
                    )?
                    .pool_options(),
                ],
                3, // Explicit external process/diagnostic capacity, separate from application pools.
            )?;
            let fixture = scope.empty(&plan).await?;
            body(fixture.pools()[0].clone()).await
        })
    })
    .await;
    fixture_diagnostics::assert_probe(result);
}

mod production_root;
pub use production_root::production_readiness;
pub mod provider;
pub mod provider_effects;

pub fn process_contracts() {
    startup_process::process_contracts();
    production_root::process_contracts();
}
