use std::collections::BTreeSet;

use super::super::identifiers::{JobType, StepKey};
use super::super::status::JobStage;
use super::dag_validation::{WorkflowDagStepValidationInput, WorkflowDagValidationError};
use super::errors::WorkflowBuildError;
use super::types::{
    WorkflowJobStepExecution, WorkflowStepDependencySpec, WorkflowStepEnqueue,
    WorkflowStepExecution, WorkflowStepExecutionKind,
};

#[derive(Clone, Copy)]
pub(super) struct StepShape<'a> {
    pub(super) step_key: StepKey<'a>,
    pub(super) execution_kind: WorkflowStepExecutionKind,
    pub(super) job_type: Option<JobType<'a>>,
    pub(super) priority: Option<i32>,
    pub(super) max_attempts: Option<i32>,
    pub(super) timeout_seconds: Option<i32>,
    pub(super) stage: Option<JobStage>,
    pub(super) allow_handler_continuation: bool,
    pub(super) execution_resource_key: Option<&'a str>,
}

pub(super) trait DagStep<'a> {
    fn shape(&self) -> StepShape<'a>;
    fn prerequisites(&self) -> impl Iterator<Item = &'a str>;
}

impl<'a> DagStep<'a> for WorkflowDagStepValidationInput<'a> {
    fn shape(&self) -> StepShape<'a> {
        StepShape {
            step_key: self.step_key,
            execution_kind: self.execution_kind,
            job_type: self.job_type,
            priority: self.priority,
            max_attempts: self.max_attempts,
            timeout_seconds: self.timeout_seconds,
            stage: self.stage,
            allow_handler_continuation: self.allow_handler_continuation,
            execution_resource_key: self.execution_resource_key,
        }
    }

    fn prerequisites(&self) -> impl Iterator<Item = &'a str> {
        self.dependencies
            .iter()
            .map(|dependency| dependency.prerequisite_step_key.as_str())
    }
}

impl<'a> DagStep<'a> for WorkflowStepEnqueue<'a> {
    fn shape(&self) -> StepShape<'a> {
        StepShape {
            step_key: self.step_key(),
            execution_kind: self.execution_kind(),
            job_type: self.job_type(),
            priority: self.priority(),
            max_attempts: self.max_attempts(),
            timeout_seconds: self.timeout_seconds(),
            stage: self.stage(),
            allow_handler_continuation: self.allows_handler_continuation(),
            execution_resource_key: self.execution_resource_key(),
        }
    }

    fn prerequisites(&self) -> impl Iterator<Item = &'a str> {
        prerequisite_keys(self.dependencies())
    }
}

fn prerequisite_keys<'a>(
    dependencies: &[WorkflowStepDependencySpec<'a>],
) -> impl Iterator<Item = &'a str> {
    dependencies
        .iter()
        .map(|dependency| dependency.prerequisite_step_key.as_str())
}

impl<'a> StepShape<'a> {
    pub(super) fn build(
        self,
        dependencies: &[WorkflowStepDependencySpec<'a>],
    ) -> Result<WorkflowStepExecution<'a>, WorkflowBuildError> {
        let execution = self.validate(WorkflowBuildError::BlankStepKey { step_index: None })?;
        validate_dependencies(self.step_key.as_str(), prerequisite_keys(dependencies))?;
        Ok(execution)
    }

    pub(super) fn validate<E: From<WorkflowDagValidationError>>(
        self,
        blank_key: E,
    ) -> Result<WorkflowStepExecution<'a>, E> {
        StepKey::try_new(self.step_key.as_str()).map_err(|_| blank_key)?;
        self.execution().map_err(E::from)
    }

    fn execution(self) -> Result<WorkflowStepExecution<'a>, WorkflowDagValidationError> {
        let step_key = self.step_key.as_str();
        match self.execution_kind {
            WorkflowStepExecutionKind::Job => {
                let job_type = self
                    .job_type
                    .filter(|job_type| JobType::try_new(job_type.as_str()).is_ok())
                    .ok_or_else(|| WorkflowDagValidationError::BlankStepJobType {
                        step_key: step_key.to_owned(),
                    })?;
                if let Some(max_attempts) = self.max_attempts
                    && max_attempts <= 0
                {
                    return Err(WorkflowDagValidationError::NonPositiveStepMaxAttempts {
                        step_key: step_key.to_owned(),
                        max_attempts,
                    });
                }
                if let Some(timeout_seconds) = self.timeout_seconds
                    && timeout_seconds <= 0
                {
                    return Err(WorkflowDagValidationError::NonPositiveStepTimeoutSeconds {
                        step_key: step_key.to_owned(),
                        timeout_seconds,
                    });
                }
                if let Some(resource_key) = self.execution_resource_key
                    && (resource_key.trim().is_empty() || resource_key.len() > 512)
                {
                    return Err(
                        WorkflowDagValidationError::InvalidStepExecutionResourceKey {
                            step_key: step_key.to_owned(),
                        },
                    );
                }
                Ok(WorkflowStepExecution::Job(WorkflowJobStepExecution::new(
                    job_type,
                    self.priority,
                    self.max_attempts,
                    self.timeout_seconds,
                    self.stage,
                    self.allow_handler_continuation,
                    self.execution_resource_key,
                )))
            }
            WorkflowStepExecutionKind::External => {
                if self.job_type.is_some() {
                    return Err(WorkflowDagValidationError::ExternalStepJobTypeNotAllowed {
                        step_key: step_key.to_owned(),
                    });
                }
                if self.priority.is_some()
                    || self.max_attempts.is_some()
                    || self.timeout_seconds.is_some()
                    || self.stage.is_some()
                    || self.allow_handler_continuation
                    || self.execution_resource_key.is_some()
                {
                    return Err(
                        WorkflowDagValidationError::ExternalStepQueueSettingsNotAllowed {
                            step_key: step_key.to_owned(),
                        },
                    );
                }
                Ok(WorkflowStepExecution::External)
            }
        }
    }
}

pub(super) fn validate_dependencies<'a>(
    step_key: &str,
    prerequisites: impl Iterator<Item = &'a str>,
) -> Result<(), WorkflowDagValidationError> {
    let mut seen = BTreeSet::new();
    for prerequisite in prerequisites {
        validate_step_dependency_shape(step_key, prerequisite, &mut seen)?;
    }
    Ok(())
}

pub(super) fn validate_step_dependency_shape<'dependency>(
    step_key: &str,
    prerequisite_step_key: &'dependency str,
    seen_dependencies: &mut BTreeSet<&'dependency str>,
) -> Result<(), WorkflowDagValidationError> {
    if StepKey::try_new(prerequisite_step_key).is_err() {
        return Err(WorkflowDagValidationError::BlankDependencyStepKey {
            step_key: step_key.to_owned(),
        });
    }
    if prerequisite_step_key == step_key {
        return Err(WorkflowDagValidationError::SelfDependency {
            step_key: step_key.to_owned(),
        });
    }
    if !seen_dependencies.insert(prerequisite_step_key) {
        return Err(WorkflowDagValidationError::DuplicateDependency {
            step_key: step_key.to_owned(),
            prerequisite_step_key: prerequisite_step_key.to_owned(),
        });
    }

    Ok(())
}
