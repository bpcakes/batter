use super::*;

#[tokio::test]
async fn additive_migrations_are_required_by_startup_but_not_the_custom_compatibility_fence() {
    let harness = TestHarness::fresh("summary_index_startup").await;
    record_postgres_18_server_version(&harness.pool, "summary index startup guard").await;
    apply_runledger_migrations_through(
        &harness.pool,
        WORKFLOW_STEP_JOB_LINK_CONTRACT_MIGRATION_VERSION,
    )
    .await;
    let error = ensure_schema_compatible_after_idempotency_cutover(&harness.pool)
        .await
        .expect_err("current startup must require the additive index migration");
    assert!(
        matches!(
            error,
            SchemaCompatibilityError::Incompatible(sqlx::migrate::MigrateError::VersionTooNew(
                JOB_SUMMARY_PAGINATION_MIGRATION_VERSION,
                _
            ))
        ),
        "unexpected startup error: {error}"
    );
    apply_runledger_migration(&harness.pool, JOB_SUMMARY_PAGINATION_MIGRATION_VERSION).await;
    let error = ensure_schema_compatible_after_idempotency_cutover(&harness.pool)
        .await
        .expect_err("current startup must require the claim-generation migration");
    assert!(
        matches!(
            error,
            SchemaCompatibilityError::Incompatible(MigrateError::VersionTooNew(
                JOB_CLAIM_GENERATION_MIGRATION_VERSION,
                JOB_SUMMARY_PAGINATION_MIGRATION_VERSION
            ))
        ),
        "unexpected startup error: {error}"
    );
    // A prior exact-role deployment revoked PUBLIC privileges on routines that
    // existed then. PostgreSQL applies its defaults to newly created routines.
    sqlx::query("REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA public FROM PUBLIC")
        .execute(&harness.pool)
        .await
        .expect("apply pre-upgrade routine policy");
    apply_runledger_migration(&harness.pool, JOB_CLAIM_GENERATION_MIGRATION_VERSION).await;
    assert!(public_can_execute_trigger(&harness.pool).await);
    for version in REAPER_MIGRATIONS {
        let error = ensure_schema_compatible_after_idempotency_cutover(&harness.pool)
            .await
            .expect_err("current startup requires each reaper migration in order");
        assert!(matches!(error,
            SchemaCompatibilityError::Incompatible(MigrateError::VersionTooNew(missing, _))
                if missing == version
        ));
        apply_runledger_migration(&harness.pool, version).await;
        assert!(!public_can_execute_trigger(&harness.pool).await);
    }
    ensure_schema_compatible_after_idempotency_cutover(&harness.pool)
        .await
        .expect("startup accepts SQLx history without a custom fence entry");
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM runledger_migration_history WHERE version = ANY($1))",
    )
    .bind([
        JOB_SUMMARY_PAGINATION_MIGRATION_VERSION,
        JOB_CLAIM_GENERATION_MIGRATION_VERSION,
        202612010001,
        202612010002,
        202612010003,
    ])
    .fetch_one(&harness.pool)
    .await
    .expect("custom fence");
    assert!(!recorded);
    harness.teardown().await;
}

async fn public_can_execute_trigger(pool: &PgPool) -> bool {
    sqlx::query_scalar(
        "SELECT has_function_privilege('public', 'record_job_queue_status_transition()', 'EXECUTE')",
    )
    .fetch_one(pool)
    .await
    .expect("read status trigger function ACL")
}

pub(super) async fn prepare_and_adopt_reaper_index(pool: &PgPool) {
    use runledger_postgres::prepare_online_indexes_for_external_migrator;

    let [column, validation, index] = REAPER_MIGRATIONS;
    let database = support::profiled_database(pool).await;
    let name = "idx_job_queue_reap_due";
    // The expand-only schema has a populated queue and retains the old writers.
    for prerequisite in [column, validation] {
        let report = prepare_online_indexes_for_external_migrator(&database)
            .await
            .expect("inspect the pending index");
        assert_eq!(report.deferred(), [name]);
        assert!(report.built().is_empty());
        apply_runledger_migration(pool, prerequisite).await;
    }
    let report = prepare_online_indexes_for_external_migrator(&database)
        .await
        .expect("prepare on the validated expand-only schema");
    assert_eq!(report.built(), [name]);
    assert!(report.deferred().is_empty() && report.external_build_blocks().is_empty());
    let oid = || {
        sqlx::query_scalar::<_, i64>("SELECT 'idx_job_queue_reap_due'::regclass::oid::bigint")
            .fetch_one(pool)
    };
    let prepared = oid().await.expect("prepared index OID");
    let report = prepare_online_indexes_for_external_migrator(&database)
        .await
        .expect("repeat preparation while the migration is pending");
    assert_eq!(report.already_valid(), [name]);
    apply_runledger_migration(pool, index).await;
    assert_eq!(oid().await.expect("adopted index OID"), prepared);
    assert!(job_queue_workflow_step_id_exists(pool).await);
    database.pool().close().await;
}
