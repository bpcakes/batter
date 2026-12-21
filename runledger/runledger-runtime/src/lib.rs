//! Async runtime for executing Runledger jobs via [`Supervisor`] (or the lower-level loop
//! functions) using [`catalog::JobCatalog`], [`registry::JobRegistry`], and
//! [`config::JobsConfig`]. Awaits [`RuntimeShutdownDriver`] to a [`RuntimeShutdownReport`].
//!
//! ```rust
//! use runledger_runtime::prelude::*;
//! ```
//!
//! ```rust,no_run
//! # async fn demo(
//! #     pool: runledger_postgres::DbPool,
//! # ) -> std::result::Result<(), Box<dyn std::error::Error>> {
//! use std::time::Duration;
//!
//! use runledger_core::prelude::*;
//! use runledger_runtime::prelude::*;
//!
//! struct MyHandler;
//! # #[async_trait::async_trait]
//! # impl JobHandler for MyHandler {
//! #     fn job_type(&self) -> JobType<'static> { JobType::new("jobs.example") }
//! #     async fn execute(
//! #         &self,
//! #         _context: JobContext,
//! #         _payload: serde_json::Value,
//! #     ) -> std::result::Result<JobCompletion, JobFailure> { Ok(JobCompletion::success()) }
//! # }
//!
//! let budget = RuntimeShutdownBudget::new(Duration::from_secs(30), Duration::from_secs(5))?;
//! let config = JobsConfig::from_env()?;
//! let promoter = IntentPromoterConfig::from_env_with_jobs_config_defaults(&config)?;
//! let catalog = JobCatalog::new().handler(MyHandler);
//! catalog.sync_definitions(&pool).await?;
//! async fn close_accounted_pool(
//!     _permit: RuntimeShutdownCleanupPermit,
//!     pool: &runledger_postgres::DbPool,
//! ) {
//!     pool.close().await;
//! }
//!
//! let signal = RuntimeShutdownSignal::unix_termination()?;
//! let supervisor = Supervisor::builder(&pool, config)?
//!     .with_intent_promoter_config(promoter)
//!     .with_catalog(&catalog)
//!     .build()?;
//!
//! let report = supervisor
//!     .run_until_shutdown_report(signal, budget)
//!     .await;
//!
//! match report.classify() {
//!     RuntimeSettlement::Clean(clean) => {
//!         close_accounted_pool(clean.into_cleanup_permit(), &pool).await;
//!     }
//!     RuntimeSettlement::StoppedWithFailures(stopped) => {
//!         let (permit, failure) = stopped.into_parts();
//!         close_accounted_pool(permit, &pool).await;
//!         return Err(failure.into());
//!     }
//!     RuntimeSettlement::Unsettled(unsettled) => {
//!         return Err(unsettled.into_failure().into());
//!     }
//! }
//! # Ok(())
//! # }
//! ```

mod callback;
pub mod catalog;
pub mod config;
mod dead_letter_hook;
mod diagnostic;
pub mod error;
pub mod intent_promoter;
mod join_error;
pub mod observer;
mod panic_payload;
pub mod reaper;
pub mod registry;
pub mod scheduler;
mod settlement;
mod shutdown;
mod shutdown_signal;
mod startup;
pub mod supervisor;
mod task_group;
#[cfg(test)]
#[path = "../tests/support/jobs.rs"]
mod test_jobs;
#[cfg(test)]
#[path = "../tests/support/leases.rs"]
mod test_leases;
#[cfg(test)]
mod test_logs;
pub mod worker;

pub use error::{Error, ReaperError, Result, RuntimeError, SchedulerError, WorkerError};
pub use observer::{
    JobCompletionPersistFailedEvent, JobCompletionPersistenceOperation, JobContinuedEvent,
    JobFailedEvent, JobFailureDisposition, JobLeaseLostEvent, JobLeaseReapedDisposition,
    JobLeaseReapedEvent, JobLifecycleObserver, JobLifecycleObservers, JobRunningEvent,
    JobSucceededEvent, ObservedJob,
};
pub use settlement::{
    RuntimeCallbackFailure, RuntimeCleanSettlement, RuntimeLoopRecord, RuntimeSettlement,
    RuntimeShutdownBudget, RuntimeShutdownCause, RuntimeShutdownCleanupPermit,
    RuntimeShutdownFailure, RuntimeShutdownReport, RuntimeShutdownSettlement,
    RuntimeStoppedWithFailures, RuntimeTaskRecord, RuntimeUnsettled, UnjoinedRuntimeTasks,
    UnsettledRuntimeTask,
};
pub use shutdown_signal::{
    RuntimeShutdownSignal, RuntimeShutdownSignalError, RuntimeShutdownSignalPanic,
};
pub use startup::{RuntimeStartup, RuntimeStartupObserver, RuntimeStartupStopped};
pub use supervisor::{
    PreparedSupervisor, RuntimeShutdownDriver, Supervisor, SupervisorBuilder, SupervisorShutdown,
};

/// Common `runledger-runtime` imports for worker-process integration.
/// Omits generic `Result` or `Error` aliases so glob imports do not collide with sibling crates.
pub mod prelude {
    pub use crate::catalog::{
        CatalogError, CatalogJobEnqueueInput, CatalogJobScheduleInput, CatalogJobScheduleSpec,
        CatalogWorkflowDagBuilder, JobCatalog, JobCatalogDefaults, JobCatalogDefinitionOverrides,
        JobCatalogExactSyncReport, JobCatalogScheduleSyncReport, JobCatalogScheduleSyncScope,
        JobCatalogSyncReport, JobCatalogSyncScope,
    };
    pub use crate::config::{IntentPromoterConfig, JobsConfig};
    pub use crate::error::{ReaperError, RuntimeError, SchedulerError, WorkerError};
    pub use crate::observer::{
        JobCompletionPersistFailedEvent, JobCompletionPersistenceOperation, JobContinuedEvent,
        JobFailedEvent, JobFailureDisposition, JobLeaseLostEvent, JobLeaseReapedDisposition,
        JobLeaseReapedEvent, JobLifecycleObserver, JobLifecycleObservers, JobRunningEvent,
        JobSucceededEvent, ObservedJob,
    };
    pub use crate::registry::JobRegistry;
    pub use crate::{
        PreparedSupervisor, RuntimeLoopExit, RuntimeShutdownDriver, RuntimeStartup,
        RuntimeStartupObserver, RuntimeStartupStopped, Supervisor, SupervisorBuilder,
        SupervisorShutdown,
    };
    pub use crate::{
        RuntimeCleanSettlement, RuntimeSettlement, RuntimeShutdownBudget, RuntimeShutdownCause,
        RuntimeShutdownCleanupPermit, RuntimeShutdownFailure, RuntimeShutdownReport,
        RuntimeShutdownSettlement, RuntimeShutdownSignal, RuntimeShutdownSignalError,
        RuntimeShutdownSignalPanic, RuntimeStoppedWithFailures, RuntimeUnsettled,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RuntimeLoopExit {
    Shutdown,
    InvalidConfig(config::JobsConfigValidationError),
    /// The loop completed without observing shutdown. Supervisors treat this as
    /// an unexpected task exit.
    Completed,
}
