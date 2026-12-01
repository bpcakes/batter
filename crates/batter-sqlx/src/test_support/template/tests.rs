use super::*;
use crate::test_support::endpoint::Environment;
use crate::test_support::endpoint::require_clean_environment;
use crate::test_support::endpoint::{HarnessEndpointReason, UnsupportedHarnessEndpoint};

fn endpoint(admin_url: &str) -> Arc<HarnessEndpoint> {
    require_clean_environment();
    Arc::new(
        HarnessEndpoint::from_admin_url(admin_url, Environment::CLEAN).expect("supported endpoint"),
    )
}

fn reason(error: &sqlx::Error) -> Option<HarnessEndpointReason> {
    match error {
        sqlx::Error::Configuration(source) => source
            .downcast_ref::<UnsupportedHarnessEndpoint>()
            .map(UnsupportedHarnessEndpoint::reason),
        _ => None,
    }
}

#[tokio::test]
async fn ambient_after_endpoint_validation_refuses_pool_and_initializer_options() {
    // Exercise the real SQLx construction boundary with an already accepted
    // endpoint. Only the child inherits PGHOSTADDR; other tests keep their
    // environment even when libtest runs them concurrently.
    if std::env::var_os("PGHOSTADDR").is_none() {
        let thread = std::thread::current();
        let name = thread.name().expect("libtest names the test thread");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("PGHOSTADDR", "192.0.2.1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}"
        );
        return;
    }

    let endpoint =
        HarnessEndpoint::from_admin_url("postgres://owner@127.0.0.1/postgres", Environment::CLEAN)
            .unwrap();
    let plan = crate::test_support::ConnectionPlan::new(
        vec![sqlx::postgres::PgPoolOptions::new().max_connections(1)],
        0,
    )
    .unwrap();
    let Err(error) = plan.resolve(&endpoint, "pgh_lease") else {
        panic!("pool options accepted the ambient environment");
    };
    assert_eq!(
        reason(&error),
        Some(HarnessEndpointReason::AmbientEnvironment)
    );

    let error = initialize(
        Arc::new(endpoint),
        "postgres://owner@127.0.0.1/pgh_template".into(),
        async |_| panic!("initializer ran after the environment changed"),
    )
    .await
    .unwrap_err();
    assert_eq!(
        reason(error.downcast_ref::<sqlx::Error>().expect("SQLx error")),
        Some(HarnessEndpointReason::AmbientEnvironment),
    );
}

#[tokio::test]
async fn targets_select_the_recorded_database_on_the_harness_endpoint() {
    for (admin, harness_url) in [
        (
            "postgres://owner:p@127.0.0.1:6543/postgres?sslmode=disable&application_name=a%20b",
            "postgres://owner:p@127.0.0.1:6543/pgh_template_1?sslmode=disable&application_name=a%20b",
        ),
        // tokio-postgres decodes the authority host; the target sets it
        // through SQLx's setter, so no URL text is reread.
        (
            "postgres://owner:p@db%2Bblue.example/postgres",
            "postgres://owner:p@db%2Bblue.example/pgh_template_1",
        ),
        (
            "postgres://owner@%2Ftmp%2Fpg%20socket:5432/postgres",
            "postgres://owner@%2Ftmp%2Fpg%20socket:5432/pgh_template_1",
        ),
    ] {
        let target = TemplateTarget::new(&endpoint(admin), harness_url).expect(harness_url);
        assert_eq!(target.database_name(), "pgh_template_1");
        let options = target.low_level_connect_options();
        assert_eq!(options.get_database(), Some("pgh_template_1"), "{admin}");
        assert_eq!(options.get_username(), "owner");
        assert!(matches!(
            options.get_ssl_mode(),
            sqlx::postgres::PgSslMode::Disable
        ));
    }
    let tcp = TemplateTarget::new(
        &endpoint("postgres://owner:p@db%2Bblue.example/postgres"),
        "postgres://owner:p@db%2Bblue.example/pgh_template_1",
    )
    .unwrap();
    assert_eq!(
        tcp.low_level_connect_options().get_host(),
        "db+blue.example"
    );
}

#[tokio::test]
async fn only_the_generated_path_selects_the_template_database() {
    let admin = endpoint("postgres://u@127.0.0.1:5432/postgres?application_name=fixture%23local");
    let target = TemplateTarget::new(
        &admin,
        "postgres://ignored@elsewhere:6543/pgh_template_1?application_name=other",
    )
    .unwrap();
    let options = target.low_level_connect_options();
    assert_eq!(options.get_username(), "u");
    assert_eq!(options.get_port(), 5432);
    assert_eq!(options.get_host(), "127.0.0.1");
    assert_eq!(options.get_application_name(), Some("fixture#local"));
    assert_eq!(options.get_database(), Some("pgh_template_1"));

    for url in [
        "not a harness URL",
        "postgres://u@db//jobs",
        "postgres://u@db/",
        "postgres://u@db/Jobs%20x",
    ] {
        let error = TemplateTarget::new(&admin, url).unwrap_err();
        assert!(matches!(error, sqlx::Error::Configuration(source)
            if source.is::<crate::test_support::LeaseDatabaseMismatch>()));
    }
    let error = TemplateTarget::new(&admin, "postgres://u@db/postgres").unwrap_err();
    assert_eq!(
        reason(&error),
        Some(HarnessEndpointReason::LeaseNamesAdminDatabase)
    );
}

#[tokio::test]
async fn debug_output_names_only_the_database() {
    let target = TemplateTarget::new(
        &endpoint("postgres://owner:secret-marker@127.0.0.1:5432/postgres"),
        "postgres://owner:secret-marker@127.0.0.1:5432/pgh_template_1",
    )
    .unwrap();
    let text = format!("{target:?}");
    assert!(
        !text.contains("secret-marker") && text.contains("pgh_template_1"),
        "{text}"
    );
}

#[tokio::test]
async fn returned_initializer_error_closes_the_target_pool() {
    let mut witness = None;
    let error = initialize(
        endpoint("postgres://u@127.0.0.1/postgres"),
        "postgres://u@127.0.0.1/pgh_child".into(),
        async |target| {
            witness = Some(target.pool.clone());
            Err("seed failed".into())
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "seed failed");
    assert!(witness.expect("initializer ran").is_closed());
}
