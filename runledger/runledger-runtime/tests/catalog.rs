use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use runledger_core::jobs::{
    JobCompletion, JobContext, JobFailure, JobStage, JobStatus, JobType, WorkflowBuildError,
};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    JobDefinitionRecord, JobDefinitionUpdate, enqueue_job, get_job_by_id,
    get_job_definition_by_type, update_job_definition, upsert_job_schedule,
};
use runledger_runtime::Supervisor;
use runledger_runtime::catalog::{
    CatalogError, CatalogJobEnqueueInput, CatalogJobScheduleInput, JobCatalog, JobCatalogDefaults,
    JobCatalogDefinitionOverrides, JobCatalogSyncReport,
};
use runledger_runtime::config::JobsConfig;
use runledger_runtime::registry::JobHandler;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

use runledger_test_support::{
    assert_waits_for_lock, setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool,
    teardown_ephemeral_pool,
};

const CATALOG_TEST_JOB: &str = "jobs.test.catalog";
const CATALOG_OTHER_JOB: &str = "jobs.catalog.other";

struct CountingHandler {
    job_type: &'static str,
    runs: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl JobHandler for CountingHandler {
    fn job_type(&self) -> JobType<'static> {
        JobType::new(self.job_type)
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(JobCompletion::success())
    }
}

fn handler(job_type: &'static str) -> CountingHandler {
    CountingHandler {
        job_type,
        runs: Arc::default(),
    }
}

fn test_catalog() -> JobCatalog {
    JobCatalog::new().handler(handler(CATALOG_TEST_JOB))
}

async fn sync_definitions(pool: &DbPool, catalog: &JobCatalog) -> JobCatalogSyncReport {
    catalog
        .sync_definitions(pool)
        .await
        .expect("sync definitions")
}

fn schedule_input<'a>(
    name: &'a str,
    job_type: &'a str,
    payload: &'a Value,
) -> CatalogJobScheduleInput<'a> {
    CatalogJobScheduleInput {
        name,
        job_type,
        organization_id: None,
        payload_template: payload,
        cron_expr: "0 * * * * *",
        is_active: true,
        next_fire_at: Utc::now(),
        max_jitter_seconds: 0,
    }
}

struct ChangingIdentityHandler {
    identity_reads: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl JobHandler for ChangingIdentityHandler {
    fn job_type(&self) -> JobType<'static> {
        if self.identity_reads.fetch_add(1, Ordering::SeqCst) == 0 {
            JobType::new(CATALOG_TEST_JOB)
        } else {
            JobType::new(CATALOG_OTHER_JOB)
        }
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        Ok(JobCompletion::success())
    }
}

fn test_config() -> JobsConfig {
    JobsConfig {
        worker_id: "catalog-test-worker".to_string(),
        poll_interval: Duration::from_millis(25),
        claim_batch_size: 4,
        lease_ttl_seconds: 10,
        max_global_concurrency: 4,
        reaper_interval: Duration::from_millis(50),
        schedule_poll_interval: Duration::from_millis(50),
        reaper_retry_delay_ms: 1_000,
    }
}

async fn stored_definition(pool: &DbPool, job_type: &'static str) -> JobDefinitionRecord {
    get_job_definition_by_type(pool, JobType::new(job_type))
        .await
        .unwrap_or_else(|error| panic!("load {job_type}: {error}"))
        .unwrap_or_else(|| panic!("missing definition for {job_type}"))
}

async fn disable_definition(pool: &DbPool, job_type: &'static str) {
    update_job_definition(
        pool,
        JobType::new(job_type),
        &JobDefinitionUpdate {
            max_attempts: None,
            default_timeout_seconds: None,
            default_priority: None,
            is_enabled: Some(false),
        },
    )
    .await
    .expect("operator disable");
}

async fn seed_active_schedule(pool: &DbPool, catalog: &JobCatalog, job_type: &str, name: &str) {
    let payload = json!({});
    let schedule = catalog
        .job_schedule(&schedule_input(name, job_type, &payload))
        .expect("active schedule");
    upsert_job_schedule(pool, &schedule)
        .await
        .expect("upsert active schedule");
}

async fn seed_scheduled_job(pool: &DbPool, name: &str) {
    let catalog = test_catalog();
    sync_definitions(pool, &catalog).await;
    seed_active_schedule(pool, &catalog, CATALOG_TEST_JOB, name).await;
}

async fn assert_disable_blocked(pool: &DbPool, name: &str, error: CatalogError) {
    assert!(
        matches!(
            error,
            CatalogError::ActiveScheduleForDisabledJobType { ref schedule_name, ref job_type }
                if schedule_name == name && job_type == CATALOG_TEST_JOB
        ),
        "{error:?}"
    );
    let definition = stored_definition(pool, CATALOG_TEST_JOB).await;
    assert!(
        definition.is_enabled,
        "blocked sync should leave definition enabled"
    );
}

async fn assert_schedule_lock_wait<F, T, E: std::fmt::Debug>(
    pool: &DbPool,
    sync: impl Fn() -> F + Send,
) where
    F: Future<Output = Result<T, E>> + Send,
{
    let mut blocker = pool.begin().await.expect("begin blocker transaction");
    sqlx::query("LOCK TABLE job_schedules IN ROW EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .expect("hold conflicting schedule table lock");
    assert_waits_for_lock(&mut blocker, sync()).await;
    blocker.rollback().await.expect("release blocker lock");
    timeout(Duration::from_secs(5), sync())
        .await
        .expect("sync should finish after releasing the schedule lock")
        .expect("sync after releasing the schedule lock");
}

#[test]
fn catalog_uses_the_identity_validated_at_handler_registration() {
    let identity_reads = Arc::new(AtomicUsize::new(0));
    let catalog = JobCatalog::new()
        .handler(ChangingIdentityHandler {
            identity_reads: Arc::clone(&identity_reads),
        })
        .retry_delay_override(CATALOG_TEST_JOB, "transient", 250);

    assert_eq!(identity_reads.load(Ordering::SeqCst), 1);
    assert_eq!(
        catalog
            .require_job_type(CATALOG_TEST_JOB)
            .expect("registered job type"),
        JobType::new(CATALOG_TEST_JOB)
    );

    let registry = catalog.to_registry();
    assert!(registry.get(JobType::new(CATALOG_TEST_JOB)).is_some());
    assert!(registry.get(JobType::new(CATALOG_OTHER_JOB)).is_none());
    assert_eq!(
        registry.retry_delay_override(JobType::new(CATALOG_TEST_JOB), "transient"),
        Some(250)
    );
    assert_eq!(identity_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn supervisor_with_catalog_processes_enqueued_job_after_sync() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_supervisor", 8).await;

    let handler = handler(CATALOG_TEST_JOB);
    let runs = Arc::clone(&handler.runs);
    let catalog = JobCatalog::new().handler(handler);
    sync_definitions(&pool, &catalog).await;

    let enqueue_payload = json!({});
    let enqueue = catalog
        .job_enqueue(&CatalogJobEnqueueInput {
            job_type: CATALOG_TEST_JOB,
            organization_id: None,
            payload: &enqueue_payload,
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: Some(JobStage::Queued),
        })
        .expect("catalog enqueue input");

    let supervisor = Supervisor::builder(&pool, test_config())
        .expect("supervisor builder has runtime")
        .with_catalog(&catalog)
        .build()
        .expect("supervisor should build");

    let job_id = enqueue_job(&pool, &enqueue)
        .await
        .expect("enqueue catalog job");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let job = get_job_by_id(&pool, None, job_id)
            .await
            .expect("load job")
            .expect("job exists");
        if job.status == JobStatus::Succeeded {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for catalog job; last status {:?}",
            job.status
        );
        sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let budget = runledger_runtime::RuntimeShutdownBudget::new(
        Duration::from_secs(10),
        Duration::from_secs(1),
    )
    .expect("valid shutdown budget");
    assert!(
        matches!(
            supervisor.shutdown_report(budget).await.classify(),
            runledger_runtime::RuntimeSettlement::Clean(_)
        ),
        "supervisor shutdown"
    );

    teardown_ephemeral_pool(pool, database).await;
}

#[test]
fn enqueue_helper_forwards_all_input_fields() {
    let catalog = test_catalog();
    let organization_id =
        Uuid::parse_str("018fa1f8-0000-7000-8000-000000000111").expect("fixed uuid");
    let payload = json!({ "field": "value" });
    let next_run_at = Utc::now();

    let enqueue = catalog
        .job_enqueue(&CatalogJobEnqueueInput {
            job_type: CATALOG_TEST_JOB,
            organization_id: Some(organization_id),
            payload: &payload,
            priority: Some(7),
            max_attempts: Some(5),
            timeout_seconds: Some(90),
            next_run_at: Some(next_run_at),
            idempotency_key: Some("catalog:idempotency"),
            stage: Some(JobStage::Scheduled),
        })
        .expect("enqueue input");

    assert_eq!(enqueue.job_type, JobType::new(CATALOG_TEST_JOB));
    assert_eq!(enqueue.organization_id, Some(organization_id));
    assert_eq!(enqueue.payload, &payload);
    assert_eq!(enqueue.priority, Some(7));
    assert_eq!(enqueue.max_attempts, Some(5));
    assert_eq!(enqueue.timeout_seconds, Some(90));
    assert_eq!(enqueue.next_run_at, Some(next_run_at));
    assert_eq!(enqueue.idempotency_key, Some("catalog:idempotency"));
    assert_eq!(enqueue.stage, Some(JobStage::Scheduled));
}

#[test]
fn schedule_helper_forwards_all_input_fields() {
    let catalog = test_catalog();
    let organization_id =
        Uuid::parse_str("018fa1f8-0000-7000-8000-000000000222").expect("fixed uuid");
    let payload_template = json!({ "template": true });
    let next_fire_at = Utc::now();

    let schedule = catalog
        .job_schedule(&CatalogJobScheduleInput {
            name: "catalog-forward-schedule",
            job_type: CATALOG_TEST_JOB,
            organization_id: Some(organization_id),
            payload_template: &payload_template,
            cron_expr: "0 */5 * * * *",
            is_active: false,
            next_fire_at,
            max_jitter_seconds: 17,
        })
        .expect("schedule input");

    assert_eq!(schedule.name, "catalog-forward-schedule");
    assert_eq!(schedule.job_type, JobType::new(CATALOG_TEST_JOB));
    assert_eq!(schedule.organization_id, Some(organization_id));
    assert_eq!(schedule.payload_template, &payload_template);
    assert_eq!(schedule.cron_expr, "0 */5 * * * *");
    assert!(!schedule.is_active);
    assert_eq!(schedule.next_fire_at, next_fire_at);
    assert_eq!(schedule.max_jitter_seconds, 17);
}

#[test]
fn workflow_step_helper_forwards_job_step_fields() {
    let catalog = test_catalog();
    let organization_id =
        Uuid::parse_str("018fa1f8-0000-7000-8000-000000000333").expect("fixed uuid");
    let payload = json!({ "step": true });

    let step = catalog
        .workflow_step("catalog-step", CATALOG_TEST_JOB, &payload)
        .expect("workflow step builder")
        .organization_id(organization_id)
        .priority(12)
        .max_attempts(4)
        .timeout_seconds(300)
        .stage(JobStage::Scheduled)
        .try_build()
        .expect("workflow step");

    assert_eq!(step.step_key().as_str(), "catalog-step");
    assert_eq!(step.job_type(), Some(JobType::new(CATALOG_TEST_JOB)));
    assert_eq!(step.organization_id(), Some(organization_id));
    assert_eq!(step.payload(), &payload);
    assert_eq!(step.priority(), Some(12));
    assert_eq!(step.max_attempts(), Some(4));
    assert_eq!(step.timeout_seconds(), Some(300));
    assert_eq!(step.stage(), Some(JobStage::Scheduled));
}

#[test]
fn schedule_helper_rejects_unknown_job_type() {
    let catalog = JobCatalog::new();
    let error = catalog
        .job_schedule(&schedule_input(
            "catalog-schedule",
            CATALOG_TEST_JOB,
            &json!({}),
        ))
        .expect_err("unknown job type");
    assert!(matches!(error, CatalogError::UnknownJobType { .. }));
}

#[test]
fn schedule_helper_rejects_disabled_catalog_job_type() {
    let catalog = test_catalog().defaults(JobCatalogDefaults::new().enabled(false));
    let error = catalog
        .job_schedule(&schedule_input(
            "catalog-schedule",
            CATALOG_TEST_JOB,
            &json!({}),
        ))
        .expect_err("disabled job type");
    assert!(matches!(error, CatalogError::DisabledJobType { .. }));
}

#[test]
fn enqueue_helper_rejects_unknown_job_type_before_enqueue_job() {
    let catalog = JobCatalog::new();
    let error = catalog
        .job_enqueue(&CatalogJobEnqueueInput {
            job_type: CATALOG_TEST_JOB,
            organization_id: None,
            payload: &json!({}),
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            next_run_at: None,
            idempotency_key: None,
            stage: None,
        })
        .expect_err("unknown job type");
    assert!(matches!(error, CatalogError::UnknownJobType { .. }));
}

#[test]
fn workflow_dag_helper_rejects_unknown_job_type() {
    let catalog = JobCatalog::new();
    let error = catalog
        .workflow_dag("workflow.catalog", &json!({}))
        .job("step", CATALOG_TEST_JOB, &json!({}))
        .expect_err("unknown job type");
    assert!(matches!(error, CatalogError::UnknownJobType { .. }));
}

#[test]
fn workflow_step_helper_rejects_disabled_job_type() {
    let catalog = test_catalog().defaults(JobCatalogDefaults::new().enabled(false));
    let error = catalog
        .workflow_step("append-step", CATALOG_TEST_JOB, &json!({}))
        .expect_err("disabled job type");
    assert!(matches!(error, CatalogError::DisabledJobType { .. }));
}

#[test]
fn workflow_step_helper_rejects_unknown_job_type() {
    let catalog = JobCatalog::new();
    let error = catalog
        .workflow_step("append-step", CATALOG_TEST_JOB, &json!({}))
        .expect_err("unknown job type");
    assert!(matches!(error, CatalogError::UnknownJobType { .. }));
}

#[test]
fn catalog_helpers_do_not_check_operator_disabled_database_rows() {
    let catalog = test_catalog();

    assert!(
        catalog
            .workflow_step("append-step", CATALOG_TEST_JOB, &json!({}))
            .is_ok(),
        "catalog helpers validate catalog state only; database definition pauses are enforced by persistence APIs"
    );
}

#[test]
fn workflow_step_helper_rejects_blank_step_key() {
    let catalog = test_catalog();
    let error = catalog
        .workflow_step("   ", CATALOG_TEST_JOB, &json!({}))
        .expect_err("blank step key");
    assert!(matches!(
        error,
        CatalogError::WorkflowBuild(WorkflowBuildError::BlankStepKey { .. })
    ));
}

#[tokio::test]
async fn schedule_helper_builds_valid_upsert_for_enabled_catalog_job() {
    let (pool, database) = setup_ephemeral_pool("runtime_catalog_schedule", 4).await;

    let catalog = test_catalog();
    sync_definitions(&pool, &catalog).await;

    let schedule_payload = json!({ "source": "catalog" });
    let schedule = catalog
        .job_schedule(&schedule_input(
            "catalog-schedule",
            CATALOG_TEST_JOB,
            &schedule_payload,
        ))
        .expect("catalog schedule input");
    let persisted = upsert_job_schedule(&pool, &schedule)
        .await
        .expect("upsert schedule");
    assert_eq!(persisted.name, "catalog-schedule");
    assert_eq!(persisted.job_type, JobType::new(CATALOG_TEST_JOB));
    assert_eq!(persisted.payload_template, schedule_payload);
    assert_eq!(persisted.cron_expr, "0 * * * * *");
    assert!(persisted.is_active);
    assert_eq!(persisted.max_jitter_seconds, 0);

    teardown_ephemeral_pool(pool, database).await;
}

#[test]
fn workflow_dag_helper_propagates_build_errors() {
    let catalog = test_catalog();

    let blank_step = catalog
        .workflow_dag("workflow.catalog", &json!({}))
        .job("   ", CATALOG_TEST_JOB, &json!({}))
        .expect_err("blank step key");
    assert!(matches!(
        blank_step,
        CatalogError::WorkflowBuild(WorkflowBuildError::BlankStepKey { .. })
    ));

    let unknown_dependency = catalog
        .workflow_dag("workflow.catalog", &json!({}))
        .job("first", CATALOG_TEST_JOB, &json!({}))
        .expect("first step")
        .after_success("missing", ["first"])
        .expect_err("unknown dependency");
    assert!(matches!(
        unknown_dependency,
        CatalogError::WorkflowBuild(WorkflowBuildError::UnknownStepKey { .. })
    ));

    let empty_workflow = catalog
        .workflow_dag("workflow.catalog", &json!({}))
        .try_build()
        .expect_err("empty workflow");
    assert!(matches!(
        empty_workflow,
        CatalogError::WorkflowBuild(WorkflowBuildError::EmptySteps)
    ));
}

#[path = "catalog/schedules.rs"]
mod schedules;

#[path = "catalog/definitions.rs"]
mod definitions;

#[path = "catalog/exact.rs"]
mod exact;
