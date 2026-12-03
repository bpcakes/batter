//! Optional Runledger lifecycle translation. Native supervision and durable job
//! policy stay in Runledger; Batter owns process registration and dependency cleanup.
//!
//! [`register_in`] starts prepared native work only after validated protected
//! registration and driver startup. Native local-loop acknowledgement controls component readiness;
//! dependency health and explicit application approval remain separate. No durable
//! startup control job, termination gate or application report channel is required.
//! After startup transfers the running owner, await
//! [`batter_core::lifecycle::RunningSupervisor::wait_checked`] (or
//! [`batter_core::lifecycle::RunningSupervisor::wait_outcome`] to distinguish a
//! clean stop after earlier callback interruptions from a failed stop) for the
//! complete managed settlement and process cleanup classification. A native
//! settlement cannot by itself prove remote effects or arbitrary detached work
//! stopped; applications whose callbacks own all their work may opt into
//! [`low_level::register_in_assuming_owned_callbacks`] at the root so dependency
//! cleanup still runs after earlier callback interruptions.
//!
//! [`PhasedJob`] owns handler work/finalization with borrowed execution services.
//! Its required failure classifier receives complete phase evidence.
//! The adapter derives Batter work and finalization contexts internally
//! from the native invocation: its deadline is the worker's own, and the
//! invocation's exit cancels both phases without a guard or forwarding task.
//! A test drives one handler without a worker, queue or database through
//! `test_support::HandlerInvocation`, selected by the `test-support` feature.
//!
//! Direct adapter consumers can implement [`PgFailurePolicy`] using only this
//! crate's exports, retaining the concrete causes and provisional outcomes:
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

pub mod low_level;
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
    lifecycle::{ManagedComponent, ManagedDisposition, ManagedSettlement, Supervisor},
    operation::OperationContext,
    registration::{Registration, RegistrationTarget},
};
use runledger_runtime::{
    PreparedSupervisor, RuntimeSettlement, RuntimeShutdownBudget, RuntimeShutdownCause,
    RuntimeShutdownFailure, RuntimeShutdownReport, RuntimeShutdownSignal,
};
use std::{
    any::Any,
    future::Future,
    num::NonZeroU64,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

/// Exact-role grant requirements for this Runledger schema version.
///
/// This is the native `runledger_postgres::grants` module itself, so one
/// `batter` dependency reaches the same operation selections and the same
/// `batter_sqlx::verification::GrantFragment` identity as a direct consumer.
pub use runledger_postgres::grants;

pub use runledger_postgres::{
    AcceptedIntentOutcome, AcceptedIntentState, CorrelatedDefinition, CorrelatedJob,
    IntentCorrelationState, IntentReconciliation, PgAtomicError, PgAtomicUncertainty,
    PgFailurePolicy, PgIntentScope, PgPolicyIntentScope, PgPolicyQueueScope, PgQueueScope,
    PgScopeFailure, PgScopeLoss, PgScopeRolledBack, PgSessionProfile, PgSessionTimeouts,
    PgTransactionError, RequiredIntentError, RetainedIntent, RunledgerDatabase,
    SchemaCompatibilitySnapshot,
    ensure_schema_compatible_after_idempotency_cutover as verify_schema, run_atomic,
    run_atomic_fail_fast_with, run_atomic_with,
};

/// The error returned by non-policy [`PgIntentScope::application`] and
/// [`PgQueueScope::application`]. Policy scopes' `sql` methods instead return
/// the consumer error selected by [`PgFailurePolicy`].
///
/// This re-export needs no direct `batter-sqlx` import in consumer code and
/// preserves the original type identity:
/// ```
/// let _: fn(batter_sqlx::PgScopeError<()>) -> batter_runledger::PgScopeError<()> = |e| e;
/// ```
pub use batter_sqlx::PgScopeError;

/// The exact native Runledger packages this adapter resolves.
///
/// These namespaces exist so one `batter` dependency can reach the native
/// worker, catalog, configuration, queue and migration APIs that this adapter
/// does not translate. They are the native packages themselves, so every type
/// has the same identity through the direct and facade paths.
///
/// They are deliberately low-level. Runledger keeps ownership of durable job
/// policy, persistence, scheduling and descendant supervision; nothing here is
/// wrapped, re-validated or brought under Batter's protected lifecycle. A caller
/// that builds a live native supervisor itself takes on the obligations
/// [`register_in`] otherwise discharges: observing initialization,
/// requesting shutdown within a budget, classifying the settlement and ordering
/// dependency cleanup after it. Use [`register_in`] with an inert
/// [`native::runtime::PreparedSupervisor`] for the protected composition; reach for
/// these namespaces for the preparation, schema and queue operations that have
/// no Batter-owned equivalent.
///
/// Runledger's fifth package, the `runledger-tui` operator binary, has no
/// library target and therefore no namespace here.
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

    /// Runledger's own PostgreSQL test support, selected with `test-support`.
    ///
    /// Test-only reachability so an external consumer's tests need no second
    /// native declaration. Docker provisioning, the shared container, the
    /// ephemeral-database connection budget and teardown remain Runledger's;
    /// this is not a Batter fixture harness and callers still own creating,
    /// consuming and dropping each disposable database. Never select it in a
    /// deployed graph. Selecting it only in `[dev-dependencies]` requires Cargo
    /// resolver 2 or 3 to keep it out of ordinary builds; set `resolver = "3"`
    /// under `[workspace]` at a virtual workspace root. Resolver 1 unifies the
    /// development features into normal dependencies too. Other selected
    /// features or dependencies must not enable it in the deployed graph either.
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

/// Original native shutdown evidence from a single Runledger worker.
///
/// The process report retains this concrete type under
/// `managed[*].outcome.settlement`; use `downcast_ref::<NativeReport>()` for
/// explicit diagnostic inspection of native loop and callback evidence. Default
/// formatting uses native redacted diagnostics.
///
/// This value is an **unreconciled per-component diagnostic snapshot**, never
/// process-level cleanup authority: a peer managed component can reveal an
/// earlier process stop clock after this worker settled, causing
/// [`batter_core::lifecycle::SettlementEvidence::disposition`] to downgrade to
/// [`ManagedDisposition::Unsettled`] while the downcast `NativeReport` keeps
/// its original [`RuntimeSettlement`]. Always read process-wide cleanup
/// authority from [`batter_core::lifecycle::ShutdownOutcome`] (and inspect
/// [`batter_core::lifecycle::ShutdownReport::cleanup`] for which finalizers
/// actually ran or were skipped), not from this type or from any single
/// component's evidence. Use
/// [`batter_core::lifecycle::SettlementEvidence::disposition`] only to explain
/// this single managed component's reconciled contribution to the process
/// decision: a sibling direct or managed component can still cause the
/// supervisor to skip process cleanup even when this worker is
/// [`ManagedDisposition::Clean`].
///
/// Migration: `NativeReport::is_success`, `NativeReport::allows_dependency_cleanup`,
/// `NativeReport::disposition`, and `impl ManagedSettlement for NativeReport`
/// were removed so callers cannot act on unreconciled native snapshots; match
/// [`batter_core::lifecycle::ShutdownOutcome`] (and inspect
/// [`batter_core::lifecycle::ShutdownReport::cleanup`]) for process-wide
/// cleanup decisions, read
/// [`batter_core::lifecycle::SettlementEvidence::disposition`] only to explain
/// this worker's reconciled input, and downcast `NativeReport` only for
/// diagnostics via [`Self::native`] or [`Self::settlement`].
///
/// The classification is owned and cannot be forged or relabeled by consumers:
///
/// ```compile_fail,E0451
/// # fn forge(settlement: runledger_runtime::RuntimeSettlement) {
/// let report = batter_runledger::NativeReport { settlement };
/// # }
/// ```
///
/// Cleanup-disposition queries are intentionally absent on the diagnostic
/// snapshot, even with [`batter_core::lifecycle::ManagedSettlement`] in scope:
///
/// ```compile_fail,E0599
/// use batter_core::lifecycle::ManagedSettlement;
/// fn stale_cleanup_check(report: &batter_runledger::NativeReport) {
///     let _ = report.disposition();
/// }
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

    /// Borrow the unforgeable native settlement for diagnostics without
    /// treating it as reconciled process cleanup authority.
    pub fn settlement(&self) -> &RuntimeSettlement {
        &self.settlement
    }
}

/// Private settlement carrier so [`NativeReport`] never implements
/// [`ManagedSettlement`] publicly and cannot expose an unreconciled
/// disposition even when that trait is imported.
struct ClassifiedNativeReport(NativeReport);

impl ManagedSettlement for ClassifiedNativeReport {
    fn disposition(&self) -> ManagedDisposition {
        let report = self.0.settlement.report();
        let latest_prior_interruption_at = report.latest_prior_callback_interruption_at();
        match &self.0.settlement {
            RuntimeSettlement::Clean(_) => ManagedDisposition::Clean,
            RuntimeSettlement::StoppedWithFailures(stopped) => {
                match (report.cause(), stopped.failure()) {
                    (
                        RuntimeShutdownCause::Requested,
                        RuntimeShutdownFailure::EarlierCallbackInterruptions { count },
                    ) => match (NonZeroU64::new(*count), latest_prior_interruption_at) {
                        (Some(count), Some(latest_at)) => {
                            ManagedDisposition::CleanupPermittedAfterEarlierInterruptions {
                                count,
                                latest_at,
                            }
                        }
                        _ => ManagedDisposition::FailedWithCleanupPermitted {
                            latest_prior_interruption_at,
                        },
                    },
                    _ => ManagedDisposition::FailedWithCleanupPermitted {
                        latest_prior_interruption_at,
                    },
                }
            }
            RuntimeSettlement::Unsettled(unsettled) => {
                match (report.cause(), unsettled.failure()) {
                    (
                        RuntimeShutdownCause::Requested,
                        RuntimeShutdownFailure::EarlierCallbackInterruptions { count },
                    ) => match (NonZeroU64::new(*count), latest_prior_interruption_at) {
                        (Some(count), Some(latest_at)) => {
                            ManagedDisposition::CleanupSkippedAfterEarlierInterruptions {
                                count,
                                latest_at,
                            }
                        }
                        _ => ManagedDisposition::Unsettled,
                    },
                    _ => ManagedDisposition::Unsettled,
                }
            }
        }
    }

    fn into_diagnostic(self) -> Arc<dyn Any + Send + Sync> {
        Arc::new(self.0)
    }
}

/// Register owned, validated native preparation. This accepts no live supervisor
/// or application factory. Name validation precedes transfer, and native tasks
/// start only when the process driver takes ownership.
/// Schema/catalog synchronization and dependency acquisition belong to owned
/// application startup before registration.
///
/// Prefer [`register_in`] inside canonical protected startup. This signature
/// remains for lower-level direct-supervisor composition.
/// A live native supervisor cannot be passed through the protected boundary:
///
/// ```compile_fail,E0308
/// # fn example(process: &mut batter_core::lifecycle::Supervisor, context: batter_core::operation::OperationContext, live: runledger_runtime::Supervisor) {
/// batter_runledger::register(process, "worker", context, live).unwrap();
/// # }
/// ```
/// A closure cannot hide an already-running supervisor either:
///
/// ```compile_fail,E0308
/// # fn example(process: &mut batter_core::lifecycle::Supervisor, context: batter_core::operation::OperationContext, live: runledger_runtime::Supervisor) {
/// batter_runledger::register(process, "worker", context, move || Ok(live)).unwrap();
/// # }
/// ```
/// The caller-obligation registration helpers live only in [`low_level`], with
/// no crate-root alias:
///
/// ```compile_fail,E0425
/// let _ = batter_runledger::register_in_assuming_owned_callbacks;
/// ```
pub fn register(
    process: &mut Supervisor,
    name: &'static str,
    startup: OperationContext,
    prepared: PreparedSupervisor,
) -> Result<(), RegistrationError> {
    register_impl(
        process.registration(),
        name,
        startup,
        prepared,
        CallbackCleanupPolicy::Conservative,
    )
}

/// Register owned native preparation through constrained registration authority.
///
/// The protected target never receives a live native supervisor and exposes no
/// process-start or cleanup-extraction operations. Native initialization, stop,
/// and complete settlement remain identical to [`register`].
///
/// At managed launch the prepared and process runtimes must share their Tokio
/// clock domain (the same runtime or two multithread runtimes).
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
    register_impl(
        target.registration(),
        name,
        startup,
        prepared,
        CallbackCleanupPolicy::Conservative,
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CallbackCleanupPolicy {
    Conservative,
    AssumeOwnedCallbacks,
}

pub(crate) fn register_impl(
    mut registration: Registration<'_>,
    name: &'static str,
    startup: OperationContext,
    prepared: PreparedSupervisor,
    policy: CallbackCleanupPolicy,
) -> Result<(), RegistrationError> {
    registration.register_managed(name, startup, move |budget| {
        let budget = RuntimeShutdownBudget::new(budget.graceful(), budget.abort())?;
        let (native, stop) = prepared.start_with_enclosing_clock()?;
        let initialization = native.startup_observer();
        let stopping = stop.clone();
        Ok(ManagedComponent::new(
            async move {
                initialization
                    .wait_initialized()
                    .await
                    .map_err(|error| Box::new(error) as BoxError)
            },
            async move { stopping.requested().await },
            move |started| runledger_runtime::low_level::request_shutdown_since(&stop, started),
            ReportFuture {
                inner: Box::pin(
                    native.run_until_shutdown_report(RuntimeShutdownSignal::pending(), budget),
                ),
                policy,
            },
        ))
    })
}

// Preserve the native report before destroying its completed driver future.
// An async mapping with an owned await temporary could drop it before transfer.
struct ReportFuture<F> {
    inner: Pin<Box<F>>,
    policy: CallbackCleanupPolicy,
}
impl<F: Future<Output = RuntimeShutdownReport>> Future for ReportFuture<F> {
    type Output = ClassifiedNativeReport;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let policy = self.policy;
        self.inner.as_mut().poll(cx).map(|native| {
            ClassifiedNativeReport(NativeReport {
                settlement: match policy {
                    CallbackCleanupPolicy::Conservative => native.classify(),
                    CallbackCleanupPolicy::AssumeOwnedCallbacks => {
                        runledger_runtime::low_level::classify_assuming_owned_callbacks(native)
                    }
                },
            })
        })
    }
}
