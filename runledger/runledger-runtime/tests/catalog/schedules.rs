use super::*;
use chrono::{DateTime, SubsecRound as _};
use runledger_postgres::jobs::{
    get_job_schedule_by_name, set_job_schedule_active, set_job_schedule_next_fire_at,
};
use runledger_runtime::catalog::{
    CatalogJobScheduleSpec, JobCatalogScheduleSyncScope, JobCatalogSyncScope,
};
use std::sync::LazyLock;

static CATALOG_SYNC_PAYLOAD: LazyLock<Value> =
    LazyLock::new(|| json!({ "source": "catalog-sync" }));

fn fixed_utc(input: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(input)
        .expect("valid fixed timestamp")
        .with_timezone(&Utc)
}

async fn read_schedule_state(pool: &DbPool, name: &str) -> (bool, DateTime<Utc>) {
    let schedule = get_job_schedule_by_name(pool, name)
        .await
        .expect("read schedule state")
        .expect("schedule exists");
    (schedule.is_active, schedule.next_fire_at)
}

fn catalog_schedule_spec(name: &'static str, is_active: bool) -> CatalogJobScheduleSpec<'static> {
    CatalogJobScheduleSpec {
        name,
        job_type: CATALOG_TEST_JOB,
        cron_expr: "0 * * * * *",
        payload_template: &CATALOG_SYNC_PAYLOAD,
        is_active,
        organization_id: None,
        max_jitter_seconds: 0,
        next_fire_at: None,
    }
}

#[tokio::test]
async fn sync_schedules_with_activates_schedule_after_definitions_sync() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_schedules", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;

    let spec = catalog_schedule_spec("catalog-sync-schedule", true);
    catalog
        .sync_schedules_with(&pool, &[spec])
        .await
        .expect("sync schedules");

    let (is_active, _) = read_schedule_state(&pool, "catalog-sync-schedule").await;
    assert!(is_active);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_uses_catalog_registered_specs() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_registered", 4).await;

    let catalog =
        test_catalog().schedule(catalog_schedule_spec("catalog-registered-schedule", true));
    sync_definitions(&pool, &catalog).await;
    let report = catalog
        .sync_schedules(&pool)
        .await
        .expect("sync registered schedules");
    assert_eq!(
        report.synced_schedule_names,
        vec!["catalog-registered-schedule"]
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_exact_uses_registered_specs_and_derived_scope() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_registered_exact", 4).await;

    let catalog = test_catalog().schedule(catalog_schedule_spec(
        "catalog-registered-exact-schedule",
        true,
    ));
    sync_definitions(&pool, &catalog).await;

    let scope = catalog
        .schedule_sync_scope()
        .expect("derive registered schedule scope");
    let report = catalog
        .sync_schedules_exact(&pool, &scope)
        .await
        .expect("exact sync registered schedules");
    assert_eq!(
        report.synced_schedule_names,
        vec!["catalog-registered-exact-schedule"]
    );
    assert!(report.deactivated_absent_schedule_names.is_empty());

    let (is_active, _) = read_schedule_state(&pool, "catalog-registered-exact-schedule").await;
    assert!(is_active);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_exact_with_rejects_dynamic_specs_outside_derived_scope() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_sync_derived_scope_extra_spec", 4).await;

    let catalog = test_catalog().schedule(catalog_schedule_spec(
        "catalog-registered-scope-schedule",
        true,
    ));

    let scope = catalog
        .schedule_sync_scope()
        .expect("derive registered schedule scope");
    let error = catalog
        .sync_schedules_exact_with(
            &pool,
            &scope,
            &[
                catalog_schedule_spec("catalog-registered-scope-schedule", true),
                catalog_schedule_spec("catalog-dynamic-outside-derived-scope", true),
            ],
        )
        .await
        .expect_err("dynamic spec outside derived scope");

    assert!(matches!(
        error,
        CatalogError::ScheduleNameOutsideExactSyncScope {
            name
        } if name == "catalog-dynamic-outside-derived-scope"
    ));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_with_rejects_unknown_job_type_before_database() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_unknown_job", 4).await;

    let catalog = test_catalog();
    let payload = json!({});
    let error = catalog
        .sync_schedules_with(
            &pool,
            &[CatalogJobScheduleSpec {
                job_type: "jobs.missing",
                payload_template: &payload,
                ..catalog_schedule_spec("missing-job-schedule", true)
            }],
        )
        .await
        .expect_err("unknown job type");
    assert!(matches!(error, CatalogError::UnknownJobType { .. }));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_with_rejects_disabled_job_type_before_database() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_disabled_job", 4).await;

    let catalog = test_catalog().defaults(JobCatalogDefaults::new().enabled(false));
    sync_definitions(&pool, &catalog).await;

    let error = catalog
        .sync_schedules_with(
            &pool,
            &[catalog_schedule_spec("disabled-job-schedule", true)],
        )
        .await
        .expect_err("disabled job type");
    assert!(matches!(error, CatalogError::DisabledJobType { .. }));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_rejects_duplicate_names_in_sync_batch() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_duplicate_batch", 4).await;

    let catalog = test_catalog();
    let first = catalog_schedule_spec("duplicate-batch-schedule", true);
    let second = catalog_schedule_spec("duplicate-batch-schedule", false);
    let error = catalog
        .sync_schedules_with(&pool, &[first, second])
        .await
        .expect_err("duplicate schedule name in sync batch");
    assert!(matches!(
        error,
        CatalogError::DuplicateScheduleNameInSyncBatch { .. }
    ));

    teardown_ephemeral_pool(pool, database).await;
}

#[test]
fn sync_schedules_rejects_duplicate_names_on_catalog() {
    let catalog = test_catalog();
    let spec = catalog_schedule_spec("duplicate-schedule", true);
    let error = catalog
        .try_schedule(spec)
        .and_then(|catalog| {
            catalog.try_schedule(catalog_schedule_spec("duplicate-schedule", false))
        })
        .expect_err("duplicate schedule name on catalog");
    assert!(matches!(error, CatalogError::DuplicateScheduleName { .. }));
}

#[tokio::test]
async fn sync_schedules_exact_deactivates_absent_scoped_schedules() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_schedules_exact", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;

    catalog
        .sync_schedules_with(
            &pool,
            &[
                catalog_schedule_spec("catalog-present-schedule", true),
                catalog_schedule_spec("catalog-absent-schedule", true),
            ],
        )
        .await
        .expect("seed schedules");

    let scope = JobCatalogScheduleSyncScope::schedule_names([
        "catalog-present-schedule",
        "catalog-absent-schedule",
    ])
    .expect("schedule scope");
    let report = catalog
        .sync_schedules_exact_with(
            &pool,
            &scope,
            &[catalog_schedule_spec("catalog-present-schedule", true)],
        )
        .await
        .expect("exact schedule sync");
    assert_eq!(
        report.deactivated_absent_schedule_names,
        vec!["catalog-absent-schedule"]
    );

    let (is_active, _) = read_schedule_state(&pool, "catalog-absent-schedule").await;
    assert!(!is_active);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_exact_waits_for_schedule_table_lock() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_sync_schedule_exact_lock", 4).await;

    let catalog = test_catalog();
    let scope = JobCatalogScheduleSyncScope::schedule_name("catalog-lock-schedule")
        .expect("schedule scope");

    assert_schedule_lock_wait(&pool, || {
        catalog.sync_schedules_exact_with(&pool, &scope, &[])
    })
    .await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_exact_with_empty_specs_deactivates_scope() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_sync_schedules_exact_empty_specs", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;
    catalog
        .sync_schedules_with(
            &pool,
            &[
                catalog_schedule_spec("catalog-empty-exact-b", true),
                catalog_schedule_spec("catalog-empty-exact-a", true),
            ],
        )
        .await
        .expect("seed schedules");

    let scope = JobCatalogScheduleSyncScope::schedule_names([
        "catalog-empty-exact-a",
        "catalog-empty-exact-b",
    ])
    .expect("schedule scope");
    let report = catalog
        .sync_schedules_exact_with(&pool, &scope, &[])
        .await
        .expect("exact schedule sync");
    assert_eq!(
        report.deactivated_absent_schedule_names,
        vec!["catalog-empty-exact-a", "catalog-empty-exact-b"]
    );

    let (first_active, _) = read_schedule_state(&pool, "catalog-empty-exact-a").await;
    let (second_active, _) = read_schedule_state(&pool, "catalog-empty-exact-b").await;
    assert!(!first_active);
    assert!(!second_active);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_exact_rejects_specs_outside_scope() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_schedules_scope", 4).await;

    let catalog = test_catalog();
    let scope = JobCatalogScheduleSyncScope::schedule_name("catalog-present-schedule")
        .expect("schedule scope");
    let error = catalog
        .sync_schedules_exact_with(
            &pool,
            &scope,
            &[catalog_schedule_spec("catalog-out-of-scope-schedule", true)],
        )
        .await
        .expect_err("out-of-scope schedule");
    assert!(matches!(
        error,
        CatalogError::ScheduleNameOutsideExactSyncScope { .. }
    ));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_reports_failing_schedule_name() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_sync_schedule_error_name", 4).await;

    let catalog = test_catalog();
    let error = catalog
        .sync_schedules_with(
            &pool,
            &[catalog_schedule_spec(
                "catalog-missing-definition-schedule",
                true,
            )],
        )
        .await
        .expect_err("missing database definition");

    match error {
        CatalogError::ScheduleSyncEntryFailure { name, source } => {
            assert_eq!(name, "catalog-missing-definition-schedule");
            assert!(
                matches!(
                    source.as_ref(),
                    runledger_postgres::Error::QueryError(error)
                        if error.code() == "job_schedule.definition_not_found_or_disabled"
                ),
                "{source:?}"
            );
        }
        other => panic!("expected schedule entry sync failure, got {other:?}"),
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_preserves_next_fire_at_when_cron_is_unchanged() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_sync_schedules_preserve_cursor", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;

    let mut spec = catalog_schedule_spec("catalog-cursor-schedule", true);
    spec.next_fire_at = Some(fixed_utc("2099-05-26T12:00:00Z"));
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&spec))
        .await
        .expect("first schedule sync");

    spec.next_fire_at = Some(fixed_utc("2099-05-26T14:00:00Z"));
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&spec))
        .await
        .expect("second schedule sync");

    let (_, next_fire_at) = read_schedule_state(&pool, "catalog-cursor-schedule").await;
    assert_eq!(next_fire_at, fixed_utc("2099-05-26T12:00:00Z"));

    spec.cron_expr = "0 30 * * * *";
    spec.next_fire_at = Some(fixed_utc("2099-05-26T13:00:00Z"));
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&spec))
        .await
        .expect("third schedule sync");

    let (_, next_fire_at) = read_schedule_state(&pool, "catalog-cursor-schedule").await;
    assert_eq!(next_fire_at, fixed_utc("2099-05-26T13:00:00Z"));

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_moves_a_changed_cron_to_its_next_occurrence() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_changed_cron", 4).await;
    let name = "catalog-changed-cron-schedule";
    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;
    let mut spec = catalog_schedule_spec(name, true);
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&spec))
        .await
        .expect("insert schedule");
    assert!(read_schedule_state(&pool, name).await.1 <= Utc::now());
    set_job_schedule_next_fire_at(&pool, name, fixed_utc("2099-01-03T00:00:00Z"))
        .await
        .expect("move past the first fire");

    let old = ("0 0 0 1 1 * 2099", "2099-01-01T00:00:00Z");
    let new = ("0 0 0 2 1 * 2099", "2099-01-02T00:00:00Z");
    for (cron_expr, next_occurrence) in [old, new, old] {
        spec.cron_expr = cron_expr;
        catalog
            .sync_schedules_with(&pool, std::slice::from_ref(&spec))
            .await
            .expect("sync changed cron");
        assert_eq!(
            read_schedule_state(&pool, name).await.1,
            fixed_utc(next_occurrence)
        );
    }

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_changed_cron_keeps_an_owed_run_only_of_an_active_schedule_without_a_later_start() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_owed_run", 4).await;
    let catalog = test_catalog().handler(handler(CATALOG_OTHER_JOB));
    sync_definitions(&pool, &catalog).await;
    let overdue = fixed_utc("2026-01-01T00:00:00Z");
    let later = fixed_utc("2099-06-01T00:00:00Z");
    let next = fixed_utc("2099-01-02T00:00:00Z");
    for (name, stored_active, requested_active, requested_start, expected) in [
        ("owed", true, true, None, overdue),
        ("owed-with-later-start", true, true, Some(later), later),
        ("deactivated", true, false, None, next),
        ("paused", false, true, None, next),
    ] {
        let mut spec = catalog_schedule_spec(name, stored_active);
        catalog
            .sync_schedules_with(&pool, std::slice::from_ref(&spec))
            .await
            .expect("insert schedule");
        set_job_schedule_next_fire_at(&pool, name, overdue)
            .await
            .expect("make the schedule overdue");

        spec.cron_expr = "0 0 0 2 1 * 2099";
        spec.next_fire_at = requested_start;
        spec.is_active = requested_active;
        catalog
            .sync_schedules_with(&pool, std::slice::from_ref(&spec))
            .await
            .expect("sync changed cron");
        assert_eq!(
            read_schedule_state(&pool, name).await,
            (requested_active, expected),
            "{name}"
        );
    }

    let mut reactivate = catalog_schedule_spec("deactivated", true);
    reactivate.cron_expr = "0 0 0 2 1 * 2099";
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&reactivate))
        .await
        .expect("reactivate schedule");
    assert_eq!(
        read_schedule_state(&pool, "deactivated").await,
        (true, next)
    );

    let mut disabled_spec = CatalogJobScheduleSpec {
        job_type: CATALOG_OTHER_JOB,
        ..catalog_schedule_spec("disabled-definition-owed", true)
    };
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&disabled_spec))
        .await
        .expect("insert schedule for disabled definition");
    set_job_schedule_next_fire_at(&pool, disabled_spec.name, overdue)
        .await
        .expect("make disabled-definition schedule overdue");
    sqlx::query("UPDATE job_definitions SET is_enabled = false WHERE job_type = $1")
        .bind(CATALOG_OTHER_JOB)
        .execute(&pool)
        .await
        .expect("disable definition");
    disabled_spec.cron_expr = "0 0 0 2 1 * 2099";
    let report = catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&disabled_spec))
        .await
        .expect("sync changed cron for disabled definition");
    assert_eq!(
        report.disabled_definition_schedule_names,
        [disabled_spec.name]
    );
    assert_eq!(
        read_schedule_state(&pool, disabled_spec.name).await,
        (false, next)
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn a_run_that_falls_due_while_schedule_sync_waits_for_its_lock_is_kept() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_due_in_wait", 4).await;
    let name = "catalog-due-in-wait-schedule";
    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;
    let mut spec = catalog_schedule_spec(name, true);
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&spec))
        .await
        .expect("insert schedule");

    let mut blocker = pool.begin().await.expect("begin blocker");
    sqlx::query("LOCK TABLE job_schedules IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .expect("block schedule sync");
    spec.cron_expr = "0 0 0 2 1 * 2099";
    let sync_pool = pool.clone();
    let sync_catalog = catalog.clone();
    let mut sync_task = tokio::spawn(async move {
        sync_catalog
            .sync_schedules_with(&sync_pool, std::slice::from_ref(&spec))
            .await
    });
    assert_waits_for_lock(&mut blocker, &mut sync_task).await;

    let due = Utc::now().trunc_subsecs(6) + chrono::Duration::milliseconds(500);
    sqlx::query("UPDATE job_schedules SET next_fire_at = $1 WHERE name = $2")
        .bind(due)
        .bind(name)
        .execute(&mut *blocker)
        .await
        .expect("schedule a run inside the wait");
    while Utc::now().trunc_subsecs(6) <= due {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    blocker.commit().await.expect("release schedule sync");
    timeout(Duration::from_secs(5), sync_task)
        .await
        .expect("schedule sync should finish after lock release")
        .expect("schedule sync task should not panic")
        .expect("sync changed cron");

    assert_eq!(read_schedule_state(&pool, name).await, (true, due));
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_is_idempotent() {
    let (pool, database) =
        setup_ephemeral_pool("runtime_catalog_sync_schedules_idempotent", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;

    let spec = catalog_schedule_spec("catalog-idempotent-schedule", true);
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&spec))
        .await
        .expect("first schedule sync");
    catalog
        .sync_schedules_with(&pool, std::slice::from_ref(&spec))
        .await
        .expect("second schedule sync");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_with_applies_is_active_false() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_schedules_inactive", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;

    catalog
        .sync_schedules_with(
            &pool,
            &[catalog_schedule_spec("catalog-flagged-schedule", true)],
        )
        .await
        .expect("activate schedule");
    catalog
        .sync_schedules_with(
            &pool,
            &[catalog_schedule_spec("catalog-flagged-schedule", false)],
        )
        .await
        .expect("deactivate schedule");

    let (is_active, _) = read_schedule_state(&pool, "catalog-flagged-schedule").await;
    assert!(!is_active);

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_schedules_keeps_a_schedule_of_an_operator_disabled_job_inactive() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_sync_paused_job", 4).await;
    let paused = "catalog-paused-schedule";
    let running = "catalog-running-schedule";
    let catalog = test_catalog()
        .handler(handler(CATALOG_OTHER_JOB))
        .schedule(catalog_schedule_spec(paused, true))
        .schedule(CatalogJobScheduleSpec {
            job_type: CATALOG_OTHER_JOB,
            ..catalog_schedule_spec(running, true)
        });
    sync_definitions(&pool, &catalog).await;
    catalog.sync_schedules(&pool).await.expect("first start");
    set_job_schedule_active(&pool, paused, false)
        .await
        .expect("operator pause");
    disable_definition(&pool, CATALOG_TEST_JOB).await;

    sync_definitions(&pool, &catalog).await;
    let scope = catalog.schedule_sync_scope().expect("schedule scope");
    for report in [
        catalog.sync_schedules(&pool).await,
        catalog.sync_schedules_exact(&pool, &scope).await,
    ] {
        let report = report.expect("next start");
        assert_eq!(report.synced_schedule_names, [paused, running]);
        assert_eq!(report.disabled_definition_schedule_names, [paused]);
        assert!(report.deactivated_absent_schedule_names.is_empty());
    }
    assert!(!read_schedule_state(&pool, paused).await.0);
    assert!(read_schedule_state(&pool, running).await.0);

    let scope = JobCatalogSyncScope::job_types([CATALOG_TEST_JOB, CATALOG_OTHER_JOB])
        .expect("definition scope");
    catalog
        .sync_definitions_exact(&pool, &scope)
        .await
        .expect("re-enable the definition");
    let report = catalog.sync_schedules(&pool).await.expect("resumed start");
    assert!(report.disabled_definition_schedule_names.is_empty());
    assert!(read_schedule_state(&pool, paused).await.0);

    teardown_ephemeral_pool(pool, database).await;
}
