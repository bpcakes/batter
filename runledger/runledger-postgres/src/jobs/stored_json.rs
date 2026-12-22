use runledger_core::jobs::{WorkflowRunEnqueue, WorkflowStepEnqueue};
use serde_json::Value;

use super::workflow_types::AppendWorkflowStepsInput;
use crate::{Error, QueryError, QueryErrorKind, Result};

// serde_json writes any depth but refuses to read an array or object inside 127
// others, so a deeper row would fail every claim, reap or promotion batch it joins.
pub(super) const MAX_DEPTH: usize = 127;
// Canonical workflow snapshots wrap run metadata in one outer object and step
// payloads in three levels ({steps: [{payload: ...}]}).
pub(super) const WORKFLOW_METADATA_MAX_DEPTH: usize = MAX_DEPTH - 1;
pub(super) const WORKFLOW_STEP_PAYLOAD_MAX_DEPTH: usize = MAX_DEPTH - 3;

pub(super) fn validate_json(value: &Value) -> Result<()> {
    validate_json_max_depth(value, MAX_DEPTH)
}

pub(super) fn validate_json_max_depth(value: &Value, max_depth: usize) -> Result<()> {
    match defect(value, 0, max_depth) {
        None => Ok(()),
        Some(Defect::Nul) => Err(invalid_json("JSON text contains U+0000")),
        Some(Defect::TooDeep) => Err(invalid_json(format!(
            "JSON is nested deeper than {max_depth} levels"
        ))),
    }
}

pub(super) fn validate_workflow_run_enqueue_json(payload: &WorkflowRunEnqueue<'_>) -> Result<()> {
    validate_json_max_depth(payload.metadata(), WORKFLOW_METADATA_MAX_DEPTH)?;
    if let Some(active_key) = payload.active_key() {
        validate_json_text(active_key)?;
    }
    if let Some(result_step_key) = payload.result_step_key() {
        validate_json_text(result_step_key.as_str())?;
    }
    validate_workflow_steps_json(payload.steps())
}

pub(super) fn validate_workflow_step_append_json(
    input: &AppendWorkflowStepsInput<'_>,
) -> Result<()> {
    validate_json(input.mutation_metadata)?;
    validate_json_text(input.append_window_step_key.as_str())?;
    validate_workflow_steps_json(&input.steps)
}

fn validate_workflow_steps_json(steps: &[WorkflowStepEnqueue<'_>]) -> Result<()> {
    for step in steps {
        validate_json_text(step.step_key().as_str())?;
        if let Some(job_type) = step.job_type() {
            validate_json_text(job_type.as_str())?;
        }
        validate_json_max_depth(step.payload(), WORKFLOW_STEP_PAYLOAD_MAX_DEPTH)?;
        if let Some(resource_key) = step.execution_resource_key() {
            validate_json_text(resource_key)?;
        }
        for dependency in step.dependencies() {
            validate_json_text(dependency.prerequisite_step_key.as_str())?;
        }
    }
    Ok(())
}

fn validate_json_text(text: &str) -> Result<()> {
    if text.contains('\0') {
        Err(invalid_json("JSON text contains U+0000"))
    } else {
        Ok(())
    }
}

fn invalid_json(detail: impl Into<String>) -> Error {
    Error::QueryError(QueryError::from_kind(
        QueryErrorKind::JobInvalidJson,
        detail,
    ))
}

#[derive(Clone, Copy)]
enum Defect {
    Nul,
    TooDeep,
}

fn defect(value: &Value, parents: usize, max_depth: usize) -> Option<Defect> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
        Value::String(text) => text.contains('\0').then_some(Defect::Nul),
        _ if parents == max_depth => Some(Defect::TooDeep),
        Value::Array(items) => items
            .iter()
            .find_map(|item| defect(item, parents + 1, max_depth)),
        Value::Object(fields) => fields.iter().find_map(|(key, item)| {
            if key.contains('\0') {
                Some(Defect::Nul)
            } else {
                defect(item, parents + 1, max_depth)
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn nested(depth: usize) -> Value {
        (0..depth).fold(json!(1), |inner, _| json!([inner]))
    }

    #[test]
    fn max_depth_detail_reports_site_limit() {
        let deep = nested(WORKFLOW_STEP_PAYLOAD_MAX_DEPTH + 1);
        let Err(Error::QueryError(error)) =
            validate_json_max_depth(&deep, WORKFLOW_STEP_PAYLOAD_MAX_DEPTH)
        else {
            panic!("expected invalid json error");
        };
        assert_eq!(error.kind(), Some(QueryErrorKind::JobInvalidJson));
        assert!(
            error.internal_message().contains("124"),
            "got {}",
            error.internal_message()
        );
    }
}
