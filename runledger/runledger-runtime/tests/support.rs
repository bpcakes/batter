use runledger_core::jobs::{JobType, StepKey, WorkflowStepEnqueue, WorkflowStepEnqueueBuilder};
use runledger_postgres::jobs::{
    CompleteExternalWorkflowStepInput, ExternalWorkflowStepTerminalOutcome,
    WorkflowRunMutationScope,
};
use serde_json::Value;
use sqlx::PgPool;
use sqlx::types::Uuid;

pub use self::query_error::query_error_code;

#[path = "support/job_definition.rs"]
mod job_definition;
#[path = "support/query_error.rs"]
mod query_error;

pub async fn register_job_definition(pool: &PgPool, job_type: JobType<'_>) {
    job_definition::register_jobs(pool, &[job_type], 3, 60).await;
}

pub fn external_step<'a>(key: &'a str, payload: &'a Value) -> WorkflowStepEnqueue<'a> {
    WorkflowStepEnqueueBuilder::new_external(StepKey::new(key), payload)
        .try_build()
        .unwrap_or_else(|error| panic!("build external step {key}: {error}"))
}

pub fn gate_success(run_id: Uuid) -> CompleteExternalWorkflowStepInput<'static> {
    CompleteExternalWorkflowStepInput {
        workflow_run_id: run_id,
        scope: WorkflowRunMutationScope::Global,
        step_key: StepKey::new("gate"),
        outcome: ExternalWorkflowStepTerminalOutcome::Succeeded { output: None },
        status_reason: None,
        last_error_code: None,
        last_error_message: None,
    }
}
