//! Runledger lifecycle and phased-handler adapter: Batter owns process registration, phase
//! contexts, and dependency cleanup via [`register_in`] and [`PhasedJob`], while Runledger
//! retains native supervision and durable job policy.
//!
//! ```
//! use batter_runledger::{PgFailurePolicy, PgScopeFailure, PgScopeLoss, PgTransactionError};
//!
//! enum Failure {
//!     Begin(PgTransactionError),
//!     Scope(Box<PgScopeFailure<Failure>>),
//!     Commit(u64, PgTransactionError),
//!     Rollback(Box<Failure>, PgTransactionError),
//!     Lost(Result<u64, Box<Failure>>, PgScopeLoss),
//! }
//! struct Policy;
//! impl PgFailurePolicy<u64> for Policy {
//!     type Error = Failure;
//!     fn begin_failed(&self, cause: PgTransactionError) -> Failure {
//!         Failure::Begin(cause)
//!     }
//!     fn scope_lost(&self, failure: PgScopeFailure<Failure>) -> Failure {
//!         Failure::Scope(Box::new(failure))
//!     }
//!     fn commit_unconfirmed(&self, output: u64, cause: PgTransactionError) -> Failure {
//!         Failure::Commit(output, cause)
//!     }
//!     fn rollback_unconfirmed(&self, rejection: Failure, cause: PgTransactionError) -> Failure {
//!         Failure::Rollback(Box::new(rejection), cause)
//!     }
//!     fn scope_lost_after_body(&self, result: Result<u64, Failure>, cause: PgScopeLoss) -> Failure {
//!         Failure::Lost(result.map_err(Box::new), cause)
//!     }
//! }
//! # let _ = Policy;
//! ```

#![forbid(unsafe_code)]

mod diagnostic;
mod phased_handler;
mod phases;
#[cfg(feature = "test-support")]
pub mod test_support;

pub use phased_handler::{
    JobFinalization, JobWork, LateJobFinalization, LateJobSettlement, PhasedJob, PhasedJobFailure,
    PhasedJobHandler,
};
pub use phases::JobPhasesRejection;
use phases::job_phases;

use batter_core::{
    BoxError, RegistrationError,
    lifecycle::{ManagedComponent, ManagedSettlement, Supervisor},
    operation::OperationContext,
    registration::{Registration, RegistrationTarget},
};
use runledger_runtime::{
    PreparedSupervisor, RuntimeSettlement, RuntimeShutdownBudget, RuntimeShutdownReport,
    RuntimeShutdownSignal,
};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

/// Re-export of `runledger_postgres::grants` with exact-role grant requirements for this
/// Runledger schema version, preserving `GrantFragment` type identity.
pub use runledger_postgres::grants;

/// Daily-driver Runledger core, persistence, and runtime types re-exported directly for
/// concise imports without traversing `native::*`.
pub use runledger_core::jobs::{
    JobCompletion, JobContext, JobDeadLetterInfo, JobExecution, JobExecutionError, JobFailure,
    JobFailureKind, JobHandler, JobType,
};
pub use runledger_core::prelude::async_trait;
pub use runledger_postgres::jobs::JobEnqueueIntent;
pub use runledger_runtime::Supervisor as RuntimeSupervisor;
pub use runledger_runtime::config::JobsConfig;
pub use runledger_runtime::registry::JobRegistry;

pub use runledger_postgres::{
    AcceptedIntentOutcome, AcceptedIntentState, CorrelatedDefinition, CorrelatedJob,
    IntentCorrelationState, IntentReconciliation, PgAtomicError, PgAtomicUncertainty,
    PgFailurePolicy, PgIntentScope, PgPolicyIntentScope, PgPolicyQueueScope, PgQueueScope,
    PgScopeFailure, PgScopeLoss, PgScopeRolledBack, PgSessionProfile, PgSessionTimeouts,
    PgTransactionError, RequiredIntentError, RetainedIntent, RunledgerDatabase,
    SchemaCompatibilityError, SchemaCompatibilitySnapshot, run_atomic,
    run_atomic_fail_fast_with, run_atomic_with,
};

/// Verify that the PostgreSQL schema matches Runledger's post-idempotency-cutover migrations.
pub async fn verify_schema(
    database: &RunledgerDatabase,
) -> Result<SchemaCompatibilitySnapshot, SchemaCompatibilityError> {
    runledger_postgres::ensure_schema_compatible_after_idempotency_cutover(database).await
}

/// Re-export of `batter_sqlx::PgScopeError`, returned by non-policy
/// [`PgIntentScope::application`] and [`PgQueueScope::application`] scopes.
///
/// ```
/// let _: fn(batter_sqlx::PgScopeError<()>) -> batter_runledger::PgScopeError<()> = |e| e;
/// ```
pub use batter_sqlx::PgScopeError;

/// Direct re-exports of the native Runledger crates (excluding `runledger-tui`), preserving
/// type identity. Bypassing [`register_in`] skips Batter's protected lifecycle; pass
/// [`native::runtime::PreparedSupervisor`] to [`register_in`] for managed supervision.
///
/// ```
/// use batter_runledger::native::{core, postgres, runtime};
/// use std::time::Duration;
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let payload = serde_json::json!({"name": "example"});
/// let intent = postgres::jobs::JobEnqueueIntent::new(
///     core::jobs::JobType::new("example.greeting"),
///     &payload,
///     "example-greeting-1",
/// )
/// .with_max_attempts(1);
/// let config = runtime::config::IntentPromoterConfig::new(Duration::from_millis(50), 10);
/// config.validate()?;
/// # let _ = intent;
/// # Ok(())
/// # }
/// # example().unwrap();
/// ```
pub mod native {
    /// Native contracts: job types, handlers, payload specs and failure kinds.
    pub use runledger_core as core;
    /// Native persistence: migrations, queue operations and durable intents.
    pub use runledger_postgres as postgres;
    /// Native execution: worker configuration, catalog, registry and supervisor.
    pub use runledger_runtime as runtime;

    /// Re-exports Runledger's PostgreSQL test support (`test-support` feature).
    /// For `[dev-dependencies]` only (with Cargo resolver 2+); callers own disposable databases.
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), sqlx::Error> {
    /// let database =
    ///     batter_runledger::native::test_support::create_ephemeral_database("example").await?;
    /// // The caller owns the database for as long as it needs it, then drops it.
    /// let _url = database.url().to_owned();
    /// database.teardown().await
    /// # }
    /// ```
    #[cfg(feature = "test-support")]
    pub use runledger_test_support as test_support;
}

/// Owned native shutdown evidence stored in `managed[*].outcome.settlement`.
/// Inspect via `downcast_ref::<NativeReport>()`; default formatting uses redacted diagnostics.
///
/// ```compile_fail
/// # fn forge(settlement: runledger_runtime::RuntimeSettlement) {
/// let report = batter_runledger::NativeReport { settlement };
/// # }
/// ```
#[derive(Debug)]
pub struct NativeReport {
    settlement: RuntimeSettlement,
}

impl NativeReport {
    /// Complete native evidence, retained inside its consuming classification.
    pub fn native(&self) -> &RuntimeShutdownReport {
        self.settlement.report()
    }

    /// Borrow the unforgeable native settlement without extracting its authority.
    pub fn settlement(&self) -> &RuntimeSettlement {
        &self.settlement
    }
}

impl ManagedSettlement for NativeReport {
    fn is_success(&self) -> bool {
        matches!(self.settlement, RuntimeSettlement::Clean(_))
    }
    fn allows_dependency_cleanup(&self) -> bool {
        matches!(
            self.settlement,
            RuntimeSettlement::Clean(_) | RuntimeSettlement::StoppedWithFailures(_)
        )
    }
}

/// Register owned, validated native preparation directly on a `Supervisor`.
/// Prefer [`register_in`] for canonical protected startup; rejects live supervisors.
///
/// ```compile_fail,E0308
/// # fn example(process: &mut batter_core::lifecycle::Supervisor, context: batter_core::operation::OperationContext, live: runledger_runtime::Supervisor) {
/// batter_runledger::register(process, "worker", context, live).unwrap();
/// # }
/// ```
///
/// ```compile_fail,E0308
/// # fn example(process: &mut batter_core::lifecycle::Supervisor, context: batter_core::operation::OperationContext, live: runledger_runtime::Supervisor) {
/// batter_runledger::register(process, "worker", context, move || Ok(live)).unwrap();
/// # }
/// ```
pub fn register(
    process: &mut Supervisor,
    name: &'static str,
    startup: OperationContext,
    prepared: PreparedSupervisor,
) -> Result<(), RegistrationError> {
    register_impl(process.registration(), name, startup, prepared)
}

/// Register owned native preparation through a constrained registration target.
/// Exposes no live supervisor or lifecycle controls; settlement matches [`register`].
///
/// ```no_run
/// use batter_core::{BoxError, operation::OperationContext,
///     startup::ProtectedStartupScope};
/// use runledger_runtime::{config::JobsConfig, registry::JobRegistry};
/// use std::time::Duration;
///
/// fn register(
///     scope: &mut ProtectedStartupScope,
///     pool: &sqlx::PgPool,
///     config: JobsConfig,
///     registry: JobRegistry,
/// ) -> Result<(), BoxError> {
///     let native = runledger_runtime::Supervisor::builder(pool, config)?
///         .with_registry(registry).prepare()?;
///     batter_runledger::register_in(
///         scope,
///         "worker",
///         batter_core::operation::OperationOwner::new(Duration::from_secs(1))?.into_context(),
///         native,
///     )?;
///     Ok(())
/// }
/// ```
pub fn register_in<T: RegistrationTarget + ?Sized>(
    target: &mut T,
    name: &'static str,
    startup: OperationContext,
    prepared: PreparedSupervisor,
) -> Result<(), RegistrationError> {
    register_impl(target.registration(), name, startup, prepared)
}

fn register_impl(
    mut registration: Registration<'_>,
    name: &'static str,
    startup: OperationContext,
    prepared: PreparedSupervisor,
) -> Result<(), RegistrationError> {
    registration.register_managed(name, startup, move |budget| {
        let budget = RuntimeShutdownBudget::new(budget.graceful(), budget.abort())?;
        let native = prepared.start();
        let initialization = native.startup_observer();
        let stop = native.shutdown_handle();
        let stopping = stop.clone();
        Ok(ManagedComponent::new(
            async move {
                initialization
                    .wait_initialized()
                    .await
                    .map_err(|error| Box::new(error) as BoxError)
            },
            async move { stopping.requested().await },
            move |started| stop.request_shutdown_since(started),
            ReportFuture {
                inner: Box::pin(
                    native.run_until_shutdown_report(RuntimeShutdownSignal::pending(), budget),
                ),
            },
        ))
    })
}

// Preserve the native report before destroying its completed driver future.
// An async mapping with an owned await temporary could drop it before transfer.
struct ReportFuture<F> {
    inner: Pin<Box<F>>,
}
impl<F: Future<Output = RuntimeShutdownReport>> Future for ReportFuture<F> {
    type Output = NativeReport;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.inner.as_mut().poll(cx).map(|native| NativeReport {
            settlement: native.classify(),
        })
    }
}
