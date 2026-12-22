use crate::support;

use chrono::{DateTime, Utc};
use runledger_core::jobs::{JobType, JobTypeName, WorkflowDagBuilder};
use runledger_postgres::jobs::{
    JobDefinitionCatalogSyncError, JobDefinitionCatalogSyncMode, JobDefinitionUpdate,
    JobDefinitionUpsert, JobScheduleCatalogSyncEntry, JobScheduleRecord, JobScheduleUpsert,
    claim_due_schedules_tx, deactivate_schedules_absent_from_names_tx, enqueue_job,
    enqueue_workflow_run, get_job_definition_by_type, get_job_schedule_by_name,
    mark_schedule_fired_tx, prepare_schedule_exact_sync_critical_section_tx,
    set_job_schedule_active, sync_catalog_job_definitions_exact_tx,
    sync_catalog_job_definitions_tx, sync_catalog_job_schedules_tx, update_job_definition,
    upsert_job_definition_tx, upsert_job_schedule, upsert_job_schedule_tx,
};
use runledger_postgres::{DbPool, DbTx, Error, QueryErrorCategory};
use runledger_test_support::{
    EphemeralDatabase, assert_postgres_18, assert_waits_for_lock, setup_ephemeral_pool,
    teardown_ephemeral_pool,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tokio::time::{Duration, timeout};

use support::{register_definition, test_job, test_job_definition};

const SCHEDULE_JOB: &str = "jobs.schedule.upsert_state";
const SCHEDULE_NAME: &str = "schedule-upsert-state";
const DEFINITION_DISABLE_JOB: &str = "jobs.definition.disable_guard";
const ENQUEUE_LOCK_JOB: &str = "jobs.definition.enqueue_lock";
const WORKFLOW_LOCK_JOB: &str = "jobs.definition.workflow_lock";

fn fixed_utc(input: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(input)
        .expect("valid fixed timestamp")
        .with_timezone(&Utc)
}

async fn stored_schedule(pool: &DbPool, name: &str) -> JobScheduleRecord {
    get_job_schedule_by_name(pool, name)
        .await
        .expect("read schedule state")
        .expect("schedule exists")
}

fn disabled_definition_upsert() -> JobDefinitionUpsert<'static> {
    definition_upsert(DEFINITION_DISABLE_JOB, false)
}

fn definition_upsert(job_type: &'static str, is_enabled: bool) -> JobDefinitionUpsert<'static> {
    JobDefinitionUpsert {
        default_timeout_seconds: 300,
        default_priority: 0,
        is_enabled,
        ..test_job_definition(job_type)
    }
}

async fn schedule_database(prefix: &str) -> (DbPool, EphemeralDatabase) {
    let (pool, database) = setup_ephemeral_pool(prefix, 4).await;
    register_definition(&pool, &definition_upsert(SCHEDULE_JOB, true)).await;
    (pool, database)
}

fn schedule<'a>(name: &'a str, payload: &'a Value) -> JobScheduleUpsert<'a> {
    JobScheduleUpsert {
        name,
        job_type: JobType::new(SCHEDULE_JOB),
        organization_id: None,
        payload_template: payload,
        cron_expr: "0 0 * * * *",
        is_active: true,
        next_fire_at: fixed_utc("2026-05-26T12:00:00Z"),
        max_jitter_seconds: 0,
    }
}

async fn seed_schedule(pool: &DbPool, name: &str) -> JobScheduleRecord {
    upsert_job_schedule(pool, &schedule(name, &json!({ "version": 1 })))
        .await
        .expect("insert schedule")
}

async fn deactivate_absent(pool: &DbPool, scope: &[String], present: &[String]) -> Vec<String> {
    let mut tx = pool.begin().await.expect("begin exact deactivate tx");
    let deactivated = deactivate_schedules_absent_from_names_tx(&mut tx, scope, present)
        .await
        .expect("deactivate absent schedules");
    tx.commit().await.expect("commit exact deactivate tx");
    deactivated
}

fn assert_definition_sync_validation_error(error: JobDefinitionCatalogSyncError) {
    let JobDefinitionCatalogSyncError::ValidationFailure(source) = error else {
        panic!("expected validation failure, got {error:?}")
    };
    assert_validation_code(*source, "job_definition.empty_job_type_list");
}

fn assert_lock_timeout_query_error(error: Error) {
    let Error::QueryError(query_error) = error else {
        panic!("expected lock timeout, got {error:?}")
    };
    assert_eq!(query_error.category(), QueryErrorCategory::Internal);
    assert_eq!(query_error.sqlstate(), Some("55P03"));
    assert!(
        query_error.source_arc().is_some(),
        "lock timeout should preserve the source sqlx error"
    );
}

fn assert_validation_code(error: Error, expected_code: &str) {
    match error {
        Error::QueryError(query_error) => {
            assert_eq!(query_error.category(), QueryErrorCategory::Validation);
            assert_eq!(query_error.code(), expected_code);
        }
        other => panic!("expected validation query error, got {other:?}"),
    }
}

#[tokio::test]
async fn exact_catalog_definition_sync_rejects_empty_catalog_and_scope() {
    let (pool, database) = setup_ephemeral_pool("postgres_definition_disable_guard", 4).await;

    let mut tx = pool.begin().await.expect("begin job definition tx");
    let scope = [JobTypeName::new(DEFINITION_DISABLE_JOB).expect("valid job type")];
    let empty_catalog_error = sync_catalog_job_definitions_exact_tx(&mut tx, &[], &scope)
        .await
        .expect_err("empty catalog should be rejected");
    assert_definition_sync_validation_error(empty_catalog_error);

    let definition = definition_upsert(DEFINITION_DISABLE_JOB, true);
    let empty_scope_error = sync_catalog_job_definitions_exact_tx(&mut tx, &[definition], &[])
        .await
        .expect_err("empty scope should be rejected");
    assert_definition_sync_validation_error(empty_scope_error);
    tx.commit().await.expect("commit definition tx");

    let definition = get_job_definition_by_type(&pool, JobType::new(DEFINITION_DISABLE_JOB))
        .await
        .expect("load job definition");
    assert!(
        definition.is_none(),
        "invalid exact sync should not write definitions"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn definition_catalog_sync_reports_empty_partial_all_absent_and_additive_cases() {
    const ALPHA: &str = "jobs.definition.absent_set.alpha";
    const BETA: &str = "jobs.definition.absent_set.beta";
    const GAMMA: &str = "jobs.definition.absent_set.gamma";
    const OUTSIDE: &str = "jobs.definition.absent_set.outside";

    let (pool, database) = setup_ephemeral_pool("postgres_definition_absent_set", 4).await;
    assert_postgres_18(&pool, "definition catalog absent-set regression").await;

    let alpha = definition_upsert(ALPHA, true);
    let beta = definition_upsert(BETA, true);
    let gamma = definition_upsert(GAMMA, true);
    let outside = definition_upsert(OUTSIDE, true);
    let alpha_name = JobTypeName::new(ALPHA).expect("valid alpha job type");
    let beta_name = JobTypeName::new(BETA).expect("valid beta job type");
    let gamma_name = JobTypeName::new(GAMMA).expect("valid gamma job type");

    let mut tx = pool
        .begin()
        .await
        .expect("begin definition catalog sync tx");
    let additive_report = sync_catalog_job_definitions_tx(
        &mut tx,
        &[alpha.clone(), beta.clone(), gamma.clone()],
        JobDefinitionCatalogSyncMode::RestoreCatalogEnabledState,
    )
    .await
    .expect("seed definitions additively");
    assert!(additive_report.disabled_absent_job_types.is_empty());
    assert!(additive_report.disabled_catalog_job_types.is_empty());

    let empty_absent_report = sync_catalog_job_definitions_exact_tx(
        &mut tx,
        &[alpha.clone(), beta.clone(), gamma.clone()],
        &[gamma_name.clone(), alpha_name.clone(), beta_name.clone()],
    )
    .await
    .expect("exact sync with no absent definitions");
    assert!(empty_absent_report.disabled_absent_job_types.is_empty());

    let partial_absent_report = sync_catalog_job_definitions_exact_tx(
        &mut tx,
        &[alpha.clone(), gamma.clone()],
        &[gamma_name.clone(), beta_name.clone(), alpha_name],
    )
    .await
    .expect("exact sync with one absent definition");
    assert_eq!(
        partial_absent_report.disabled_absent_job_types,
        vec![beta_name.clone()]
    );

    let restore_report = sync_catalog_job_definitions_tx(
        &mut tx,
        std::slice::from_ref(&beta),
        JobDefinitionCatalogSyncMode::RestoreCatalogEnabledState,
    )
    .await
    .expect("restore partial absent definition additively");
    assert!(restore_report.disabled_absent_job_types.is_empty());

    let all_absent_report = sync_catalog_job_definitions_exact_tx(
        &mut tx,
        &[outside],
        &[gamma_name.clone(), beta_name.clone()],
    )
    .await
    .expect("exact sync with every scoped definition absent");
    assert_eq!(
        all_absent_report.disabled_absent_job_types,
        vec![beta_name, gamma_name]
    );
    tx.commit()
        .await
        .expect("commit definition catalog sync tx");

    teardown_ephemeral_pool(pool, database).await;
}

async fn disable_while_locked(prefix: &str, lock: &'static str) -> JobDefinitionCatalogSyncError {
    let (pool, database) = setup_ephemeral_pool(prefix, 4).await;
    let mut blocker = pool.begin().await.expect("begin blocker transaction");
    sqlx::query(lock)
        .execute(&mut *blocker)
        .await
        .expect("hold conflicting table lock");

    let mut tx = pool.begin().await.expect("begin lock timeout transaction");
    sqlx::query_scalar::<_, String>("SELECT set_config('lock_timeout', '100ms', true)")
        .fetch_one(&mut *tx)
        .await
        .expect("set stricter test lock timeout");
    let error = timeout(
        Duration::from_secs(2),
        sync_catalog_job_definitions_tx(
            &mut tx,
            &[disabled_definition_upsert()],
            JobDefinitionCatalogSyncMode::RestoreCatalogEnabledState,
        ),
    )
    .await
    .expect("lock timeout should be bounded")
    .expect_err("conflicting lock should time out");
    tx.rollback().await.expect("rollback timed-out transaction");
    blocker.rollback().await.expect("release blocker lock");
    teardown_ephemeral_pool(pool, database).await;
    error
}

#[tokio::test]
async fn definition_disable_schedule_lock_uses_bounded_lock_wait() {
    let error = disable_while_locked(
        "postgres_definition_disable_lock_timeout",
        "LOCK TABLE job_schedules IN ROW EXCLUSIVE MODE",
    )
    .await;
    let JobDefinitionCatalogSyncError::ScheduleLockFailure(source) = error else {
        panic!("expected a schedule lock error, got {error:?}")
    };
    assert_lock_timeout_query_error(*source);
}

#[tokio::test]
async fn definition_disable_definition_lock_uses_bounded_lock_wait() {
    let error = disable_while_locked(
        "postgres_definition_disable_definition_lock_timeout",
        "LOCK TABLE job_definitions IN ROW EXCLUSIVE MODE",
    )
    .await;
    let JobDefinitionCatalogSyncError::DefinitionLockFailure(source) = error else {
        panic!("expected a definition lock error, got {error:?}")
    };
    assert_lock_timeout_query_error(*source);
}

#[tokio::test]
async fn active_schedule_upsert_rejects_disabled_job_definition() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_schedule_rejects_disabled_definition", 4).await;

    register_definition(&pool, &disabled_definition_upsert()).await;
    let payload = json!({ "disabled": true });
    let active_schedule = JobScheduleUpsert {
        job_type: JobType::new(DEFINITION_DISABLE_JOB),
        ..schedule("schedule-disabled-definition-active", &payload)
    };
    let mut tx = pool.begin().await.expect("begin schedule upsert tx");
    assert_validation_code(
        upsert_job_schedule_tx(&mut tx, &active_schedule)
            .await
            .expect_err("active schedule should require enabled definition"),
        "job_schedule.definition_not_found_or_disabled",
    );
    tx.rollback()
        .await
        .expect("rollback rejected schedule upsert tx");

    let missing = get_job_schedule_by_name(&pool, active_schedule.name)
        .await
        .expect("read rejected schedule");
    assert!(
        missing.is_none(),
        "rejected active schedule should not be persisted"
    );

    let inactive_schedule = JobScheduleUpsert {
        name: "schedule-disabled-definition-inactive",
        is_active: false,
        ..active_schedule
    };
    let inserted = upsert_job_schedule(&pool, &inactive_schedule)
        .await
        .expect("inactive schedule may reference a disabled definition");
    assert!(
        !inserted.is_active,
        "inactive schedule should stay inactive"
    );

    assert_validation_code(
        set_job_schedule_active(&pool, inactive_schedule.name, true)
            .await
            .expect_err("activating schedule should require enabled definition"),
        "job_schedule.definition_not_found_or_disabled",
    );
    let is_active = stored_schedule(&pool, inactive_schedule.name)
        .await
        .is_active;
    assert!(
        !is_active,
        "failed activation should leave the schedule inactive"
    );

    teardown_ephemeral_pool(pool, database).await;
}

async fn seed_blocking_schedule(pool: &DbPool, name: &str) {
    register_definition(pool, &definition_upsert(DEFINITION_DISABLE_JOB, true)).await;
    upsert_job_schedule(
        pool,
        &JobScheduleUpsert {
            job_type: JobType::new(DEFINITION_DISABLE_JOB),
            ..schedule(name, &json!({ "active": true }))
        },
    )
    .await
    .expect("insert active schedule");
}

async fn assert_definition_enabled(pool: &DbPool, expected: bool) {
    let definition = get_job_definition_by_type(pool, JobType::new(DEFINITION_DISABLE_JOB))
        .await
        .expect("load definition")
        .expect("definition exists");
    assert_eq!(definition.is_enabled, expected);
}

async fn pause_blocking_schedule(pool: &DbPool, name: &str) {
    assert_definition_enabled(pool, true).await;
    assert!(
        set_job_schedule_active(pool, name, false)
            .await
            .expect("deactivate schedule")
    );
}

#[tokio::test]
async fn update_job_definition_rejects_disable_with_active_schedule() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_definition_update_active_schedule", 4).await;
    let name = "schedule-blocks-definition-disable";
    seed_blocking_schedule(&pool, name).await;
    let disable = JobDefinitionUpdate {
        max_attempts: None,
        default_timeout_seconds: None,
        default_priority: None,
        is_enabled: Some(false),
    };
    let job_type = JobType::new(DEFINITION_DISABLE_JOB);
    assert_validation_code(
        update_job_definition(&pool, job_type, &disable)
            .await
            .expect_err("active schedule should block definition disable"),
        "job_definition.active_schedule_exists",
    );
    pause_blocking_schedule(&pool, name).await;
    let disabled = update_job_definition(&pool, job_type, &disable)
        .await
        .expect("inactive schedule should allow definition disable")
        .expect("definition exists");
    assert!(!disabled.is_enabled);
    assert_definition_enabled(&pool, false).await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn public_upsert_job_definition_rejects_disable_with_active_schedule() {
    let (pool, database) =
        setup_ephemeral_pool("postgres_definition_upsert_active_schedule", 4).await;
    let name = "schedule-blocks-definition-upsert-disable";
    seed_blocking_schedule(&pool, name).await;
    let mut tx = pool.begin().await.expect("begin disabled definition tx");
    assert_validation_code(
        upsert_job_definition_tx(&mut tx, &disabled_definition_upsert())
            .await
            .expect_err("active schedule should block public upsert disable"),
        "job_definition.active_schedule_exists",
    );
    tx.rollback().await.expect("rollback rejected disable");
    pause_blocking_schedule(&pool, name).await;
    register_definition(&pool, &disabled_definition_upsert()).await;
    assert_definition_enabled(&pool, false).await;
    teardown_ephemeral_pool(pool, database).await;
}

async fn uncommitted_disable(pool: &DbPool, job_type: &'static str) -> DbTx<'static> {
    register_definition(pool, &definition_upsert(job_type, true)).await;
    let mut blocker = pool.begin().await.expect("begin blocker transaction");
    sqlx::query("UPDATE job_definitions SET is_enabled = false WHERE job_type = $1")
        .bind(job_type)
        .execute(&mut *blocker)
        .await
        .expect("disable definition without commit");
    blocker
}

async fn assert_enqueue_rejected<T: std::fmt::Debug + Send>(
    mut blocker: DbTx<'_>,
    mut task: tokio::task::JoinHandle<Result<T, Error>>,
    code: &str,
) {
    assert_waits_for_lock(&mut blocker, &mut task).await;
    blocker.commit().await.expect("commit definition disable");
    let result = timeout(Duration::from_secs(5), task)
        .await
        .expect("enqueue should finish after definition disable commits")
        .expect("enqueue task should not panic");
    assert_validation_code(
        result.expect_err("disabled definition should reject enqueue"),
        code,
    );
}

#[tokio::test]
async fn enqueue_job_waits_for_concurrent_definition_disable() {
    let (pool, database) = setup_ephemeral_pool("postgres_enqueue_definition_lock", 4).await;

    let blocker = uncommitted_disable(&pool, ENQUEUE_LOCK_JOB).await;
    let enqueue_pool = pool.clone();
    let enqueue_task = tokio::spawn(async move {
        let payload = json!({ "locked": true });
        let enqueue = test_job(JobType::new(ENQUEUE_LOCK_JOB), &payload);
        enqueue_job(&enqueue_pool, &enqueue).await
    });

    assert_enqueue_rejected(
        blocker,
        enqueue_task,
        "job.definition_not_found_or_disabled",
    )
    .await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn enqueue_workflow_waits_for_concurrent_definition_disable() {
    let (pool, database) = setup_ephemeral_pool("postgres_workflow_definition_lock", 4).await;

    let blocker = uncommitted_disable(&pool, WORKFLOW_LOCK_JOB).await;
    let workflow_pool = pool.clone();
    let workflow_task = tokio::spawn(async move {
        let metadata = json!({ "locked": true });
        let payload = json!({ "step": true });
        let workflow = WorkflowDagBuilder::new("workflow.definition-lock", &metadata)
            .job("locked-step", WORKFLOW_LOCK_JOB, &payload)
            .expect("workflow step")
            .build()
            .expect("workflow build");
        enqueue_workflow_run(&workflow_pool, &workflow).await
    });

    assert_enqueue_rejected(
        blocker,
        workflow_task,
        "workflow.definition_not_found_or_disabled",
    )
    .await;
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn schedule_upsert_returns_active_state_preserved_on_conflict() {
    let (pool, database) = schedule_database("postgres_schedule_upsert_state").await;
    let inserted = upsert_job_schedule(
        &pool,
        &JobScheduleUpsert {
            is_active: false,
            next_fire_at: fixed_utc("2099-05-26T12:00:00Z"),
            ..schedule(SCHEDULE_NAME, &json!({ "version": 1 }))
        },
    )
    .await
    .expect("insert inactive schedule");
    assert!(!inserted.is_active);
    let advanced = fixed_utc("2099-05-26T13:00:00Z");
    for (active, version, next_fire_at) in [
        (true, 2, advanced),
        (false, 3, fixed_utc("2099-05-26T14:00:00Z")),
    ] {
        assert!(
            set_job_schedule_active(&pool, SCHEDULE_NAME, active)
                .await
                .expect("toggle schedule")
        );
        let payload = json!({ "version": version });
        let updated = upsert_job_schedule(
            &pool,
            &JobScheduleUpsert {
                cron_expr: "0 30 * * * *",
                is_active: !active,
                next_fire_at,
                ..schedule(SCHEDULE_NAME, &payload)
            },
        )
        .await
        .expect("upsert conflicting schedule");
        assert_eq!(updated.id, inserted.id);
        assert_eq!(updated.is_active, active);
        assert_eq!(updated.payload_template, payload);
        assert_eq!(
            updated.next_fire_at, advanced,
            "only a cron change retimes the cursor"
        );
    }
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn get_job_schedule_by_name_reads_schedule_without_mutation() {
    let (pool, database) = schedule_database("postgres_schedule_get_by_name").await;
    let payload = json!({ "version": 1 });
    let request = JobScheduleUpsert {
        is_active: false,
        max_jitter_seconds: 7,
        ..schedule(SCHEDULE_NAME, &payload)
    };
    upsert_job_schedule(&pool, &request)
        .await
        .expect("insert schedule");
    let record = stored_schedule(&pool, SCHEDULE_NAME).await;
    assert_eq!(record.name, SCHEDULE_NAME);
    assert_eq!(record.job_type.as_str(), SCHEDULE_JOB);
    assert_eq!(record.payload_template, payload);
    assert_eq!(record.cron_expr, "0 0 * * * *");
    assert!(!record.is_active);
    assert_eq!(record.next_fire_at, request.next_fire_at);
    assert_eq!(record.max_jitter_seconds, 7);
    assert!(
        get_job_schedule_by_name(&pool, "schedule-missing")
            .await
            .expect("read missing schedule")
            .is_none()
    );
    teardown_ephemeral_pool(pool, database).await;
}

async fn assert_catalog_toggle(prefix: &str, active: bool) {
    let (pool, database) = schedule_database(prefix).await;
    let payload = json!({ "version": 1 });
    let mut upsert = JobScheduleUpsert {
        is_active: !active,
        ..schedule(SCHEDULE_NAME, &payload)
    };
    let inserted = upsert_job_schedule(&pool, &upsert)
        .await
        .expect("insert schedule");
    assert_eq!(inserted.is_active, !active);
    upsert.is_active = active;
    let mut tx = pool.begin().await.expect("begin schedule sync tx");
    sync_catalog_job_schedules_tx(&mut tx, &[JobScheduleCatalogSyncEntry { upsert }])
        .await
        .expect("sync catalog schedule");
    tx.commit().await.expect("commit schedule sync tx");
    let actual = stored_schedule(&pool, SCHEDULE_NAME).await.is_active;
    assert_eq!(actual, active);
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn sync_catalog_job_schedules_tx_applies_is_active_on_conflict() {
    assert_catalog_toggle("postgres_schedule_catalog_sync_active", true).await;
}

#[tokio::test]
async fn sync_catalog_job_schedules_tx_deactivates_when_is_active_is_false() {
    assert_catalog_toggle("postgres_schedule_catalog_sync_inactive", false).await;
}

#[tokio::test]
async fn deactivate_schedules_absent_from_names_tx_is_scope_bound() {
    let (pool, database) = schedule_database("postgres_schedule_catalog_exact_deactivate").await;
    let scope = ["schedule-in-scope".to_owned()];
    seed_schedule(&pool, &scope[0]).await;
    seed_schedule(&pool, "schedule-out-of-scope").await;
    assert!(deactivate_absent(&pool, &scope, &scope).await.is_empty());
    assert_eq!(deactivate_absent(&pool, &scope, &[]).await, scope);
    assert!(!stored_schedule(&pool, &scope[0]).await.is_active);
    assert!(
        stored_schedule(&pool, "schedule-out-of-scope")
            .await
            .is_active
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn deactivate_schedules_absent_from_names_tx_returns_names_sorted() {
    let (pool, database) =
        schedule_database("postgres_schedule_catalog_exact_deactivate_sorted").await;
    let names = [
        "schedule-sorted-z",
        "schedule-sorted-a",
        "schedule-sorted-m",
    ]
    .map(str::to_owned);
    for name in &names {
        seed_schedule(&pool, name).await;
    }
    assert_eq!(
        deactivate_absent(&pool, &names, &[]).await,
        [
            "schedule-sorted-a",
            "schedule-sorted-m",
            "schedule-sorted-z"
        ]
    );
    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn claim_due_schedules_waits_for_exact_sync_lock() {
    let (pool, database) = schedule_database("postgres_schedule_claim_exact_lock").await;
    seed_schedule(&pool, "schedule-claim-exact-lock").await;
    let mut exact_sync_tx = pool.begin().await.expect("begin exact sync tx");
    prepare_schedule_exact_sync_critical_section_tx(&mut exact_sync_tx)
        .await
        .expect("hold exact sync lock");

    let claim_pool = pool.clone();
    let mut claim_task = tokio::spawn(async move {
        let mut tx = claim_pool.begin().await.expect("begin claim tx");
        let schedules =
            claim_due_schedules_tx(&mut tx, fixed_utc("2026-05-26T12:00:01Z"), 1).await?;
        tx.commit()
            .await
            .map_err(|error| Error::ConnectionError(error.to_string()))?;
        Ok::<_, Error>(schedules)
    });

    assert_waits_for_lock(&mut exact_sync_tx, &mut claim_task).await;
    exact_sync_tx
        .rollback()
        .await
        .expect("release exact sync lock");
    let claimed = timeout(Duration::from_secs(5), claim_task)
        .await
        .expect("claim should finish after exact sync releases the table lock")
        .expect("claim task should not panic")
        .expect("claim due schedules");

    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].name, "schedule-claim-exact-lock");

    teardown_ephemeral_pool(pool, database).await;
}

#[tokio::test]
async fn mark_schedule_fired_reports_whether_row_existed() {
    let (pool, database) = schedule_database("postgres_schedule_mark_fired").await;
    let inserted = seed_schedule(&pool, "schedule-mark-fired").await;
    let fired_at = fixed_utc("2026-05-26T12:00:01Z");
    let next_fire_at = fixed_utc("2026-05-26T13:00:00Z");
    let mut tx = pool.begin().await.expect("begin mark fired tx");
    let existing_updated = mark_schedule_fired_tx(&mut tx, inserted.id, fired_at, next_fire_at)
        .await
        .expect("mark existing schedule fired");
    let missing_id =
        Uuid::parse_str("018fa1f8-0000-7000-8000-000000000999").expect("fixed missing id");
    let missing_updated = mark_schedule_fired_tx(&mut tx, missing_id, fired_at, next_fire_at)
        .await
        .expect("mark missing schedule fired");
    tx.commit().await.expect("commit mark fired tx");

    assert!(
        existing_updated,
        "existing schedule id should report an updated row"
    );
    assert!(
        !missing_updated,
        "missing schedule id should report no updated row"
    );

    let (last_fired_at, stored_next_fire_at): (Option<DateTime<Utc>>, DateTime<Utc>) =
        sqlx::query_as(
            "SELECT last_fired_at, next_fire_at
             FROM job_schedules
             WHERE id = $1",
        )
        .bind(inserted.id)
        .fetch_one(&pool)
        .await
        .expect("load updated schedule cursors");

    assert_eq!(last_fired_at, Some(fired_at));
    assert_eq!(stored_next_fire_at, next_fire_at);

    teardown_ephemeral_pool(pool, database).await;
}

#[path = "schedules/parity.rs"]
mod parity;
