use postgres_test_harness::{
    BoxError, HarnessConfig, POSTGRES_TEST_ADMIN_URL_ENV, PostgresHarness, cleanup_stale_databases,
};
use std::time::Duration;
use url::Url;

pub(super) fn admin_url() -> Result<Url, BoxError> {
    let value = std::env::var(POSTGRES_TEST_ADMIN_URL_ENV)
        .map_err(|_| "POSTGRES_TEST_ADMIN_URL must be set and valid Unicode")?;
    Ok(Url::parse(&value)?)
}

pub(super) async fn with_project<F>(
    url: Url,
    probe: impl FnOnce(PostgresHarness) -> F,
) -> Result<(), BoxError>
where
    F: Future<Output = Result<(), BoxError>> + Send + 'static,
{
    let project = format!("fx_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let harness = PostgresHarness::start(
        HarnessConfig::new(&project)?
            .with_admin_database_url(url.as_str())
            .with_cleanup_on_start(false),
    )
    .await?;
    // Join before sweeping so a failed assertion releases the probe's owners.
    let body = tokio::spawn(probe(harness))
        .await
        .map_err(BoxError::from)
        .and_then(|result| result);
    let cleanup = sweep_templates(&url, &project).await.map(|_| ());
    Ok(batter_test_support::finish(
        body.map_err(std::io::Error::other),
        cleanup.map_err(std::io::Error::other),
    )?)
}

// Native client destruction schedules a background close. Wait for the
// project's last template lock and count templates dropped across sweeps.
pub(super) async fn sweep_templates(url: &Url, project: &str) -> Result<usize, BoxError> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut dropped = 0;
        loop {
            let sweep = cleanup_stale_databases(url.as_str(), project, Duration::ZERO).await?;
            dropped += sweep.dropped_templates;
            if sweep.skipped_active == 0 {
                return Ok(dropped);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}
