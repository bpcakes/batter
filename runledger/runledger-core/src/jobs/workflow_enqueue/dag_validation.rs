use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::identifiers::{JobType, StepKey, WorkflowType};
use super::super::status::JobStage;
use super::build_validation::validate_step_enqueue;
use super::step_validation::{
    WorkflowStepShapeValidationInput, WorkflowStepValidationError, validate_step_dependency_shape,
    validate_step_shape,
};
use super::types::{WorkflowRunEnqueue, WorkflowStepExecutionKind};

#[derive(Debug, Clone, Copy)]
pub struct WorkflowDagDependencyValidationInput<'a> {
    pub prerequisite_step_key: StepKey<'a>,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WorkflowDagStepValidationInput<'a> {
    pub step_key: StepKey<'a>,
    pub execution_kind: WorkflowStepExecutionKind,
    pub job_type: Option<JobType<'a>>,
    pub priority: Option<i32>,
    pub max_attempts: Option<i32>,
    pub timeout_seconds: Option<i32>,
    pub stage: Option<JobStage>,
    pub allow_handler_continuation: bool,
    pub execution_resource_key: Option<&'a str>,
    pub dependencies: Vec<WorkflowDagDependencyValidationInput<'a>>,
}

impl<'a> WorkflowDagStepValidationInput<'a> {
    #[must_use]
    pub fn new(
        step_key: StepKey<'a>,
        execution_kind: WorkflowStepExecutionKind,
        job_type: Option<JobType<'a>>,
        dependencies: Vec<WorkflowDagDependencyValidationInput<'a>>,
    ) -> Self {
        Self {
            step_key,
            execution_kind,
            job_type,
            priority: None,
            max_attempts: None,
            timeout_seconds: None,
            stage: None,
            allow_handler_continuation: false,
            execution_resource_key: None,
            dependencies,
        }
    }

    #[must_use]
    pub const fn priority(mut self, priority: Option<i32>) -> Self {
        self.priority = priority;
        self
    }

    #[must_use]
    pub const fn max_attempts(mut self, max_attempts: Option<i32>) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    #[must_use]
    pub const fn timeout_seconds(mut self, timeout_seconds: Option<i32>) -> Self {
        self.timeout_seconds = timeout_seconds;
        self
    }

    #[must_use]
    pub const fn stage(mut self, stage: Option<JobStage>) -> Self {
        self.stage = stage;
        self
    }

    #[must_use]
    pub const fn allow_handler_continuation(mut self, allow: bool) -> Self {
        self.allow_handler_continuation = allow;
        self
    }

    /// Sets the optional non-blank, at-most-512-byte execution-resource key.
    ///
    /// External steps cannot supply this setting.
    #[must_use]
    pub const fn execution_resource_key(mut self, resource_key: Option<&'a str>) -> Self {
        self.execution_resource_key = resource_key;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkflowDagValidationError {
    EmptySteps,
    BlankWorkflowType,
    BlankStepKey {
        step_index: usize,
    },
    BlankStepJobType {
        step_key: String,
    },
    BlankIdempotencyKey,
    BlankActiveKey,
    /// The reusable workflow active key exceeded 512 bytes.
    ActiveKeyTooLong,
    BlankResultStepKey,
    UnknownResultStepKey {
        step_key: String,
    },
    NonPositiveStepMaxAttempts {
        step_key: String,
        max_attempts: i32,
    },
    NonPositiveStepTimeoutSeconds {
        step_key: String,
        timeout_seconds: i32,
    },
    /// A job step execution-resource key was blank or exceeded 512 bytes.
    InvalidStepExecutionResourceKey {
        step_key: String,
    },
    ExternalStepJobTypeNotAllowed {
        step_key: String,
    },
    ExternalStepQueueSettingsNotAllowed {
        step_key: String,
    },
    BlankDependencyStepKey {
        step_key: String,
    },
    DuplicateStepKey {
        step_key: String,
    },
    MissingDependency {
        step_key: String,
        prerequisite_step_key: String,
    },
    SelfDependency {
        step_key: String,
    },
    DuplicateDependency {
        step_key: String,
        prerequisite_step_key: String,
    },
    CycleDetected,
}

impl WorkflowDagValidationError {
    fn from_step_validation_error(error: WorkflowStepValidationError, step_index: usize) -> Self {
        match error {
            WorkflowStepValidationError::BlankStepKey => Self::BlankStepKey { step_index },
            WorkflowStepValidationError::BlankStepJobType { step_key } => {
                Self::BlankStepJobType { step_key }
            }
            WorkflowStepValidationError::NonPositiveStepMaxAttempts {
                step_key,
                max_attempts,
            } => Self::NonPositiveStepMaxAttempts {
                step_key,
                max_attempts,
            },
            WorkflowStepValidationError::NonPositiveStepTimeoutSeconds {
                step_key,
                timeout_seconds,
            } => Self::NonPositiveStepTimeoutSeconds {
                step_key,
                timeout_seconds,
            },
            WorkflowStepValidationError::InvalidStepExecutionResourceKey { step_key } => {
                Self::InvalidStepExecutionResourceKey { step_key }
            }
            WorkflowStepValidationError::ExternalStepJobTypeNotAllowed { step_key } => {
                Self::ExternalStepJobTypeNotAllowed { step_key }
            }
            WorkflowStepValidationError::ExternalStepQueueSettingsNotAllowed { step_key } => {
                Self::ExternalStepQueueSettingsNotAllowed { step_key }
            }
            WorkflowStepValidationError::BlankDependencyStepKey { step_key } => {
                Self::BlankDependencyStepKey { step_key }
            }
            WorkflowStepValidationError::DuplicateDependency {
                step_key,
                prerequisite_step_key,
            } => Self::DuplicateDependency {
                step_key,
                prerequisite_step_key,
            },
            WorkflowStepValidationError::SelfDependency { step_key } => {
                Self::SelfDependency { step_key }
            }
        }
    }
}

fn is_acyclic(mut indegree: Vec<usize>, adjacency: &[Vec<usize>]) -> bool {
    let mut ready: VecDeque<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(index, &count)| (count == 0).then_some(index))
        .collect();
    let mut visited = 0usize;

    while let Some(index) = ready.pop_front() {
        visited += 1;

        for &next in &adjacency[index] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                ready.push_back(next);
            }
        }
    }

    visited == indegree.len()
}

/// Validates a workflow DAG from lightweight validation inputs.
///
/// This helper checks workflow shape only. It does not check whether job types
/// have registered storage definitions or runtime handlers.
///
/// # Errors
/// Returns [`WorkflowDagValidationError`] for blank identifiers, an empty step
/// list, invalid external-step queue fields, duplicate steps, missing
/// prerequisites, duplicate dependencies, self-dependencies, or cycles.
pub fn validate_workflow_dag(
    workflow_type: WorkflowType<'_>,
    steps: &[WorkflowDagStepValidationInput<'_>],
) -> Result<(), WorkflowDagValidationError> {
    if workflow_type.as_str().trim().is_empty() {
        return Err(WorkflowDagValidationError::BlankWorkflowType);
    }
    if steps.is_empty() {
        return Err(WorkflowDagValidationError::EmptySteps);
    }

    let mut step_key_to_index: BTreeMap<&str, usize> = BTreeMap::new();
    for (step_index, step) in steps.iter().enumerate() {
        validate_step_shape(WorkflowStepShapeValidationInput {
            step_key: step.step_key.as_str(),
            execution_kind: step.execution_kind,
            job_type: step.job_type.map(|job_type| job_type.as_str()),
            priority: step.priority,
            max_attempts: step.max_attempts,
            timeout_seconds: step.timeout_seconds,
            stage: step.stage,
            allow_handler_continuation: step.allow_handler_continuation,
            execution_resource_key: step.execution_resource_key,
        })
        .map_err(|error| {
            WorkflowDagValidationError::from_step_validation_error(error, step_index)
        })?;
        if step_key_to_index
            .insert(step.step_key.as_str(), step_index)
            .is_some()
        {
            return Err(WorkflowDagValidationError::DuplicateStepKey {
                step_key: step.step_key.as_str().to_owned(),
            });
        }
    }

    let mut indegree: Vec<usize> = vec![0; steps.len()];
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); steps.len()];

    for (dependent_index, step) in steps.iter().enumerate() {
        let mut seen_dependencies: BTreeSet<&str> = BTreeSet::new();

        for dependency in &step.dependencies {
            validate_step_dependency_shape(
                step.step_key.as_str(),
                dependency.prerequisite_step_key.as_str(),
                &mut seen_dependencies,
            )
            .map_err(|error| {
                WorkflowDagValidationError::from_step_validation_error(error, dependent_index)
            })?;

            let Some(&prerequisite_index) =
                step_key_to_index.get(dependency.prerequisite_step_key.as_str())
            else {
                return Err(WorkflowDagValidationError::MissingDependency {
                    step_key: step.step_key.as_str().to_owned(),
                    prerequisite_step_key: dependency.prerequisite_step_key.as_str().to_owned(),
                });
            };

            indegree[dependent_index] += 1;
            adjacency[prerequisite_index].push(dependent_index);
        }
    }

    if !is_acyclic(indegree, &adjacency) {
        return Err(WorkflowDagValidationError::CycleDetected);
    }

    Ok(())
}

/// Validates a complete workflow enqueue payload.
///
/// This adapts [`WorkflowRunEnqueue`] into [`WorkflowDagStepValidationInput`]
/// and then applies [`validate_workflow_dag`]. It also validates the optional
/// workflow idempotency key.
///
/// # Errors
/// Returns [`WorkflowDagValidationError`] when the payload has a blank
/// idempotency key or fails DAG validation.
pub fn validate_workflow_run_enqueue(
    payload: &WorkflowRunEnqueue<'_>,
) -> Result<(), WorkflowDagValidationError> {
    if payload
        .idempotency_key()
        .is_some_and(|idempotency_key| idempotency_key.trim().is_empty())
    {
        return Err(WorkflowDagValidationError::BlankIdempotencyKey);
    }
    if payload
        .active_key()
        .is_some_and(|active_key| active_key.trim().is_empty())
    {
        return Err(WorkflowDagValidationError::BlankActiveKey);
    }
    if payload
        .active_key()
        .is_some_and(|active_key| active_key.len() > 512)
    {
        return Err(WorkflowDagValidationError::ActiveKeyTooLong);
    }
    if payload
        .result_step_key()
        .is_some_and(|step_key| step_key.as_str().trim().is_empty())
    {
        return Err(WorkflowDagValidationError::BlankResultStepKey);
    }

    let steps = payload
        .steps()
        .iter()
        .map(|step| {
            let dependencies = step
                .dependencies()
                .iter()
                .map(|dependency| WorkflowDagDependencyValidationInput {
                    prerequisite_step_key: dependency.prerequisite_step_key,
                })
                .collect();
            WorkflowDagStepValidationInput::new(
                step.step_key(),
                step.execution_kind(),
                step.job_type(),
                dependencies,
            )
            .priority(step.priority())
            .max_attempts(step.max_attempts())
            .timeout_seconds(step.timeout_seconds())
            .stage(step.stage())
            .allow_handler_continuation(step.allows_handler_continuation())
            .execution_resource_key(step.execution_resource_key())
        })
        .collect::<Vec<_>>();

    validate_workflow_dag(payload.workflow_type(), &steps)?;

    if let Some(result_step_key) = payload.result_step_key()
        && !payload
            .steps()
            .iter()
            .any(|step| step.step_key() == result_step_key)
    {
        return Err(WorkflowDagValidationError::UnknownResultStepKey {
            step_key: result_step_key.as_str().to_owned(),
        });
    }

    Ok(())
}

/// Validates steps that are about to be appended to an existing workflow.
///
/// `existing_step_keys` should contain the step keys already persisted for the
/// workflow. `new_steps` are checked for valid step enqueue fields, duplicate
/// keys within the append batch, and collisions with existing keys.
///
/// # Errors
/// Returns [`WorkflowDagValidationError`] when the append batch is empty, any new
/// step is invalid, a new step key duplicates another new step, or a new step key
/// already exists in the workflow.
pub fn validate_workflow_step_append(
    existing_step_keys: &BTreeSet<super::super::identifiers::StepKeyName>,
    new_steps: &[super::types::WorkflowStepEnqueue<'_>],
) -> Result<(), WorkflowDagValidationError> {
    if new_steps.is_empty() {
        return Err(WorkflowDagValidationError::EmptySteps);
    }

    let mut new_step_key_to_index: BTreeMap<&str, usize> = BTreeMap::new();
    for (build_step_index, step) in new_steps.iter().enumerate() {
        validate_step_enqueue(step).map_err(|error| {
            WorkflowDagValidationError::from_step_validation_error(error, build_step_index)
        })?;

        let step_key = step.step_key().as_str();
        if existing_step_keys.contains(step_key) {
            return Err(WorkflowDagValidationError::DuplicateStepKey {
                step_key: step_key.to_owned(),
            });
        }

        if new_step_key_to_index
            .insert(step_key, build_step_index)
            .is_some()
        {
            return Err(WorkflowDagValidationError::DuplicateStepKey {
                step_key: step_key.to_owned(),
            });
        }
    }

    let mut indegree = vec![0usize; new_steps.len()];
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); new_steps.len()];

    for (dependent_index, step) in new_steps.iter().enumerate() {
        for dependency in step.dependencies() {
            let prerequisite_step_key = dependency.prerequisite_step_key.as_str();
            if let Some(&prerequisite_index) = new_step_key_to_index.get(prerequisite_step_key) {
                indegree[dependent_index] += 1;
                adjacency[prerequisite_index].push(dependent_index);
                continue;
            }

            if existing_step_keys.contains(prerequisite_step_key) {
                continue;
            }

            return Err(WorkflowDagValidationError::MissingDependency {
                step_key: step.step_key().as_str().to_owned(),
                prerequisite_step_key: prerequisite_step_key.to_owned(),
            });
        }
    }

    if !is_acyclic(indegree, &adjacency) {
        return Err(WorkflowDagValidationError::CycleDetected);
    }

    Ok(())
}
