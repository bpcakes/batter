//! Native lease names, template membership, and native lock lifetime.
use std::time::Duration;

use batter_sqlx::test_support::{
    ConnectionPlan, FixtureEndpoint, FixtureError, FixtureSuite, HarnessEndpointReason,
    UnsupportedHarnessEndpoint,
    low_level::ManualFixtureSuite,
    low_level::{harness_admin_connect_options, harness_connect_options},
    template_spec, template_step,
};
use postgres_test_harness::{BoxError, HarnessConfig, PostgresHarness, cleanup_stale_databases};
use sqlx::postgres::PgPoolOptions;
use url::Url;

mod fixture_project;
use fixture_project::{admin_url, sweep_templates, with_project};

fn plan() -> Result<ConnectionPlan, FixtureError> {
    ConnectionPlan::new(vec![PgPoolOptions::new().max_connections(1)], 0)
}

#[test]
fn invalid_unicode_admin_url_is_redacted_by_the_live_test() -> Result<(), BoxError> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};

    let output = Command::new(std::env::current_exe()?)
        .args([
            "--ignored",
            "--exact",
            "fragment_refusal_precedes_provisioning",
            "--nocapture",
        ])
        .env(
            postgres_test_harness::POSTGRES_TEST_ADMIN_URL_ENV,
            OsStr::from_bytes(b"postgres://probe:fixture_marker@localhost/\xff"),
        )
        .output()?;
    assert!(!output.status.success());
    let diagnostics = [output.stdout, output.stderr].concat();
    let diagnostics = String::from_utf8_lossy(&diagnostics);
    assert!(diagnostics.contains("POSTGRES_TEST_ADMIN_URL must be set and valid Unicode"));
    assert!(!diagnostics.contains("fixture_marker"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable POSTGRES_TEST_ADMIN_URL"]
async fn fragment_refusal_precedes_provisioning() -> Result<(), BoxError> {
    let mut url = admin_url()?;
    url.query_pairs_mut()
        .append_pair("application_name", "fixture");
    url.set_fragment(Some("local"));
    with_project(url, |harness| async move {
        let mut suite = ManualFixtureSuite::new(harness);
        let plan = plan()?;
        fn assert_fragment<T>(result: Result<T, FixtureError>) {
            assert!(matches!(result, Err(FixtureError::Endpoint(reason))
            if reason.reason() == HarnessEndpointReason::UrlFragment));
        }
        assert_fragment(suite.empty(&plan).await);
        let spec = template_spec(&[], "fragment");
        assert_fragment(suite.template(spec, async |_| Ok(())).await);
        let report = suite
            .into_suite()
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
    // tokio-postgres reads %20 as a space and + as a literal plus.
    url.set_query(Some(&format!(
        "{}&options=-c%20statement_timeout%3D725ms",
        url.query().unwrap()
    )));
    with_project(url, |harness| async move {
        let user = harness_admin_connect_options(&harness)?
            .get_username()
            .to_owned();
        let mut suite = ManualFixtureSuite::new(harness);
        let query = "SELECT current_database()::text, session_user::text, \
                     current_setting('application_name'), current_setting('statement_timeout')";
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
                let actual = sqlx::query_as::<_, (String, String, String, String)>(query)
                    .fetch_one(target.executor())
                    .await?;
                let expected = (
                    target.database_name().to_owned(),
                    owner,
                    "fixture#local".into(),
                    "725ms".into(),
                );
                if actual != expected {
                    return Err("unexpected template database, login or application name".into());
                }
                Ok(())
            })
            .await?;
        suite
            .into_suite()
            .start(move |scope| {
                Box::pin(async move {
                    let fixture = scope.from_template(&template, &plan()?).await?;
                    let actual: (String, String, String, String) = sqlx::query_as(query)
                        .fetch_one(&fixture.pools()[0])
                        .await
                        .map_err(FixtureError::Observe)?;
                    assert_eq!(
                        actual,
                        (
                            fixture.database_name().to_owned(),
                            user,
                            "fixture#local".into(),
                            "725ms".into()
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
        let mut first = ManualFixtureSuite::new(harness.clone());
        let mut second = ManualFixtureSuite::new(harness);
        let spec = template_spec(&[], "shared");
        let foreign = first.template(spec, async |_| Ok(())).await?;
        let local = second
            .template(spec, async |_| Err("unexpected native cache miss".into()))
            .await?;
        assert_eq!(foreign.database_name(), local.database_name());
        assert_eq!(foreign.fingerprint(), local.fingerprint());
        let child = batter_sqlx::test_support::template_step(&[], "child");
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
            .into_suite()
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
        let mut suite = ManualFixtureSuite::new(harness.clone());
        let spec = template_spec(&[], "lock");
        let template = suite.template(spec, async |_| Ok(())).await?;
        let before = cleanup_stale_databases(url.as_str(), &project, Duration::ZERO).await?;
        assert_eq!((before.skipped_active, before.dropped_templates), (1, 0));
        let mut other_suite = ManualFixtureSuite::new(harness);
        other_suite
            .template(spec, async |_| Err("unexpected native cache miss".into()))
            .await?;
        let name = template.database_name().to_owned();
        let report = suite
            .into_suite()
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

#[tokio::test]
#[ignore = "requires a disposable POSTGRES_TEST_ADMIN_URL"]
async fn lease_requires_its_issuing_harness_even_at_the_same_endpoint() -> Result<(), BoxError> {
    with_project(admin_url()?, |owner| async move {
        let config = HarnessConfig::new(owner.project().as_str())?
            .with_admin_database_url(owner.admin_database_url())
            .with_cleanup_on_start(false);
        let other = PostgresHarness::start(config).await?;
        let lease = owner.empty_database().await?;
        let local = harness_connect_options(&owner.clone(), &lease);
        let foreign = harness_connect_options(&other, &lease);
        let name = lease.database_name().to_owned();
        lease.cleanup().await?;
        assert_eq!(local?.get_database(), Some(name.as_str()));
        assert!(matches!(foreign, Err(sqlx::Error::Configuration(source))
            if source.downcast_ref::<UnsupportedHarnessEndpoint>().map(|e| e.reason())
                == Some(HarnessEndpointReason::ForeignLease)));
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a disposable POSTGRES_TEST_ADMIN_URL"]
async fn failed_and_panicking_derived_steps_are_aborted_before_retry() -> Result<(), BoxError> {
    with_project(admin_url()?, |harness| async move {
        let suite = FixtureSuite::provision(
            HarnessConfig::new(harness.project().as_str())?.with_cleanup_on_start(false),
            FixtureEndpoint::parse(harness.admin_database_url())?,
        )
        .await?;
        let report = suite
            .start(|scope| {
                Box::pin(async move {
                    let root = scope
                        .template(template_spec(&[], "base"), |_| Box::pin(async { Ok(()) }))
                        .await?;
                    let step = template_step(&[], "seed");
                    for should_panic in [false, true] {
                        let failed = scope
                            .derive(&root, step, move |target| {
                                Box::pin(async move {
                                    sqlx::query("CREATE TABLE partial_seed (v integer)")
                                        .execute(target.executor())
                                        .await?;
                                    assert!(!should_panic, "injected initializer panic");
                                    sqlx::query("SELECT 1 / 0")
                                        .execute(target.executor())
                                        .await?;
                                    Ok(())
                                })
                            })
                            .await;
                        let Err(FixtureError::Acquisition(error)) = failed else {
                            panic!("expected failed child acquisition");
                        };
                        let postgres_test_harness::Error::TemplateInitializer { source } =
                            error.as_ref()
                        else {
                            panic!("expected initializer failure");
                        };
                        if should_panic {
                            assert!(
                                source
                                    .downcast_ref::<tokio::task::JoinError>()
                                    .is_some_and(|e| e.is_panic())
                            );
                        } else {
                            assert!(
                                source
                                    .downcast_ref::<sqlx::Error>()
                                    .and_then(sqlx::Error::as_database_error)
                                    .is_some_and(|e| e.code().as_deref() == Some("22012"))
                            );
                        }
                    }
                    scope
                        .derive(&root, step, |target| {
                            Box::pin(async move {
                                // A stale partial child would reject the same CREATE.
                                sqlx::query("CREATE TABLE partial_seed (v integer)")
                                    .execute(target.executor())
                                    .await?;
                                Ok(())
                            })
                        })
                        .await?;
                    Ok::<_, FixtureError>(())
                })
            })
            .into_report()
            .await?;
        report.body?;
        report.drain?;
        assert!(matches!(
            report.acquisitions.as_slice(),
            [Ok(()), Err(_), Err(_), Ok(())]
        ));
        Ok(())
    })
    .await
}
