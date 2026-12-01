//! Native lease names, template membership, and native lock lifetime.
use std::time::Duration;

use batter_sqlx::test_support::{
    ConnectionPlan, FixtureError, FixtureSuite, HarnessEndpointReason,
    low_level::harness_admin_connect_options, template_spec,
};
use postgres_test_harness::{
    BoxError, HarnessConfig, POSTGRES_TEST_ADMIN_URL_ENV, PostgresHarness, cleanup_stale_databases,
};
use sqlx::postgres::PgPoolOptions;
use url::Url;

fn admin_url() -> Result<Url, BoxError> {
    Ok(Url::parse(&std::env::var(POSTGRES_TEST_ADMIN_URL_ENV)?)?)
}

async fn with_project<F>(url: Url, probe: impl FnOnce(PostgresHarness) -> F) -> Result<(), BoxError>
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

fn plan() -> Result<ConnectionPlan, FixtureError> {
    ConnectionPlan::new(vec![PgPoolOptions::new().max_connections(1)], 0)
}

// Native client destruction schedules a background close. Wait for the
// project's last template lock and count templates dropped across sweeps.
async fn sweep_templates(url: &Url, project: &str) -> Result<usize, BoxError> {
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

#[tokio::test]
#[ignore = "requires a disposable POSTGRES_TEST_ADMIN_URL"]
async fn fragment_refusal_precedes_provisioning() -> Result<(), BoxError> {
    let mut url = admin_url()?;
    url.query_pairs_mut()
        .append_pair("application_name", "fixture");
    url.set_fragment(Some("local"));
    with_project(url, |harness| async move {
        let mut suite = FixtureSuite::new(harness);
        let plan = plan()?;
        fn assert_fragment<T>(result: Result<T, FixtureError>) {
            assert!(matches!(result, Err(FixtureError::Endpoint(reason))
            if reason.reason() == HarnessEndpointReason::UrlFragment));
        }
        assert_fragment(suite.empty(&plan).await);
        let spec = template_spec(&[], "fragment");
        assert_fragment(suite.template(spec, async |_| Ok(())).await);
        let report = suite
            .start(move |scope| {
                Box::pin(async move {
                    assert_fragment(scope.empty(&plan).await);
                    assert_fragment(scope.template(spec, |_| Box::pin(async { Ok(()) })).await);
                    Ok::<_, FixtureError>(())
                })
            })
            .into_report()
            .await?;
        assert!(report.acquisitions.is_empty() && report.databases.is_empty());
        report.into_result()?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable POSTGRES_TEST_ADMIN_URL"]
async fn encoded_application_name_reaches_template_and_lease() -> Result<(), BoxError> {
    let mut url = admin_url()?;
    url.query_pairs_mut()
        .append_pair("application_name", "fixture#local");
    with_project(url, |harness| async move {
        let user = harness_admin_connect_options(&harness)?
            .get_username()
            .to_owned();
        let mut suite = FixtureSuite::new(harness);
        let query = "SELECT current_database()::text, session_user::text, \
                     current_setting('application_name')";
        let spec = template_spec(&[], "encoded");
        let failure = suite
            .template(spec, async |target| {
                sqlx::query("SELECT 1 / 0")
                    .execute(target.executor())
                    .await?;
                Ok(())
            })
            .await
            .expect_err("an SQL failure must abort the template");
        assert!(
            matches!(failure,
                FixtureError::Harness(postgres_test_harness::Error::TemplateInitializer { source })
                if source.downcast_ref::<sqlx::Error>().and_then(sqlx::Error::as_database_error)
                    .and_then(|error| error.code()).as_deref() == Some("22012")
            ),
            "retain the original query failure after abort"
        );
        // Retrying the same fingerprint must run the initializer on a fresh child.
        let owner = user.clone();
        let template = suite
            .template(spec, async move |target| {
                let actual = sqlx::query_as::<_, (String, String, String)>(query)
                    .fetch_one(target.executor())
                    .await?;
                let expected = (
                    target.database_name().to_owned(),
                    owner,
                    "fixture#local".into(),
                );
                if actual != expected {
                    return Err("unexpected template database, login or application name".into());
                }
                Ok(())
            })
            .await?;
        suite
            .start(move |scope| {
                Box::pin(async move {
                    let fixture = scope.from_template(&template, &plan()?).await?;
                    let actual: (String, String, String) = sqlx::query_as(query)
                        .fetch_one(&fixture.pools()[0])
                        .await
                        .map_err(FixtureError::Observe)?;
                    assert_eq!(
                        actual,
                        (
                            fixture.database_name().to_owned(),
                            user,
                            "fixture#local".into()
                        )
                    );
                    Ok::<_, FixtureError>(())
                })
            })
            .into_report()
            .await?
            .into_result()?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable POSTGRES_TEST_ADMIN_URL"]
async fn same_native_template_has_distinct_suite_handles() -> Result<(), BoxError> {
    with_project(admin_url()?, |harness| async move {
        let mut first = FixtureSuite::new(harness.clone());
        let mut second = FixtureSuite::new(harness);
        let spec = template_spec(&[], "shared");
        let foreign = first.template(spec, async |_| Ok(())).await?;
        let local = second
            .template(spec, async |_| Err("unexpected native cache miss".into()))
            .await?;
        assert_eq!(foreign.database_name(), local.database_name());
        assert_eq!(foreign.fingerprint(), local.fingerprint());
        let child = template_spec(&[], "child");
        let plan = plan()?;
        assert!(matches!(
            second.derive(&foreign, child, async |_| { Ok(()) }).await,
            Err(FixtureError::UnknownTemplate)
        ));
        assert!(matches!(
            second.from_template(&foreign, &plan).await,
            Err(FixtureError::UnknownTemplate)
        ));
        let report = second
            .start(move |scope| {
                Box::pin(async move {
                    assert!(matches!(
                        scope
                            .derive(&foreign, child, |_| Box::pin(async { Ok(()) }))
                            .await,
                        Err(FixtureError::UnknownTemplate)
                    ));
                    assert!(matches!(
                        scope.from_template(&foreign, &plan).await,
                        Err(FixtureError::UnknownTemplate)
                    ));
                    let cached = scope
                        .template(spec, |_| {
                            Box::pin(async { Err("unexpected native cache miss".into()) })
                        })
                        .await?;
                    scope
                        .derive(&cached, child, |_| Box::pin(async { Ok(()) }))
                        .await?;
                    scope.from_template(&local, &plan).await?;
                    Ok::<_, FixtureError>(())
                })
            })
            .into_report()
            .await?;
        assert_eq!(report.acquisitions.len(), 3);
        assert_eq!(report.databases.len(), 1);
        report.into_result()?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable POSTGRES_TEST_ADMIN_URL"]
async fn retained_report_does_not_hold_template_lock() -> Result<(), BoxError> {
    with_project(admin_url()?, |harness| async move {
        let url = Url::parse(harness.admin_database_url())?;
        let project = harness.project().as_str().to_owned();
        let mut suite = FixtureSuite::new(harness.clone());
        let spec = template_spec(&[], "lock");
        let template = suite.template(spec, async |_| Ok(())).await?;
        let before = cleanup_stale_databases(url.as_str(), &project, Duration::ZERO).await?;
        assert_eq!((before.skipped_active, before.dropped_templates), (1, 0));
        let mut other_suite = FixtureSuite::new(harness);
        other_suite
            .template(spec, async |_| Err("unexpected native cache miss".into()))
            .await?;
        let name = template.database_name().to_owned();
        let report = suite
            .start(move |_| Box::pin(async move { Ok::<_, FixtureError>(template) }))
            .into_report()
            .await?;
        assert!(report.is_ok());
        let shared = cleanup_stale_databases(url.as_str(), &project, Duration::ZERO).await?;
        assert_eq!((shared.skipped_active, shared.dropped_templates), (1, 0));
        drop(other_suite);
        assert_eq!(sweep_templates(&url, &project).await?, 1);
        assert_eq!(report.into_result()?.database_name(), name);
        Ok(())
    })
    .await
}
