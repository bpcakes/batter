//! Core storage-agnostic job and workflow contracts for Runledger.
//! Provides handler traits (`jobs::JobHandler`), execution context, and workflow DAG builders.
//! Pair with `runledger-postgres` for storage and `runledger-runtime` for worker execution.
//!
//! ```rust
//! use runledger_core::prelude::*;
//! ```
//!
//! ```rust
//! use runledger_core::prelude::*;
//! use serde_json::Value;
//!
//! struct SendEmail;
//!
//! #[async_trait]
//! impl JobHandler for SendEmail {
//!     fn job_type(&self) -> JobType<'static> {
//!         JobType::new("jobs.email.send")
//!     }
//!
//!     async fn execute(
//!         &self,
//!         _context: JobContext,
//!         _payload: Value,
//!     ) -> Result<JobCompletion, JobFailure> {
//!         Ok(JobCompletion::success())
//!     }
//! }
//! ```
//!
//! ```rust
//! use runledger_core::prelude::*;
//!
//! let crawl_payload = serde_json::json!({"profile_id": "p_123"});
//! let classify_payload = serde_json::json!({"profile_id": "p_123"});
//! let metadata = serde_json::json!({"source": "api"});
//!
//! let run = WorkflowDagBuilder::new("profiles.research", &metadata)
//!     .job("crawl", "profiles.crawl", &crawl_payload)?
//!     .job("classify", "profiles.classify", &classify_payload)?
//!     .after_success("classify", ["crawl"])?
//!     .build()?;
//! # Ok::<_, WorkflowBuildError>(())
//! ```

pub mod jobs;

pub mod prelude {
    pub use async_trait::async_trait;

    pub use crate::jobs::{
        ExecutionHandlerAdapter, IdentifierValidationError, JobCallbackInterruption, JobCompletion,
        JobCompletionDisposition, JobContext, JobDeadLetterInfo, JobDeadLetterOrigin,
        JobDeadLetterReason, JobEventType, JobExecution, JobExecutionError, JobExecutionHandler,
        JobExecutionServices, JobExecutionUpdate, JobFailure, JobFailureKind, JobHandler,
        JobHandlerRegistry, JobInvocation, JobInvocationOwner, JobProgressValidationError,
        JobRetryTiming, JobStage, JobStatus, JobType, JobTypeName, StepKey, StepKeyName,
        WorkflowBuildError, WorkflowDagBuilder, WorkflowDagDependencyValidationInput,
        WorkflowDagStepValidationInput, WorkflowDagValidationError, WorkflowDependencyReleaseMode,
        WorkflowJobStepExecution, WorkflowRunEnqueue, WorkflowRunEnqueueBuilder, WorkflowRunStatus,
        WorkflowStepDependencySpec, WorkflowStepEnqueue, WorkflowStepEnqueueBuilder,
        WorkflowStepExecution, WorkflowStepExecutionKind, WorkflowStepStatus, WorkflowType,
        WorkflowTypeName, validate_workflow_dag, validate_workflow_run_enqueue,
        validate_workflow_step_append,
    };
}
