//! Lower-level Runledger registration boundaries with caller-owned obligations.
//!
//! Prefer [`crate::register_in`] for the canonical conservative integration,
//! which skips dependency cleanup after any earlier callback interruption
//! because Rust cannot prove an interrupted callback left no detached tasks.
//! The entry points below relax only that historical-interruption gate when the
//! application root explicitly accepts callback ownership.

use crate::CallbackCleanupPolicy;
use batter_core::{
    RegistrationError, lifecycle::Supervisor, operation::OperationContext,
    registration::RegistrationTarget,
};
use runledger_runtime::PreparedSupervisor;

/// Register owned native preparation under the application root's promise that
/// every callback registered on `prepared` owns all its work within its callback future.
///
/// # Caller obligations
///
/// Rust cannot verify that callbacks spawn no detached work. Before calling
/// this function at the application root, verify that every callback reachable
/// from `prepared` — main job handlers (including [`crate::PhasedJob`]),
/// `JobHandler::on_dead_letter` hooks (in both worker and reaper),
/// [`runledger_runtime::JobLifecycleObserver`] callbacks, and any
/// [`runledger_core::jobs::JobInvocation::on_end`] hooks or custom wakers —
/// never leaves a detached task (`tokio::spawn`, `spawn_blocking`, or OS
/// thread) using shared dependencies (such as a PostgreSQL pool) after the
/// callback future returns, panics, or is dropped on timeout or lease loss.
///
/// With this obligation accepted, historical callback interruptions observed
/// before shutdown began remain retained on [`crate::NativeReport`] and
/// classify a clean stop as
/// [`batter_core::lifecycle::ShutdownOutcome::CleanedUpAfterEarlierInterruptions`],
/// while permitting dependency cleanup (such as closing database pools) to run.
/// Callbacks interrupted *while* stopping, panics, unjoined tasks, abort
/// timeouts and failed finalizers still skip cleanup or classify as
/// [`batter_core::lifecycle::ShutdownOutcome::Failed`].
///
/// Live supervisors and closures still cannot cross this boundary:
///
/// ```compile_fail,E0308
/// # fn example(scope: &mut batter_core::startup::ProtectedStartupScope, context: batter_core::operation::OperationContext, live: runledger_runtime::Supervisor) {
/// batter_runledger::low_level::register_in_assuming_owned_callbacks(scope, "worker", context, live).unwrap();
/// # }
/// ```
///
/// ```compile_fail,E0308
/// # fn example(scope: &mut batter_core::startup::ProtectedStartupScope, context: batter_core::operation::OperationContext, live: runledger_runtime::Supervisor) {
/// batter_runledger::low_level::register_in_assuming_owned_callbacks(scope, "worker", context, move || Ok(live)).unwrap();
/// # }
/// ```
///
/// ```no_run
/// use batter_core::{
///     BoxError,
///     operation::OperationOwner,
///     startup::ProtectedStartupScope,
/// };
/// use runledger_runtime::{config::JobsConfig, registry::JobRegistry};
/// use std::time::Duration;
///
/// fn register_worker(
///     scope: &mut ProtectedStartupScope,
///     pool: &sqlx::PgPool,
///     config: JobsConfig,
///     registry: JobRegistry,
/// ) -> Result<(), BoxError> {
///     let prepared = runledger_runtime::Supervisor::builder(pool, config)?
///         .with_registry(registry)
///         .prepare()?;
///     batter_runledger::low_level::register_in_assuming_owned_callbacks(
///         scope,
///         "worker",
///         OperationOwner::new(Duration::from_secs(5))?.into_context(),
///         prepared,
///     )?;
///     Ok(())
/// }
/// ```
pub fn register_in_assuming_owned_callbacks<T: RegistrationTarget + ?Sized>(
    target: &mut T,
    name: &'static str,
    startup: OperationContext,
    prepared: PreparedSupervisor,
) -> Result<(), RegistrationError> {
    crate::register_impl(
        target.registration(),
        name,
        startup,
        prepared,
        CallbackCleanupPolicy::AssumeOwnedCallbacks,
    )
}

/// Direct-[`Supervisor`] counterpart of [`register_in_assuming_owned_callbacks`],
/// carrying the identical callback-ownership obligation.
///
/// Prefer [`register_in_assuming_owned_callbacks`] inside protected startup.
pub fn register_assuming_owned_callbacks(
    process: &mut Supervisor,
    name: &'static str,
    startup: OperationContext,
    prepared: PreparedSupervisor,
) -> Result<(), RegistrationError> {
    crate::register_impl(
        process.registration(),
        name,
        startup,
        prepared,
        CallbackCleanupPolicy::AssumeOwnedCallbacks,
    )
}
