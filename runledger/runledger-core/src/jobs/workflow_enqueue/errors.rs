use std::fmt;

macro_rules! workflow_errors {
    ($(
        $(#[$attr:meta])*
        $variant:ident $( { $($field:ident: $ty:ty),+ } )?,
    )+) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        #[non_exhaustive]
        pub enum WorkflowDagValidationError {
            EmptySteps,
            BlankWorkflowType,
            BlankStepKey { step_index: usize },
            $(
                $(#[$attr])*
                $variant $( { $($field: $ty),+ } )?,
            )+
            MissingDependency { step_key: String, prerequisite_step_key: String },
            SelfDependency { step_key: String },
            DuplicateDependency { step_key: String, prerequisite_step_key: String },
            CycleDetected,
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        #[non_exhaustive]
        pub enum WorkflowBuildError {
            BlankWorkflowType,
            EmptySteps,
            BlankStepKey { step_index: Option<usize> },
            $(
                $(#[$attr])*
                $variant $( { $($field: $ty),+ } )?,
            )+
            UnknownStepKey { step_key: String },
            MissingDependency { step_key: String, prerequisite_step_key: String },
            DuplicateDependency { step_key: String, prerequisite_step_key: String },
            SelfDependency { step_key: String },
            CycleDetected,
        }

        impl From<WorkflowDagValidationError> for WorkflowBuildError {
            fn from(error: WorkflowDagValidationError) -> Self {
                use WorkflowDagValidationError as Dag;

                match error {
                    Dag::EmptySteps => Self::EmptySteps,
                    Dag::BlankWorkflowType => Self::BlankWorkflowType,
                    Dag::BlankStepKey { step_index } => Self::BlankStepKey {
                        step_index: Some(step_index),
                    },
                    $(Dag::$variant $( { $($field),+ } )? => Self::$variant $( { $($field),+ } )?,)+
                    Dag::MissingDependency { step_key, prerequisite_step_key } => {
                        Self::MissingDependency { step_key, prerequisite_step_key }
                    }
                    Dag::SelfDependency { step_key } => Self::SelfDependency { step_key },
                    Dag::DuplicateDependency { step_key, prerequisite_step_key } => {
                        Self::DuplicateDependency { step_key, prerequisite_step_key }
                    }
                    Dag::CycleDetected => Self::CycleDetected,
                }
            }
        }
    };
}

workflow_errors! {
    BlankStepJobType { step_key: String },
    BlankIdempotencyKey,
    BlankActiveKey,
    /// The reusable workflow active key exceeded 512 bytes.
    ActiveKeyTooLong,
    BlankResultStepKey,
    UnknownResultStepKey { step_key: String },
    NonPositiveStepMaxAttempts { step_key: String, max_attempts: i32 },
    NonPositiveStepTimeoutSeconds { step_key: String, timeout_seconds: i32 },
    /// A job step execution-resource key was blank or exceeded 512 bytes.
    InvalidStepExecutionResourceKey { step_key: String },
    ExternalStepJobTypeNotAllowed { step_key: String },
    ExternalStepQueueSettingsNotAllowed { step_key: String },
    BlankDependencyStepKey { step_key: String },
    DuplicateStepKey { step_key: String },
}

impl fmt::Display for WorkflowBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlankWorkflowType => write!(f, "workflow_type must be non-empty"),
            Self::EmptySteps => write!(f, "workflow must include at least one step"),
            Self::BlankStepKey {
                step_index: Some(step_index),
            } => {
                write!(f, "step key at index {step_index} must be non-empty")
            }
            Self::BlankStepKey { step_index: None } => {
                write!(f, "step key must be non-empty")
            }
            Self::BlankStepJobType { step_key } => {
                write!(f, "job_type for step '{step_key}' must be non-empty")
            }
            Self::BlankIdempotencyKey => write!(f, "idempotency_key must be non-empty"),
            Self::BlankActiveKey => write!(f, "active_key must be non-empty"),
            Self::ActiveKeyTooLong => write!(f, "active_key must be at most 512 bytes"),
            Self::BlankResultStepKey => write!(f, "result_step_key must be non-empty"),
            Self::UnknownResultStepKey { step_key } => {
                write!(f, "result step '{step_key}' must exist in the workflow")
            }
            Self::NonPositiveStepMaxAttempts {
                step_key,
                max_attempts,
            } => {
                write!(
                    f,
                    "max_attempts for step '{step_key}' must be positive; got {max_attempts}"
                )
            }
            Self::NonPositiveStepTimeoutSeconds {
                step_key,
                timeout_seconds,
            } => {
                write!(
                    f,
                    "timeout_seconds for step '{step_key}' must be positive; got {timeout_seconds}"
                )
            }
            Self::InvalidStepExecutionResourceKey { step_key } => {
                write!(
                    f,
                    "execution_resource_key for step '{step_key}' must be non-blank and at most 512 bytes"
                )
            }
            Self::ExternalStepJobTypeNotAllowed { step_key } => {
                write!(f, "external step '{step_key}' cannot define a job_type")
            }
            Self::ExternalStepQueueSettingsNotAllowed { step_key } => {
                write!(f, "external step '{step_key}' cannot define queue settings")
            }
            Self::BlankDependencyStepKey { step_key } => {
                write!(
                    f,
                    "dependency prerequisite step key for step '{step_key}' must be non-empty"
                )
            }
            Self::DuplicateStepKey { step_key } => {
                write!(f, "duplicate step key '{step_key}'")
            }
            Self::UnknownStepKey { step_key } => {
                write!(
                    f,
                    "step '{step_key}' must be added before dependencies can be attached"
                )
            }
            Self::MissingDependency {
                step_key,
                prerequisite_step_key,
            } => {
                write!(
                    f,
                    "step '{step_key}' references missing prerequisite step '{prerequisite_step_key}'"
                )
            }
            Self::DuplicateDependency {
                step_key,
                prerequisite_step_key,
            } => {
                write!(
                    f,
                    "step '{step_key}' has duplicate dependency on '{prerequisite_step_key}'"
                )
            }
            Self::SelfDependency { step_key } => {
                write!(f, "step '{step_key}' cannot depend on itself")
            }
            Self::CycleDetected => write!(f, "workflow contains at least one dependency cycle"),
        }
    }
}

impl std::error::Error for WorkflowBuildError {}
