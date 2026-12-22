use super::*;
use crate::test_jobs::queued_job;
use runledger_postgres::jobs::{
    JobDefinitionCatalogSyncMode, JobDefinitionUpsert, enqueue_job_tx,
    sync_catalog_job_definitions_tx,
};
use runledger_runtime::catalog::JobCatalogSyncScope;

#[tokio::test]
async fn sync_definitions_creates_readable_job_definition_with_defaults() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync", 4).await;

    let catalog = test_catalog().defaults(
        JobCatalogDefaults::new()
            .version(2)
            .max_attempts(5)
            .timeout_seconds(120)
            .priority(10),
    );
    sync_definitions(&pool, &catalog).await;

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert_eq!(definition.version, 2);
    assert_eq!(definition.max_attempts, 5);
    assert_eq!(definition.default_timeout_seconds, 120);
    assert_eq!(definition.default_priority, 10);
    assert!(definition.is_enabled);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn job_before_defaults_uses_later_defaults_on_sync() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_defaults_order", 4).await;

    let catalog = test_catalog().defaults(
        JobCatalogDefaults::new()
            .max_attempts(7)
            .timeout_seconds(90),
    );
    sync_definitions(&pool, &catalog).await;

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert_eq!(definition.max_attempts, 7);
    assert_eq!(definition.default_timeout_seconds, 90);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_uses_job_specific_definition_overrides() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_job_defaults", 4).await;

    let catalog = JobCatalog::new()
        .defaults(
            JobCatalogDefaults::new()
                .version(10)
                .max_attempts(10)
                .timeout_seconds(10)
                .priority(10),
        )
        .handler_with_definition_overrides(
            handler(CATALOG_TEST_JOB),
            JobCatalogDefinitionOverrides::new()
                .timeout_seconds(60)
                .priority(11),
        )
        .handler_with_definition_overrides(
            handler(CATALOG_OTHER_JOB),
            JobCatalogDefinitionOverrides::new()
                .version(3)
                .max_attempts(7)
                .timeout_seconds(600)
                .priority(22),
        );
    sync_definitions(&pool, &catalog).await;

    let test_definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert_eq!(test_definition.version, 10);
    assert_eq!(test_definition.max_attempts, 10);
    assert_eq!(test_definition.default_timeout_seconds, 60);
    assert_eq!(test_definition.default_priority, 11);

    let other_definition = stored_definition(&pool, CATALOG_OTHER_JOB).await;
    assert_eq!(other_definition.version, 3);
    assert_eq!(other_definition.max_attempts, 7);
    assert_eq!(other_definition.default_timeout_seconds, 600);
    assert_eq!(other_definition.default_priority, 22);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_is_idempotent() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_idempotent", 4).await;

    let catalog = test_catalog();
    catalog.sync_definitions(&pool).await.expect("first sync");
    catalog.sync_definitions(&pool).await.expect("second sync");

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert_eq!(definition.max_attempts, 3);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_overwrites_owned_fields_but_preserves_operator_disabled_state() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_owns_fields", 4).await;

    let catalog = test_catalog().defaults(
        JobCatalogDefaults::new()
            .max_attempts(5)
            .timeout_seconds(120)
            .priority(10),
    );
    sync_definitions(&pool, &catalog).await;
    update_job_definition(
        &pool,
        JobType::new(CATALOG_TEST_JOB),
        &JobDefinitionUpdate {
            max_attempts: Some(9),
            default_timeout_seconds: Some(600),
            default_priority: Some(99),
            is_enabled: Some(false),
        },
    )
    .await
    .expect("operator update");

    sync_definitions(&pool, &catalog).await;

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert_eq!(definition.max_attempts, 5);
    assert_eq!(definition.default_timeout_seconds, 120);
    assert_eq!(definition.default_priority, 10);
    assert!(
        !definition.is_enabled,
        "enabled catalog sync should preserve an operator-disabled row"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_preserves_operator_enabled_state_on_resync() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_preserve_enabled", 4).await;

    let catalog = test_catalog().defaults(JobCatalogDefaults::new().max_attempts(5));
    sync_definitions(&pool, &catalog).await;
    update_job_definition(
        &pool,
        JobType::new(CATALOG_TEST_JOB),
        &JobDefinitionUpdate {
            max_attempts: Some(9),
            default_timeout_seconds: None,
            default_priority: None,
            is_enabled: Some(true),
        },
    )
    .await
    .expect("operator update");

    sync_definitions(&pool, &catalog).await;

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert_eq!(definition.max_attempts, 5);
    assert!(
        definition.is_enabled,
        "enabled catalog sync should preserve an operator-enabled row"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_preserves_operator_disabled_state_for_enabled_job_override() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_override_preserve_disabled", 4).await;

    let catalog = JobCatalog::new()
        .defaults(JobCatalogDefaults::new().enabled(false))
        .handler_with_definition_overrides(
            handler(CATALOG_TEST_JOB),
            JobCatalogDefinitionOverrides::new().enabled(true),
        );
    sync_definitions(&pool, &catalog).await;
    disable_definition(&pool, CATALOG_TEST_JOB).await;

    sync_definitions(&pool, &catalog).await;

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        !definition.is_enabled,
        "enabled job override should still preserve operator-disabled rows"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_writes_disabled_catalog_definition_without_active_schedules() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_disabled_additive", 4).await;

    let catalog = test_catalog().defaults(JobCatalogDefaults::new().enabled(false));
    let report = sync_definitions(&pool, &catalog).await;
    assert_eq!(
        report.disabled_catalog_job_types,
        vec![CATALOG_TEST_JOB],
        "disabled additive sync should report newly disabled catalog jobs"
    );

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        !definition.is_enabled,
        "disabled catalog default should write a disabled definition"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_writes_disabled_job_override_without_active_schedules() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_disabled_override_additive", 4).await;

    let catalog = JobCatalog::new().handler_with_definition_overrides(
        handler(CATALOG_TEST_JOB),
        JobCatalogDefinitionOverrides::new().enabled(false),
    );
    let report = sync_definitions(&pool, &catalog).await;
    assert_eq!(
        report.disabled_catalog_job_types,
        vec![CATALOG_TEST_JOB],
        "disabled additive sync should report newly disabled job overrides"
    );

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        !definition.is_enabled,
        "disabled job override should write a disabled definition"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_disables_existing_enabled_job_override_without_active_schedules() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_disable_existing_override_additive", 4).await;

    let enabled_catalog = test_catalog();
    sync_definitions(&pool, &enabled_catalog).await;

    let disabled_catalog = JobCatalog::new().handler_with_definition_overrides(
        handler(CATALOG_TEST_JOB),
        JobCatalogDefinitionOverrides::new().enabled(false),
    );
    let report = sync_definitions(&pool, &disabled_catalog).await;
    assert_eq!(
        report.disabled_catalog_job_types,
        vec![CATALOG_TEST_JOB],
        "disabled additive sync should report enabled rows changed to disabled"
    );

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        !definition.is_enabled,
        "disabled job override should disable an existing enabled definition"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_handles_mixed_enabled_and_disabled_overrides() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_mixed_override_additive", 4).await;

    let catalog = JobCatalog::new()
        .defaults(JobCatalogDefaults::new().enabled(false))
        .handler_with_definition_overrides(
            handler(CATALOG_TEST_JOB),
            JobCatalogDefinitionOverrides::new().enabled(true),
        )
        .handler(handler(CATALOG_OTHER_JOB));
    let report = sync_definitions(&pool, &catalog).await;
    assert_eq!(
        report.disabled_catalog_job_types,
        vec![CATALOG_OTHER_JOB],
        "effectively disabled jobs should be reported when first written disabled"
    );

    disable_definition(&pool, CATALOG_TEST_JOB).await;

    sync_definitions(&pool, &catalog).await;

    let enabled_override = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        !enabled_override.is_enabled,
        "effectively enabled job should preserve operator-disabled state"
    );

    let disabled_default = stored_definition(&pool, CATALOG_OTHER_JOB).await;
    assert!(
        !disabled_default.is_enabled,
        "effectively disabled job should remain disabled"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_rejects_disabled_catalog_job_with_active_schedule() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_disabled_active_schedule", 4).await;

    let name = "catalog-disabled-schedule";
    seed_scheduled_job(&pool, name).await;

    let disabled_catalog = test_catalog().defaults(JobCatalogDefaults::new().enabled(false));
    let error = disabled_catalog
        .sync_definitions(&pool)
        .await
        .expect_err("active schedule should block disabled sync");
    assert_disable_blocked(&pool, name, error).await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_rejects_disabled_job_override_with_active_schedule() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_disabled_override_active_schedule", 4).await;

    let name = "catalog-disabled-override-schedule";
    seed_scheduled_job(&pool, name).await;

    let disabled_catalog = JobCatalog::new().handler_with_definition_overrides(
        handler(CATALOG_TEST_JOB),
        JobCatalogDefinitionOverrides::new().enabled(false),
    );
    let error = disabled_catalog
        .sync_definitions(&pool)
        .await
        .expect_err("active schedule should block disabled override sync");
    assert_disable_blocked(&pool, name, error).await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_rejects_invalid_defaults_before_database_write() {
    assert_invalid_defaults(
        "runtime_catalog_invalid_defaults",
        JobCatalogDefaults::new().timeout_seconds(0),
        "default_timeout_seconds",
    )
    .await;
}

#[test]
fn try_handler_with_definition_overrides_rejects_invalid_timeout_override() {
    assert_invalid_override(
        JobCatalogDefinitionOverrides::new().timeout_seconds(0),
        "default_timeout_seconds",
    );
}

#[test]
fn try_handler_with_definition_overrides_rejects_invalid_version_override() {
    assert_invalid_override(JobCatalogDefinitionOverrides::new().version(0), "version");
}

#[test]
fn try_handler_with_definition_overrides_rejects_invalid_max_attempts_override() {
    assert_invalid_override(
        JobCatalogDefinitionOverrides::new().max_attempts(0),
        "max_attempts",
    );
}

fn assert_invalid_override(overrides: JobCatalogDefinitionOverrides, expected_field: &str) {
    let error = JobCatalog::new()
        .try_handler_with_definition_overrides(handler(CATALOG_TEST_JOB), overrides)
        .expect_err("invalid definition overrides");
    assert!(
        matches!(
            error,
            CatalogError::InvalidJobDefinitionValue { ref job_type, field }
                if job_type == CATALOG_TEST_JOB && field == expected_field
        ),
        "{error:?}"
    );
}

async fn assert_invalid_defaults(prefix: &str, defaults: JobCatalogDefaults, expected_field: &str) {
    let (pool, database) = setup_ephemeral_pool(prefix, 4).await;
    let error = test_catalog()
        .defaults(defaults)
        .sync_definitions(&pool)
        .await
        .expect_err("invalid defaults");
    assert!(
        matches!(error, CatalogError::InvalidDefinitionValue { field } if field == expected_field),
        "{error:?}"
    );
    let definition = get_job_definition_by_type(&pool, JobType::new(CATALOG_TEST_JOB))
        .await
        .expect("load definition");
    assert!(definition.is_none(), "invalid sync should not write rows");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_rejects_zero_version_before_database_write() {
    assert_invalid_defaults(
        "runtime_catalog_invalid_version",
        JobCatalogDefaults::new().version(0),
        "version",
    )
    .await;
}

#[tokio::test]
async fn sync_definitions_rejects_zero_max_attempts_before_database_write() {
    assert_invalid_defaults(
        "runtime_catalog_invalid_attempts",
        JobCatalogDefaults::new().max_attempts(0),
        "max_attempts",
    )
    .await;
}

#[tokio::test]
async fn unchanged_definition_syncs_do_not_wait_for_an_open_enqueue() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_noop_sync_lock", 4).await;
    let catalog = test_catalog();
    let scope = JobCatalogSyncScope::job_type(CATALOG_TEST_JOB).expect("definition scope");
    sync_definitions(&pool, &catalog).await;

    let payload = json!({});
    let job = queued_job(JobType::new(CATALOG_TEST_JOB), &payload);
    let mut producer = pool.begin().await.expect("begin producer transaction");
    enqueue_job_tx(&mut producer, &job)
        .await
        .expect("enqueue without committing");

    timeout(Duration::from_secs(5), async {
        sync_definitions(&pool, &catalog).await;
        catalog
            .sync_definitions_exact(&pool, &scope)
            .await
            .expect("exact sync");
    })
    .await
    .expect("an unchanged definition must not wait for a producer transaction");

    let changed = test_catalog().defaults(JobCatalogDefaults::new().max_attempts(9));
    assert_waits_for_lock(&mut producer, changed.sync_definitions(&pool)).await;

    producer.rollback().await.expect("release producer");
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn concurrent_identical_definition_upserts_do_not_rewind_updated_at() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_concurrent_upsert_ts", 4).await;
    for (job_type, mode) in [
        (
            CATALOG_TEST_JOB,
            JobDefinitionCatalogSyncMode::PreserveExistingEnabledForEnabledDefinitions,
        ),
        (
            CATALOG_OTHER_JOB,
            JobDefinitionCatalogSyncMode::RestoreCatalogEnabledState,
        ),
    ] {
        let definition = JobDefinitionUpsert {
            job_type: JobType::new(job_type),
            version: 1,
            max_attempts: 5,
            default_timeout_seconds: 120,
            default_priority: 10,
            is_enabled: true,
        };
        let mut earlier = pool.begin().await.expect("begin earlier transaction");
        let earlier_now: chrono::DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&mut *earlier)
            .await
            .expect("read earlier transaction timestamp");

        tokio::time::sleep(Duration::from_millis(20)).await;

        let mut later = pool.begin().await.expect("begin later transaction");
        sync_catalog_job_definitions_tx(&mut later, std::slice::from_ref(&definition), mode)
            .await
            .expect("insert definition in later transaction");

        let mut earlier_task = tokio::spawn(async move {
            sync_catalog_job_definitions_tx(&mut earlier, std::slice::from_ref(&definition), mode)
                .await
                .expect("conflicting identical upsert");
            earlier.commit().await.expect("commit earlier transaction");
        });
        assert_waits_for_lock(&mut later, &mut earlier_task).await;

        later.commit().await.expect("commit later transaction");
        timeout(Duration::from_secs(5), earlier_task)
            .await
            .expect("earlier upsert should finish after commit")
            .expect("earlier upsert task should not panic");

        let stored = stored_definition(&pool, job_type).await;
        assert!(stored.created_at > earlier_now, "{job_type}");
        assert_eq!(stored.updated_at, stored.created_at, "{job_type}");
    }
    teardown_ephemeral_pool(pool, database).await;
}
