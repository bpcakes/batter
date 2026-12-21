use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use runledger_core::jobs::{
    JobStage, JobTypeName, StepKey, StepKeyName, WorkflowDependencyReleaseMode, WorkflowRunStatus,
    WorkflowStepEnqueue, WorkflowStepExecutionKind, WorkflowStepStatus, WorkflowTypeName,
};
use serde_json::Value;
use sqlx::types::Uuid;

use crate::Error;

#[derive(Debug, Clone)]
pub struct WorkflowRunDbRecord {
    pub id: Uuid,
    pub workflow_type: WorkflowTypeName,
    pub organization_id: Option<Uuid>,
    pub status: WorkflowRunStatus,
    pub idempotency_key: Option<String>,
    pub result_step_key: Option<StepKeyName>,
    pub metadata: serde_json::Value,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EnqueueActiveWorkflowOutcome {
    Inserted(WorkflowRunDbRecord),
    /// Active key is held by a prior non-quiesced run, including a terminal canceled run
    /// whose live handler lease has not yet quiesced.
    ExistingActive(WorkflowRunDbRecord),
    ExistingIdempotent(WorkflowRunDbRecord),
}

impl EnqueueActiveWorkflowOutcome {
    #[must_use]
    pub const fn workflow_run(&self) -> &WorkflowRunDbRecord {
        match self {
            Self::Inserted(run) | Self::ExistingActive(run) | Self::ExistingIdempotent(run) => run,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkflowRecoveryMode {
    /// Reconstruct and enqueue the complete original DAG plus append history.
    FullReplay,
}

impl WorkflowRecoveryMode {
    #[must_use]
    pub const fn as_db_value(self) -> &'static str {
        match self {
            Self::FullReplay => "FULL_REPLAY",
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WorkflowRecoveryRequest<'a> {
    /// Exactly scoped terminal source run.
    pub source_run_id: Uuid,
    /// Organization scope for the source. `None` selects only a global source,
    /// not every organization.
    pub organization_id: Option<Uuid>,
    /// Optional source step that motivated this full replay. This is lineage
    /// context and does not reopen the step in place.
    pub source_step_id: Option<Uuid>,
    /// Stable identity for one intentional recovery, non-blank and at most 512
    /// bytes.
    pub request_key: &'a str,
    pub mode: WorkflowRecoveryMode,
    /// Non-blank audit reason.
    pub reason: &'a str,
}

impl<'a> WorkflowRecoveryRequest<'a> {
    #[must_use]
    pub const fn new(
        source_run_id: Uuid,
        request_key: &'a str,
        mode: WorkflowRecoveryMode,
        reason: &'a str,
    ) -> Self {
        Self {
            source_run_id,
            organization_id: None,
            source_step_id: None,
            request_key,
            mode,
            reason,
        }
    }

    #[must_use]
    pub const fn organization_id(mut self, organization_id: Uuid) -> Self {
        self.organization_id = Some(organization_id);
        self
    }

    #[must_use]
    pub const fn source_step_id(mut self, source_step_id: Uuid) -> Self {
        self.source_step_id = Some(source_step_id);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkflowRecoveryDisposition {
    Inserted,
    Existing,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WorkflowRecoveryOutcome {
    pub run: WorkflowRunDbRecord,
    pub disposition: WorkflowRecoveryDisposition,
}

#[derive(Debug, Clone)]
pub struct WorkflowStepDbRecord {
    pub id: Uuid,
    pub workflow_run_id: Uuid,
    pub step_key: StepKeyName,
    pub execution_kind: WorkflowStepExecutionKind,
    pub job_type: Option<JobTypeName>,
    pub organization_id: Option<Uuid>,
    pub payload: serde_json::Value,
    pub priority: Option<i32>,
    pub max_attempts: Option<i32>,
    pub timeout_seconds: Option<i32>,
    pub stage: Option<JobStage>,
    pub allow_handler_continuation: bool,
    pub execution_resource_key: Option<String>,
    pub status: WorkflowStepStatus,
    pub job_id: Option<Uuid>,
    pub released_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub dependency_count_total: i32,
    pub dependency_count_pending: i32,
    pub dependency_count_unsatisfied: i32,
    pub status_reason: Option<String>,
    pub last_error_code: Option<String>,
    pub last_error_message: Option<String>,
    pub output: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct WorkflowStepDependencyDbRecord {
    pub workflow_run_id: Uuid,
    pub prerequisite_step_id: Uuid,
    pub dependent_step_id: Uuid,
    pub release_mode: WorkflowDependencyReleaseMode,
    pub created_at: DateTime<Utc>,
}

/// Legacy workflow-run list filter where `None` `organization_id` grants admin visibility
/// across global and org runs. Prefer [`WorkflowRunReadListFilter`].
#[derive(Debug, Clone)]
pub struct WorkflowRunListFilter<'a> {
    pub organization_id: Option<Uuid>,
    pub status: Option<WorkflowRunStatus>,
    pub workflow_type: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
}

/// Legacy workflow-run count filter where `None` `organization_id` grants admin
/// visibility across global and org runs. Prefer [`WorkflowRunReadCountFilter`].
#[derive(Debug, Clone)]
pub struct WorkflowRunCountFilter<'a> {
    pub organization_id: Option<Uuid>,
    pub status: Option<WorkflowRunStatus>,
    pub workflow_type: Option<&'a str>,
}

/// Explicit read-only visibility capability (`Global`, `Organization`, or `Admin`).
/// Grants no mutation or cancellation permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowRunReadScope {
    Global,
    Organization(Uuid),
    Admin,
}

impl WorkflowRunReadScope {
    /// Returns the organization ID for [`Self::Organization`], or `None` for
    /// [`Self::Global`] and [`Self::Admin`].
    #[must_use]
    pub const fn organization_id(self) -> Option<Uuid> {
        match self {
            Self::Organization(organization_id) => Some(organization_id),
            Self::Global | Self::Admin => None,
        }
    }
}

/// Explicit row scope for workflow cancel, external completion, append and payload updates.
/// Selects rows only and grants no authorization; callers must authorize `Admin` access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowRunMutationScope {
    /// Only runs without an organization.
    Global,
    /// Only runs owned by this organization.
    Organization(Uuid),
    /// Every run, owned or unowned.
    Admin,
}

impl WorkflowRunMutationScope {
    /// Exact scope for a stored owner ID: `None` selects only global runs, never every
    /// organization.
    #[must_use]
    pub const fn exact(organization_id: Option<Uuid>) -> Self {
        match organization_id {
            Some(organization_id) => Self::Organization(organization_id),
            None => Self::Global,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkflowRunReadListFilter<'a> {
    pub scope: WorkflowRunReadScope,
    pub status: Option<WorkflowRunStatus>,
    pub workflow_type: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone)]
pub struct WorkflowRunReadCountFilter<'a> {
    pub scope: WorkflowRunReadScope,
    pub status: Option<WorkflowRunStatus>,
    pub workflow_type: Option<&'a str>,
}

pub struct CompleteExternalWorkflowStepInput<'a> {
    pub workflow_run_id: Uuid,
    pub scope: WorkflowRunMutationScope,
    pub step_key: StepKey<'a>,
    pub outcome: ExternalWorkflowStepTerminalOutcome<'a>,
    pub status_reason: Option<&'a str>,
    pub last_error_code: Option<&'a str>,
    pub last_error_message: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub enum ExternalWorkflowStepTerminalOutcome<'a> {
    Succeeded { output: Option<&'a Value> },
    Failed,
    Canceled,
}

impl<'a> ExternalWorkflowStepTerminalOutcome<'a> {
    pub(crate) const fn status(self) -> WorkflowStepStatus {
        match self {
            Self::Succeeded { .. } => WorkflowStepStatus::Succeeded,
            Self::Failed => WorkflowStepStatus::Failed,
            Self::Canceled => WorkflowStepStatus::Canceled,
        }
    }

    pub(crate) const fn output(self) -> Option<&'a Value> {
        match self {
            Self::Succeeded { output } => output,
            Self::Failed | Self::Canceled => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppendWorkflowStepsInput<'a> {
    pub workflow_run_id: Uuid,
    pub scope: WorkflowRunMutationScope,
    pub mutation_key: &'a str,
    pub mutation_metadata: &'a serde_json::Value,
    pub append_window_step_key: StepKey<'a>,
    pub steps: Vec<WorkflowStepEnqueue<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendWorkflowStepsOutcome {
    Appended,
    AlreadyApplied,
}

#[derive(Debug, Clone)]
pub struct AppendWorkflowStepsResult {
    pub workflow_run: WorkflowRunDbRecord,
    pub appended_steps: Vec<WorkflowStepDbRecord>,
    pub outcome: AppendWorkflowStepsOutcome,
}

pub type WorkflowRunHandleScope = WorkflowRunReadScope;

#[derive(Clone)]
pub struct WorkflowRunHandle {
    pub workflow_run_id: Uuid,
    pub scope: WorkflowRunReadScope,
    pub(crate) pool: crate::DbPool,
}

impl fmt::Debug for WorkflowRunHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkflowRunHandle")
            .field("workflow_run_id", &self.workflow_run_id)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WorkflowRunWaitOptions {
    /// Maximum wait duration (`None` waits indefinitely; `0` performs one lookup and returns
    /// `Timeout` if uncommitted).
    pub timeout: Option<Duration>,
    /// Fallback polling cadence while waiting (values below 1ms are rounded up).
    /// Waiters prefer a dedicated PostgreSQL LISTEN connection; size pools for concurrency.
    pub poll_interval: Duration,
}

pub const DEFAULT_WORKFLOW_RUN_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

impl Default for WorkflowRunWaitOptions {
    fn default() -> Self {
        Self {
            timeout: Some(DEFAULT_WORKFLOW_RUN_WAIT_TIMEOUT),
            poll_interval: Duration::from_secs(1),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkflowRunResultRecord {
    pub workflow_run_id: Uuid,
    pub workflow_type: WorkflowTypeName,
    pub organization_id: Option<Uuid>,
    pub result_step_key: StepKeyName,
    pub result: Value,
    pub finished_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum WorkflowRunHandleError {
    Storage(Error),
    NotFound,
    ResultNotDeclared,
    /// The workflow declared a result step and succeeded, but that step produced
    /// no stored output.
    ResultMissing,
    UnsuccessfulTerminal {
        status: WorkflowRunStatus,
    },
    Timeout,
}

impl WorkflowRunHandleError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Storage(_) => "workflow.handle_storage_error",
            Self::NotFound => "workflow.run_not_found",
            Self::ResultNotDeclared => "workflow.result_not_declared",
            Self::ResultMissing => "workflow.result_missing",
            Self::UnsuccessfulTerminal { .. } => "workflow.result_unsuccessful_terminal",
            Self::Timeout => "workflow.result_wait_timeout",
        }
    }

    #[must_use]
    pub const fn client_message(&self) -> &'static str {
        match self {
            Self::Storage(_) => "Workflow handle storage operation failed.",
            Self::NotFound => "Workflow run was not found.",
            Self::ResultNotDeclared => "Workflow does not declare a result step.",
            Self::ResultMissing => "Workflow completed without a result.",
            Self::UnsuccessfulTerminal { .. } => "Workflow did not complete successfully.",
            Self::Timeout => "Timed out waiting for workflow result.",
        }
    }
}

impl fmt::Display for WorkflowRunHandleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.client_message())
    }
}

impl std::error::Error for WorkflowRunHandleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::NotFound
            | Self::ResultNotDeclared
            | Self::ResultMissing
            | Self::UnsuccessfulTerminal { .. }
            | Self::Timeout => None,
        }
    }
}

impl From<Error> for WorkflowRunHandleError {
    fn from(error: Error) -> Self {
        Self::Storage(error)
    }
}
