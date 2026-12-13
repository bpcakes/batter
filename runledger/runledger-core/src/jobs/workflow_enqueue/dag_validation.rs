use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::identifiers::{JobType, StepKey, StepKeyName, WorkflowType};
use super::super::status::JobStage;
use super::step_validation::{DagStep, validate_dependencies, validate_step_dependency_shape};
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
    validate_new_dag(workflow_type, steps)
}

fn validate_new_dag<'a>(
    workflow_type: WorkflowType<'_>,
    steps: &[impl DagStep<'a>],
) -> Result<(), WorkflowDagValidationError> {
    if workflow_type.as_str().trim().is_empty() {
        return Err(WorkflowDagValidationError::BlankWorkflowType);
    }
    validate_graph(steps, None)
}

fn validate_graph<'a>(
    steps: &[impl DagStep<'a>],
    existing: Option<&BTreeSet<StepKeyName>>,
) -> Result<(), WorkflowDagValidationError> {
    if steps.is_empty() {
        return Err(WorkflowDagValidationError::EmptySteps);
    }

    let mut indices = BTreeMap::new();
    for (step_index, step) in steps.iter().enumerate() {
        let shape = step.shape();
        let key = shape.step_key.as_str();
        shape.validate(WorkflowDagValidationError::BlankStepKey { step_index })?;

        // Appends report a step's malformed dependencies before a key collision.
        // New DAGs check every key before validating each edge in input order.
        if existing.is_some() {
            validate_dependencies(key, step.prerequisites())?;
        }
        if existing.is_some_and(|keys| keys.contains(key))
            || indices.insert(key, step_index).is_some()
        {
            return Err(WorkflowDagValidationError::DuplicateStepKey {
                step_key: key.to_owned(),
            });
        }
    }

    let mut indegree = vec![0; steps.len()];
    let mut adjacency = vec![Vec::new(); steps.len()];
    for (dependent, step) in steps.iter().enumerate() {
        let key = step.shape().step_key.as_str();
        let mut seen = BTreeSet::new();
        for prerequisite in step.prerequisites() {
            if existing.is_none() {
                validate_step_dependency_shape(key, prerequisite, &mut seen)?;
            }
            if let Some(&index) = indices.get(prerequisite) {
                indegree[dependent] += 1;
                adjacency[index].push(dependent);
            } else if !existing.is_some_and(|keys| keys.contains(prerequisite)) {
                return Err(WorkflowDagValidationError::MissingDependency {
                    step_key: key.to_owned(),
                    prerequisite_step_key: prerequisite.to_owned(),
                });
            }
        }
    }

    if !is_acyclic(indegree, &adjacency) {
        return Err(WorkflowDagValidationError::CycleDetected);
    }
    Ok(())
}

/// Validates a complete enqueue payload, including its keys and dependency graph.
///
/// # Errors
/// Returns [`WorkflowDagValidationError`] for invalid keys, step settings or dependencies.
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

    validate_new_dag(payload.workflow_type(), payload.steps())?;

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
    existing_step_keys: &BTreeSet<StepKeyName>,
    new_steps: &[super::types::WorkflowStepEnqueue<'_>],
) -> Result<(), WorkflowDagValidationError> {
    validate_graph(new_steps, Some(existing_step_keys))
}
