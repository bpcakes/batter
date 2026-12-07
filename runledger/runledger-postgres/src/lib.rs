//! PostgreSQL persistence layer for Runledger jobs, workflows, schedules, and migrations.
//! Caller services enforce authz/org scope; `QueryError::internal_message` needs redaction.
//! Lifecycle and idempotent APIs require PostgreSQL `READ COMMITTED` transaction isolation.
//!
//! ```rust,no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use runledger_postgres::{PgSessionProfile, PgSessionTimeouts};
//! use std::time::Duration;
//! let options = "postgres://login@localhost/runledger".parse()?;
//! let timeouts = PgSessionTimeouts::new(
//!     Duration::from_secs(30),
//!     Duration::from_secs(5),
//!     Duration::from_secs(10),
//!     Duration::from_secs(60),
//! )?;
//! let profile = PgSessionProfile::new("login", "serving", vec!["application".into()], timeouts)?;
//! let database = runledger_postgres::low_level::connect_database(options, profile, 8).await?;
//! runledger_postgres::migrate_after_idempotency_cutover(&database).await?;
//! let pool = database.pool(); // ordinary APIs and runtime use the same policy
//! pool.close().await; // standalone native caller owns cleanup
//! # Ok(())
//! # }
//! ```
//!
//! ```rust
//! use runledger_core::prelude::*;
//! use runledger_postgres::prelude::*;
//! ```
//!
//! ```rust,no_run
//! # async fn demo(database: runledger_postgres::RunledgerDatabase) -> Result<(), Box<dyn std::error::Error>> {
//! let pool = database.pool();
//! use runledger_core::prelude::*;
//! use runledger_postgres::prelude::*;
//!
//! let payload = serde_json::json!({"email_id": "email_123"});
//! let job = JobEnqueue {
//!     job_type: JobType::new("jobs.email.send"),
//!     organization_id: None,
//!     payload: &payload,
//!     priority: None,
//!     max_attempts: None,
//!     timeout_seconds: None,
//!     next_run_at: None,
//!     idempotency_key: Some("email:email_123:send"),
//!     stage: None,
//! };
//!
//! let _job_id = enqueue_job(&pool, &job).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ```rust,no_run
//! # async fn demo(database: runledger_postgres::RunledgerDatabase) -> Result<(), Box<dyn std::error::Error>> {
//! use runledger_core::prelude::*;
//! use runledger_postgres::prelude::*;
//!
//! let payload = serde_json::json!({"invoice_id": "invoice_123"});
//! let intent = JobEnqueueIntent::new(
//!     JobType::new("billing.invoice.capture"),
//!     &payload,
//!     "invoice:invoice_123:capture",
//! );
//!
//! let outcome = run_atomic(&database, async |mut scope| {
//!     // Persist application writes through scope.application(...).
//!     scope.record_required_job_enqueue_intent(&intent).await
//! }).await?;
//! // Known conflicts reject inside the transaction; only accepted observations escape.
//! # let _ = outcome;
//! # Ok(())
//! # }
//! ```
//!
//! ```rust,no_run
//! # async fn demo(pool: runledger_postgres::DbPool) -> Result<(), Box<dyn std::error::Error>> {
//! use chrono::Utc;
//! use runledger_core::prelude::*;
//! use runledger_postgres::prelude::*;
//!
//! let payload_template = serde_json::json!({"source": "api"});
//! let schedule = JobScheduleUpsert {
//!     name: "profile-refresh-hourly",
//!     job_type: JobType::new("profiles.refresh"),
//!     organization_id: None,
//!     payload_template: &payload_template,
//!     cron_expr: "0 0 * * * *",
//!     is_active: true,
//!     next_fire_at: Utc::now(),
//!     max_jitter_seconds: 0,
//! };
//!
//! let _schedule = upsert_job_schedule(&pool, &schedule).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ```rust,no_run
//! # async fn demo(pool: runledger_postgres::DbPool) -> Result<(), Box<dyn std::error::Error>> {
//! use runledger_core::prelude::*;
//! use runledger_postgres::prelude::*;
//!
//! let crawl_payload = serde_json::json!({"profile_id": "p_123"});
//! let classify_payload = serde_json::json!({"profile_id": "p_123"});
//! let metadata = serde_json::json!({"source": "api"});
//!
//! let run = WorkflowDagBuilder::new("profiles.research", &metadata)
//!     .idempotency_key("profile:p_123:research")
//!     .job("crawl", "profiles.crawl", &crawl_payload)?
//!     .job("classify", "profiles.classify", &classify_payload)?
//!     .after_success("classify", ["crawl"])?
//!     .build()?;
//!
//! let _workflow_run = enqueue_workflow_run(&pool, &run).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ```rust,no_run
//! # async fn demo(
//! #     pool: runledger_postgres::DbPool,
//! #     workflow_run_id: sqlx::types::Uuid,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! use runledger_core::prelude::*;
//! use runledger_postgres::prelude::*;
//!
//! let input = CompleteExternalWorkflowStepInput {
//!     workflow_run_id,
//!     organization_id: None,
//!     step_key: StepKey::new("approval"),
//!     outcome: ExternalWorkflowStepTerminalOutcome::Succeeded { output: None },
//!     status_reason: Some("approved"),
//!     last_error_code: None,
//!     last_error_message: None,
//! };
//!
//! let _step = complete_external_workflow_step(&pool, &input).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ```rust,no_run
//! # async fn demo(
//! #     pool: runledger_postgres::DbPool,
//! #     workflow_run_id: sqlx::types::Uuid,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! use runledger_postgres::prelude::*;
//!
//! let scope = WorkflowRunReadScope::Admin;
//! let _run = get_workflow_run_by_id_with_scope(&pool, scope, workflow_run_id).await?;
//! let _steps = list_workflow_steps_with_scope(&pool, scope, workflow_run_id).await?;
//! let _dependencies =
//!     list_workflow_step_dependencies_with_scope(&pool, scope, workflow_run_id).await?;
//! # Ok(())
//! # }
//! ```
//!
//! ```rust,no_run
//! # async fn demo(
//! #     pool: runledger_postgres::DbPool,
//! #     job: runledger_postgres::jobs::JobEnqueue<'_>,
//! # ) -> Result<(), runledger_postgres::Error> {
//! match runledger_postgres::jobs::enqueue_job(&pool, &job).await {
//!     Ok(_job_id) => {}
//!     Err(runledger_postgres::Error::QueryError(query_error)) => {
//!         let _public_code = query_error.code();
//!         let _public_message = query_error.client_message();
//!         let _private_diagnostic = query_error.internal_message();
//!     }
//!     Err(error) => return Err(error),
//! }
//! # Ok(())
//! # }
//! ```

use std::fmt;

mod error;
pub mod grants;
pub mod jobs;
mod migration_identity;
mod migrations;
mod transaction_executor;

pub use error::{
    FrameworkConstraintSpec, QueryError, QueryErrorCategory, QueryErrorKind,
    classify_framework_constraint, classify_query_error,
    classify_query_error_with_constraint_classifier, has_framework_constraint_classifier,
};
pub use migration_identity::{MigrationBundle, RUNLEDGER_POSTGRES_VERSION, migration_bundle};
pub use migrations::{
    MIGRATOR, MigrationCleanupError, MigrationLockTimeout, MigrationTimeoutSetting,
    OnlineIndexExecutionError, OnlineIndexPhase, OnlineIndexPreparation, OnlineIndexProblem,
    OnlineIndexRollbackError, SchemaCompatibilityError, WorkflowJobLinkTriggerDiagnostic,
    WorkflowJobLinkTriggerProblem, ensure_schema_compatible_after_idempotency_cutover,
    migrate_after_idempotency_cutover, prepare_online_indexes_for_external_migrator,
};
#[allow(
    deprecated,
    reason = "deprecated migration entrypoints remain re-exported for semver compatibility"
)]
pub use migrations::{ensure_schema_compatible, migrate};

/// Common `runledger-postgres` persistence APIs, DB types, and record/input structs.
/// Omits `Result`/`Error` aliases and `runledger-core` contracts to allow co-glob-importing.
pub mod prelude {
    #[allow(
        deprecated,
        reason = "the prelude retains deprecated exports for semver compatibility"
    )]
    pub use crate::jobs::{
        AppendWorkflowStepsInput, AppendWorkflowStepsOutcome, AppendWorkflowStepsResult,
        CompareAndReplaySucceededJob, CompareAndReplaySucceededJobOutcome, CompareAndRequeueJob,
        CompareAndRequeueJobOutcome, CompleteExternalWorkflowStepInput,
        DEFAULT_WORKFLOW_RUN_WAIT_TIMEOUT, DecodedJobEventPayload, DecodedRequeuedEventPayload,
        EnqueueActiveWorkflowOutcome, ExternalWorkflowStepTerminalOutcome,
        JOB_SCHEDULE_MAX_JITTER_SECONDS, JobCancellationScope, JobCompletionUpdate,
        JobContinuationMetricsRecord, JobContinuationOutcome, JobContinuationUpdate,
        JobDefinitionListFilter, JobDefinitionRecord, JobDefinitionUpdate, JobDefinitionUpsert,
        JobEnqueue, JobEnqueueDisposition, JobEnqueueIntent, JobEnqueueIntentDisposition,
        JobEnqueueIntentListFilter, JobEnqueueIntentMetricsFilter, JobEnqueueIntentMetricsRecord,
        JobEnqueueIntentOutcome, JobEnqueueIntentOutcomeState, JobEnqueueIntentPromotionError,
        JobEnqueueIntentPromotionReport, JobEnqueueIntentReadListFilter,
        JobEnqueueIntentReadMetricsFilter, JobEnqueueIntentRecord, JobEnqueueIntentState,
        JobEnqueueIntentStatus, JobEnqueueOutcome, JobEventRecord, JobFailureCompletionDisposition,
        JobFailureCompletionOutcome, JobFailureUpdate, JobLeaseIdentity, JobListFilter,
        JobLogRecord, JobLogRecordInput, JobMetricsRecord, JobOrdinaryProgressUpdate,
        JobPayloadUuidArrayFieldUpdate, JobPayloadUuidArrayFieldUpdateRejection, JobProgressUpdate,
        JobQueueRecord, JobReadListFilter, JobReadScope, JobRequeueStatePolicy, JobRunningUpdate,
        JobRuntimeConfigListFilter, JobRuntimeConfigRecord, JobRuntimeConfigUpsert,
        JobScheduleRecord, JobScheduleUpsert, JobScope, JobStatusRecord,
        JobSuccessCompletionOutcome, JobSummary, JobSummaryCursor, JobSummaryFilter,
        NonRequeueableJobStatusError, ReapExpiredLeaseCleanupError,
        ReapExpiredLeaseCleanupOperation, ReapExpiredLeaseDeferredError,
        ReapExpiredLeasesDetailedResult, ReapExpiredLeasesResult, ReapedLeaseDisposition,
        ReapedLeaseRecord, ReapedTerminalLeaseRecord, RequeueableJobStatus,
        SuccessfulReplayEnqueuedEventPayload, WorkflowRecoveryDisposition, WorkflowRecoveryMode,
        WorkflowRecoveryOutcome, WorkflowRecoveryRequest, WorkflowRunDbRecord, WorkflowRunHandle,
        WorkflowRunHandleError, WorkflowRunHandleScope, WorkflowRunListFilter,
        WorkflowRunReadCountFilter, WorkflowRunReadListFilter, WorkflowRunReadScope,
        WorkflowRunResultRecord, WorkflowRunWaitOptions, WorkflowStepDbRecord,
        WorkflowStepDependencyDbRecord, append_workflow_steps, append_workflow_steps_tx,
        cancel_job, cancel_job_with_scope, cancel_workflow_run_tx,
        compare_and_replay_succeeded_job, compare_and_replay_succeeded_job_tx,
        compare_and_requeue_job, compare_and_requeue_job_tx, complete_external_workflow_step,
        complete_external_workflow_step_tx, complete_job_continuation,
        complete_job_continuation_for_lease, complete_job_continuation_with_outcome,
        complete_job_continuation_with_outcome_for_lease, complete_job_failure,
        complete_job_failure_for_lease, complete_job_failure_with_outcome,
        complete_job_failure_with_outcome_for_lease, complete_job_success,
        complete_job_success_for_lease, complete_job_success_with_outcome,
        complete_job_success_with_outcome_for_lease, count_workflow_runs_with_scope,
        count_workflow_step_dependencies, count_workflow_step_dependencies_with_scope,
        count_workflow_steps, count_workflow_steps_with_scope,
        delete_promoted_job_enqueue_intents_before,
        delete_promoted_job_enqueue_intents_for_jobs_tx, enqueue_job,
        enqueue_job_with_execution_resource, enqueue_job_with_outcome,
        enqueue_or_get_active_workflow, enqueue_or_get_active_workflow_tx, enqueue_workflow_run,
        enqueue_workflow_run_handle, enqueue_workflow_run_tx, get_job_by_id,
        get_job_by_id_with_scope, get_job_continuation_metrics,
        get_job_continuation_metrics_with_scope, get_job_definition_by_type,
        get_job_enqueue_intent_metrics, get_job_enqueue_intent_metrics_with_scope, get_job_metrics,
        get_job_metrics_with_scope, get_job_payload_by_idempotency_key,
        get_job_payload_by_idempotency_key_with_scope, get_job_runtime_config_by_type,
        get_job_schedule_by_name, get_job_statuses_with_scope, get_latest_job_payload_for_run,
        get_latest_job_payload_for_run_with_scope, get_latest_workflow_run_by_type,
        get_latest_workflow_run_by_type_with_scope, get_required_job_runtime_config_by_type,
        get_workflow_run_by_id, get_workflow_run_by_id_with_scope,
        get_workflow_run_by_type_and_idempotency_key, get_workflow_run_id_for_job,
        heartbeat_job_for_lease, insert_job_definition_if_missing_tx, insert_job_log,
        insert_job_runtime_config_if_missing, list_job_definitions, list_job_enqueue_intents,
        list_job_enqueue_intents_with_scope, list_job_events, list_job_events_with_scope,
        list_job_logs, list_job_logs_with_scope, list_job_runtime_configs, list_job_summaries,
        list_jobs, list_jobs_with_scope, list_workflow_runs, list_workflow_runs_with_scope,
        list_workflow_step_dependencies, list_workflow_step_dependencies_page,
        list_workflow_step_dependencies_page_with_scope,
        list_workflow_step_dependencies_with_scope, list_workflow_steps, list_workflow_steps_page,
        list_workflow_steps_page_with_scope, list_workflow_steps_with_scope,
        mark_job_running_for_lease, prepare_schedule_exact_sync_critical_section_tx,
        promote_job_enqueue_intents_for_types, reap_expired_leases_with_diagnostics,
        record_job_enqueue_intent, recover_workflow_run, recover_workflow_run_tx,
        retrieve_workflow_run_handle, set_job_schedule_active, set_job_schedule_active_tx,
        set_job_schedule_next_fire_at, set_job_schedule_next_fire_at_tx,
        sync_catalog_job_schedules_tx, update_job_definition,
        update_job_ordinary_progress_for_lease, update_job_payload_uuid_array_field,
        update_job_progress_for_lease, update_workflow_step_and_pending_job_payload_tx,
        upsert_job_definition_tx, upsert_job_runtime_config, upsert_job_runtime_config_tx,
        upsert_job_schedule, upsert_job_schedule_tx, workflow_run_handle,
    };
    pub use crate::jobs::{
        JobScheduleCatalogSyncEntry, JobScheduleCatalogSyncReport,
        deactivate_schedules_absent_from_names_tx,
    };
    pub use crate::{
        AcceptedIntentOutcome, AcceptedIntentState, CorrelatedDefinition, CorrelatedJob, DbPool,
        DbTx, FrameworkConstraintSpec, IntentCorrelationState, IntentReconciliation, MIGRATOR,
        MigrationCleanupError, MigrationLockTimeout, MigrationTimeoutSetting,
        OnlineIndexExecutionError, OnlineIndexPhase, OnlineIndexPreparation, OnlineIndexProblem,
        OnlineIndexRollbackError, PgAtomicError, PgAtomicUncertainty, PgFailurePolicy,
        PgIntentScope, PgPolicyIntentScope, PgPolicyQueueScope, PgQueueScope, PgScopeFailure,
        PgScopeLoss, PgSessionProfile, PgSessionTimeouts, QueryError, QueryErrorCategory,
        QueryErrorKind, RequiredIntentError, RetainedIntent, RunledgerDatabase,
        SchemaCompatibilityError, WorkflowJobLinkTriggerDiagnostic, WorkflowJobLinkTriggerProblem,
        ensure_schema_compatible_after_idempotency_cutover, migrate_after_idempotency_cutover,
        prepare_online_indexes_for_external_migrator, run_atomic, run_atomic_fail_fast_with,
        run_atomic_with,
    };
}

pub type DbPool = sqlx::PgPool;
mod database;
pub use database::{PgProfileError, PgSessionProfile, PgSessionTimeouts, RunledgerDatabase};
pub type DbTx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;
pub type Result<T> = std::result::Result<T, Error>;

pub use error::{CommitUnconfirmed, RollbackFailure};
pub(crate) use transaction_executor::{PgQueryExecutor, PgTransactionalExecutor};
mod atomic;
pub use atomic::{
    AcceptedIntentOutcome, AcceptedIntentState, CorrelatedDefinition, CorrelatedJob,
    IntentConflict, IntentCorrelationState, IntentReconciliation, PgAtomicError,
    PgAtomicUncertainty, PgFailurePolicy, PgIntentScope, PgPolicyIntentScope, PgPolicyQueueScope,
    PgQueueScope, PgScopeError, PgScopeFailure, PgScopeLoss, PgScopeRolledBack, PgScopedSql,
    PgTransactionError, RequiredIntentError, RetainedIntent, run_atomic, run_atomic_fail_fast_with,
    run_atomic_with,
};
pub use migrations::SchemaCompatibilitySnapshot;

#[derive(Debug)]
pub enum Error {
    ConfigError(String),
    ConnectionError(String),
    MigrationError(String),
    QueryError(QueryError),
    /// An owned transaction's `COMMIT` did not confirm success. The outcome is
    /// unknown rather than failed; see [`CommitUnconfirmed`] before retrying.
    CommitUnconfirmed(CommitUnconfirmed),
    RollbackFailure(Box<RollbackFailure>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigError(message) => write!(f, "{message}"),
            Self::ConnectionError(message) => write!(f, "{message}"),
            Self::MigrationError(message) => write!(f, "{message}"),
            Self::QueryError(query_error) => write!(f, "{query_error}"),
            Self::CommitUnconfirmed(unconfirmed) => fmt::Display::fmt(unconfirmed, f),
            Self::RollbackFailure(failure) => fmt::Display::fmt(failure, f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::QueryError(query_error) => Some(query_error),
            Self::CommitUnconfirmed(unconfirmed) => Some(unconfirmed),
            Self::RollbackFailure(failure) => Some(&**failure),
            Self::ConfigError(_) | Self::ConnectionError(_) | Self::MigrationError(_) => None,
        }
    }
}

impl Error {
    #[must_use]
    pub fn from_query_sqlx(error: sqlx::Error) -> Self {
        Self::QueryError(QueryError::from_sqlx(error, None))
    }

    #[must_use]
    pub fn from_query_sqlx_with_context(context: &str, error: sqlx::Error) -> Self {
        Self::QueryError(QueryError::from_sqlx(error, Some(context)))
    }

    /// Wraps an owned transaction `COMMIT` error so unknown commit outcomes are never misreported.
    /// The `'static` `operation` label must be fixed text and never contain request data.
    #[must_use]
    pub fn commit_unconfirmed(operation: &'static str, error: sqlx::Error) -> Self {
        Self::CommitUnconfirmed(CommitUnconfirmed::new(operation, error))
    }
}

/// Standalone native database construction with caller-owned cleanup.
/// Protected services use `batter_sqlx::pool_in` and [`RunledgerDatabase::from_profiled`].
pub mod low_level;
