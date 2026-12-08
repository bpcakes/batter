//! Lower-level Runledger registration boundaries with caller-owned callback obligations.
//! Prefer [`crate::register_in`] for the conservative default.

use crate::CallbackCleanupPolicy;
use batter_core::{
    RegistrationError, lifecycle::Supervisor, operation::OperationContext,
    registration::RegistrationTarget,
};
use runledger_runtime::PreparedSupervisor;

/// Register owned native preparation under the caller's promise that no shared-dependency
/// work outlives any callback future reachable from `prepared`, however it ends;
/// strictly pre-stop interruptions then still permit dependency cleanup.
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
