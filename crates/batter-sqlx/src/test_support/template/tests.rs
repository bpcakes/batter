use super::*;

#[tokio::test]
async fn target_selects_the_template_database_and_omits_credentials_from_debug() {
    let target = TemplateTarget::new(
        "postgres://owner:secret-marker@127.0.0.1:5432/pgh_template_1?sslmode=disable",
    )
    .unwrap();
    assert_eq!(target.database_name(), "pgh_template_1");
    let options = template_connect_options(&target);
    assert_eq!(options.get_database(), Some("pgh_template_1"));
    assert_eq!(options.get_username(), "owner");
    let debug = format!("{target:?}");
    assert!(debug.contains("pgh_template_1"), "{debug}");
    assert!(!debug.contains("secret-marker"), "{debug}");
}

#[tokio::test]
async fn target_rejects_an_overriding_dbname_query_parameter() {
    let error = TemplateTarget::new(
        "postgres://owner:secret-marker@127.0.0.1:5432/pgh_template_1?dbname=postgres",
    )
    .expect_err("overriding dbname must be rejected");
    assert!(matches!(
        error,
        sqlx::Error::Configuration(source) if source.is::<LeaseDatabaseMismatch>()
    ));
}

#[tokio::test]
async fn initializer_pool_closes_on_success_error_and_panic() {
    let mut ok_pool = None;
    initialize_target(
        TemplateTarget::new("postgres://owner:pass@127.0.0.1:5432/pgh_ok").unwrap(),
        async |target| {
            ok_pool = Some(target.pool.clone());
            Ok(())
        },
    )
    .await
    .unwrap();
    assert!(ok_pool.expect("initializer ran").is_closed());

    let mut err_pool = None;
    let error = initialize_target(
        TemplateTarget::new("postgres://owner:pass@127.0.0.1:5432/pgh_err").unwrap(),
        async |target| {
            err_pool = Some(target.pool.clone());
            Err("seed failed".into())
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "seed failed");
    assert!(err_pool.expect("initializer ran").is_closed());

    let panic_pool = Arc::new(std::sync::Mutex::new(None));
    let capture = panic_pool.clone();
    let panicked = AssertUnwindSafe(initialize_target(
        TemplateTarget::new("postgres://owner:pass@127.0.0.1:5432/pgh_panic").unwrap(),
        async move |target| {
            *capture.lock().unwrap() = Some(target.pool.clone());
            panic!("intentional initializer panic");
        },
    ))
    .catch_unwind()
    .await;
    assert!(panicked.is_err());
    assert!(
        panic_pool
            .lock()
            .unwrap()
            .as_ref()
            .expect("initializer ran")
            .is_closed()
    );
}

#[test]
fn empty_registry_rejects_handles_from_another_identity() {
    let registry = TemplateRegistry::default();
    let foreign = FixtureTemplate {
        identity: Arc::new(TemplateIdentity {
            database: "pgh_foreign_1".into(),
            fingerprint: postgres_test_harness::FingerprintBuilder::new("test").finish(),
        }),
    };
    assert_eq!(foreign.database_name(), "pgh_foreign_1");
    assert!(format!("{foreign:?}").contains("pgh_foreign_1"));
    assert!(matches!(
        registry.get(&foreign),
        Err(FixtureError::UnknownTemplate)
    ));
}
