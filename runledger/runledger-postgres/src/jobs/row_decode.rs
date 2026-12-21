use runledger_core::jobs::{
    JobEventType, JobStage, JobStatus, JobTypeName, StepKeyName, WorkflowDependencyReleaseMode,
    WorkflowRunStatus, WorkflowStepExecutionKind, WorkflowStepStatus, WorkflowTypeName,
};

use crate::{Error, QueryError, QueryErrorCategory, Result};

fn decode_field<T, E>(
    parsed: std::result::Result<T, E>,
    code: &'static str,
    client_message: &'static str,
    internal_message: &'static str,
) -> Result<T> {
    parsed.map_err(|_| {
        Error::QueryError(QueryError::from_classified(
            QueryErrorCategory::Internal,
            code,
            client_message,
            internal_message,
        ))
    })
}

pub(super) fn parse_job_stage(raw_stage: String) -> Result<JobStage> {
    decode_field(
        raw_stage.parse(),
        "job.invalid_stage",
        "Job stage in persisted row is invalid.",
        "invalid job stage in row",
    )
}

pub(super) fn parse_job_type_name(raw_job_type: String) -> Result<JobTypeName> {
    decode_field(
        JobTypeName::try_from(raw_job_type),
        "job.invalid_job_type",
        "Job type in persisted row is invalid.",
        "invalid job type in row",
    )
}

pub(super) fn parse_workflow_type_name(raw_workflow_type: String) -> Result<WorkflowTypeName> {
    decode_field(
        WorkflowTypeName::try_from(raw_workflow_type),
        "workflow.invalid_workflow_type",
        "Workflow type in persisted row is invalid.",
        "invalid workflow type in row",
    )
}

pub(super) fn parse_step_key_name(raw_step_key: String) -> Result<StepKeyName> {
    decode_field(
        StepKeyName::try_from(raw_step_key),
        "workflow.invalid_step_key",
        "Workflow step key in persisted row is invalid.",
        "invalid workflow step key in row",
    )
}

pub(super) fn parse_job_status(raw_status: String) -> Result<JobStatus> {
    decode_field(
        raw_status.parse(),
        "job.invalid_status",
        "Job status in persisted row is invalid.",
        "invalid job status in row",
    )
}

pub(super) fn parse_job_event_type(raw_event_type: String) -> Result<JobEventType> {
    decode_field(
        raw_event_type.parse(),
        "job.invalid_event_type",
        "Job event type in persisted row is invalid.",
        "invalid job event type in row",
    )
}

pub(super) fn parse_workflow_run_status(raw_status: String) -> Result<WorkflowRunStatus> {
    decode_field(
        raw_status.parse(),
        "workflow.invalid_run_status",
        "Workflow run status in persisted row is invalid.",
        "invalid workflow run status in row",
    )
}

pub(super) fn parse_workflow_step_status(raw_status: String) -> Result<WorkflowStepStatus> {
    decode_field(
        raw_status.parse(),
        "workflow.invalid_step_status",
        "Workflow step status in persisted row is invalid.",
        "invalid workflow step status in row",
    )
}

pub(super) fn parse_workflow_step_execution_kind(
    raw_kind: String,
) -> Result<WorkflowStepExecutionKind> {
    decode_field(
        raw_kind.parse(),
        "workflow.invalid_step_execution_kind",
        "Workflow step execution kind in persisted row is invalid.",
        "invalid workflow step execution kind in row",
    )
}

pub(super) fn parse_workflow_release_mode(
    raw_mode: String,
) -> Result<WorkflowDependencyReleaseMode> {
    decode_field(
        raw_mode.parse(),
        "workflow.invalid_dependency_release_mode",
        "Workflow dependency release mode in persisted row is invalid.",
        "invalid workflow dependency release mode in row",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_invalid<T: std::fmt::Debug>(result: Result<T>, code: &str) {
        let Err(Error::QueryError(error)) = result else {
            panic!("expected internal parse error, got {result:?}");
        };
        assert_eq!(error.category(), QueryErrorCategory::Internal);
        assert_eq!(error.code(), code);
    }

    #[test]
    fn invalid_enums_retain_field_specific_codes() {
        assert_invalid(parse_job_stage("invalid".into()), "job.invalid_stage");
        assert_invalid(parse_job_status("invalid".into()), "job.invalid_status");
        assert_invalid(
            parse_job_event_type("invalid".into()),
            "job.invalid_event_type",
        );
        assert_invalid(
            parse_workflow_run_status("invalid".into()),
            "workflow.invalid_run_status",
        );
        assert_invalid(
            parse_workflow_step_status("invalid".into()),
            "workflow.invalid_step_status",
        );
        assert_invalid(
            parse_workflow_release_mode("invalid".into()),
            "workflow.invalid_dependency_release_mode",
        );
        assert_invalid(
            parse_workflow_step_execution_kind("invalid".into()),
            "workflow.invalid_step_execution_kind",
        );
    }

    #[test]
    fn blank_names_retain_field_specific_codes() {
        assert_invalid(parse_job_type_name(" ".into()), "job.invalid_job_type");
        assert_invalid(
            parse_workflow_type_name(" ".into()),
            "workflow.invalid_workflow_type",
        );
        assert_invalid(parse_step_key_name(" ".into()), "workflow.invalid_step_key");
    }
}
