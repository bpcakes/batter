use super::*;
use runledger_runtime::catalog::JobCatalogSyncScope;

const CATALOG_THIRD_JOB: &str = "jobs.catalog.third";

fn test_job_scope() -> JobCatalogSyncScope {
    JobCatalogSyncScope::job_type(CATALOG_TEST_JOB).expect("valid scope")
}

fn test_and_other_scope() -> JobCatalogSyncScope {
    JobCatalogSyncScope::job_types([CATALOG_TEST_JOB, CATALOG_OTHER_JOB]).expect("valid scope")
}

fn all_jobs_scope() -> JobCatalogSyncScope {
    JobCatalogSyncScope::job_types([CATALOG_TEST_JOB, CATALOG_OTHER_JOB, CATALOG_THIRD_JOB])
        .expect("valid scope")
}

#[tokio::test]
async fn sync_definitions_exact_disables_absent_job_definitions() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact", 4).await;

    let third_catalog = JobCatalog::new().handler(handler(CATALOG_THIRD_JOB));
    sync_definitions(&pool, &third_catalog).await;
    let old_catalog = JobCatalog::new().handler(handler(CATALOG_OTHER_JOB));
    sync_definitions(&pool, &old_catalog).await;

    let catalog = test_catalog();
    let report = catalog
        .sync_definitions_exact(&pool, &all_jobs_scope())
        .await
        .expect("exact sync definitions");
    assert_eq!(
        report.disabled_absent_job_types,
        vec![CATALOG_OTHER_JOB, CATALOG_THIRD_JOB]
    );
    assert!(report.disabled_catalog_job_types.is_empty());

    let old_definition = stored_definition(&pool, CATALOG_OTHER_JOB).await;
    assert!(
        !old_definition.is_enabled,
        "absent definition should be disabled"
    );

    let current_definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        current_definition.is_enabled,
        "catalog definition should stay enabled"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_waits_for_schedule_table_lock_before_disabling() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact_lock", 4).await;

    let catalog = test_catalog();
    let scope = test_and_other_scope();

    assert_schedule_lock_wait(&pool, || catalog.sync_definitions_exact(&pool, &scope)).await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_rejects_empty_catalog() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact_empty", 4).await;

    let error = JobCatalog::new()
        .sync_definitions_exact(&pool, &test_job_scope())
        .await
        .expect_err("empty exact catalog");
    assert!(matches!(error, CatalogError::EmptyExactSyncCatalog));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_rejects_catalog_jobs_outside_scope() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact_scope", 4).await;

    let catalog = test_catalog();
    let error = catalog
        .sync_definitions_exact(
            &pool,
            &JobCatalogSyncScope::job_type(CATALOG_OTHER_JOB).expect("valid scope"),
        )
        .await
        .expect_err("out of scope catalog job");
    assert!(matches!(
        error,
        CatalogError::JobTypeOutsideExactSyncScope { .. }
    ));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_rejects_active_schedules_for_absent_job_types() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact_active_schedule", 4).await;

    let old_catalog = JobCatalog::new().handler(handler(CATALOG_OTHER_JOB));
    sync_definitions(&pool, &old_catalog).await;

    seed_active_schedule(
        &pool,
        &old_catalog,
        CATALOG_OTHER_JOB,
        "catalog-old-schedule",
    )
    .await;

    let catalog = test_catalog();
    let error = catalog
        .sync_definitions_exact(&pool, &test_and_other_scope())
        .await
        .expect_err("active schedule should block exact sync");
    assert!(matches!(
        error,
        CatalogError::ActiveScheduleForAbsentJobType {
            schedule_name,
            job_type,
        } if schedule_name == "catalog-old-schedule" && job_type == CATALOG_OTHER_JOB
    ));

    let old_definition = stored_definition(&pool, CATALOG_OTHER_JOB).await;
    assert!(
        old_definition.is_enabled,
        "blocked exact sync should not disable active scheduled jobs"
    );
    let current_definition = get_job_definition_by_type(&pool, JobType::new(CATALOG_TEST_JOB))
        .await
        .expect("load catalog definition");
    assert!(
        current_definition.is_none(),
        "blocked exact sync should roll back catalog job upserts"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_allows_active_schedules_for_already_disabled_absent_job_types() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_exact_disabled_absent_schedule", 4).await;

    let old_catalog = JobCatalog::new().handler(handler(CATALOG_OTHER_JOB));
    sync_definitions(&pool, &old_catalog).await;
    disable_definition(&pool, CATALOG_OTHER_JOB).await;

    let schedule_payload = json!({});
    let old_schedule = old_catalog
        .job_schedule(&schedule_input(
            "catalog-disabled-absent-schedule",
            CATALOG_OTHER_JOB,
            &schedule_payload,
        ))
        .expect("old schedule input");
    sqlx::query(
        "INSERT INTO job_schedules (
            name,
            job_type,
            organization_id,
            payload_template,
            cron_expr,
            timezone,
            is_active,
            next_fire_at,
            max_jitter_seconds
         )
         VALUES ($1, $2, $3, $4::jsonb, $5, 'UTC', $6, $7, $8)",
    )
    .bind(old_schedule.name)
    .bind(old_schedule.job_type.as_str())
    .bind(old_schedule.organization_id)
    .bind(old_schedule.payload_template)
    .bind(old_schedule.cron_expr)
    .bind(old_schedule.is_active)
    .bind(old_schedule.next_fire_at)
    .bind(old_schedule.max_jitter_seconds)
    .execute(&pool)
    .await
    .expect("insert legacy active schedule");

    let catalog = test_catalog();
    let report = catalog
        .sync_definitions_exact(&pool, &test_and_other_scope())
        .await
        .expect("already-disabled absent schedules should not block exact sync");
    assert!(report.disabled_absent_job_types.is_empty());
    assert!(report.disabled_catalog_job_types.is_empty());

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_reenables_reintroduced_catalog_jobs() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact_reintroduced", 4).await;

    let old_catalog = JobCatalog::new().handler(handler(CATALOG_OTHER_JOB));
    sync_definitions(&pool, &old_catalog).await;
    let catalog = test_catalog();
    catalog
        .sync_definitions_exact(&pool, &test_and_other_scope())
        .await
        .expect("exact sync disables old definition");

    let reintroduced = JobCatalog::new().handler(handler(CATALOG_OTHER_JOB));
    let report = reintroduced
        .sync_definitions_exact(
            &pool,
            &JobCatalogSyncScope::job_type(CATALOG_OTHER_JOB).expect("valid scope"),
        )
        .await
        .expect("exact sync reintroduces old definition");
    assert!(report.disabled_absent_job_types.is_empty());
    assert!(report.disabled_catalog_job_types.is_empty());

    let definition = stored_definition(&pool, CATALOG_OTHER_JOB).await;
    assert!(
        definition.is_enabled,
        "exact sync should re-enable a reintroduced catalog job"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_restores_operator_disabled_catalog_jobs() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact_restores_pause", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;
    disable_definition(&pool, CATALOG_TEST_JOB).await;

    catalog
        .sync_definitions_exact(&pool, &test_job_scope())
        .await
        .expect("exact sync restores catalog enabled state");

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        definition.is_enabled,
        "exact sync should restore an operator-disabled catalog job from catalog defaults"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_restores_enabled_job_override() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_exact_restores_enabled_override", 4).await;

    let catalog = JobCatalog::new()
        .defaults(JobCatalogDefaults::new().enabled(false))
        .handler_with_definition_overrides(
            handler(CATALOG_TEST_JOB),
            JobCatalogDefinitionOverrides::new().enabled(true),
        );
    sync_definitions(&pool, &catalog).await;
    disable_definition(&pool, CATALOG_TEST_JOB).await;

    let report = catalog
        .sync_definitions_exact(&pool, &test_job_scope())
        .await
        .expect("exact sync restores enabled override");
    assert!(report.disabled_absent_job_types.is_empty());
    assert!(report.disabled_catalog_job_types.is_empty());

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        definition.is_enabled,
        "exact sync should restore enabled state from job-specific overrides"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_rejects_disabled_catalog_job_with_active_schedule() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_exact_disabled_active_schedule", 4).await;

    let name = "catalog-exact-disabled-schedule";
    seed_scheduled_job(&pool, name).await;

    let disabled_catalog = test_catalog().defaults(JobCatalogDefaults::new().enabled(false));
    let error = disabled_catalog
        .sync_definitions_exact(&pool, &test_job_scope())
        .await
        .expect_err("active schedule should block exact disabled sync");
    assert_disable_blocked(&pool, name, error).await;

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_can_disable_catalog_jobs_without_active_schedules() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_exact_disabled_no_schedule", 4).await;

    let old_catalog = JobCatalog::new().handler(handler(CATALOG_OTHER_JOB));
    sync_definitions(&pool, &old_catalog).await;

    let disabled_catalog = test_catalog()
        .handler(handler(CATALOG_OTHER_JOB))
        .handler(handler(CATALOG_THIRD_JOB))
        .defaults(JobCatalogDefaults::new().enabled(false));
    let third_catalog = JobCatalog::new().handler(handler(CATALOG_THIRD_JOB));
    sync_definitions(&pool, &third_catalog).await;
    disable_definition(&pool, CATALOG_THIRD_JOB).await;

    let report = disabled_catalog
        .sync_definitions_exact(&pool, &all_jobs_scope())
        .await
        .expect("exact disabled sync without active schedules");
    assert!(report.disabled_absent_job_types.is_empty());
    assert_eq!(
        report.disabled_catalog_job_types,
        vec![CATALOG_OTHER_JOB, CATALOG_TEST_JOB]
    );

    let catalog_definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        !catalog_definition.is_enabled,
        "disabled catalog sync should disable its registered definition"
    );

    let absent_definition = stored_definition(&pool, CATALOG_OTHER_JOB).await;
    assert!(
        !absent_definition.is_enabled,
        "exact disabled sync should disable previously enabled catalog definitions"
    );

    let already_disabled_definition = stored_definition(&pool, CATALOG_THIRD_JOB).await;
    assert!(
        !already_disabled_definition.is_enabled,
        "exact disabled sync should leave already disabled catalog definitions disabled"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_definitions_exact_writes_disabled_job_override_without_active_schedules() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_exact_disabled_override", 4).await;

    let old_catalog = test_catalog();
    sync_definitions(&pool, &old_catalog).await;

    let disabled_catalog = JobCatalog::new().handler_with_definition_overrides(
        handler(CATALOG_TEST_JOB),
        JobCatalogDefinitionOverrides::new().enabled(false),
    );
    let report = disabled_catalog
        .sync_definitions_exact(&pool, &test_job_scope())
        .await
        .expect("exact sync disabled override without active schedules");
    assert!(report.disabled_absent_job_types.is_empty());
    assert_eq!(
        report.disabled_catalog_job_types,
        vec![CATALOG_TEST_JOB],
        "exact sync should report enabled rows changed to disabled by job overrides"
    );

    let definition = stored_definition(&pool, CATALOG_TEST_JOB).await;
    assert!(
        !definition.is_enabled,
        "exact sync should write disabled state from job-specific overrides"
    );

    teardown_ephemeral_pool(pool, database).await;
}
