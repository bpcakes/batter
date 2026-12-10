//! Lower-level shutdown boundaries with caller-owned clock or callback obligations.
//! Prefer [`crate::RuntimeShutdownReport::classify`] for conservative defaults.

use crate::{EnclosingSupervisorShutdown, RuntimeSettlement, RuntimeShutdownReport};
use tokio::time::Instant;

/// Forward an enclosing owner's stop instant sampled on the clock validated by
/// [`crate::PreparedSupervisor::start_with_enclosing_clock`], returning the earliest
/// observed native or enclosing stop (local deadlines still tighten to the capture bound).
///
/// Migration: replaces `{EnclosingSupervisorShutdown,SupervisorShutdown}::request_shutdown_since`.
///
/// ```compile_fail,E0308
/// fn forward(handle: &runledger_runtime::SupervisorShutdown, started: tokio::time::Instant) {
///     runledger_runtime::low_level::request_shutdown_since(handle, started);
/// }
/// ```
pub fn request_shutdown_since(
    enclosing: &EnclosingSupervisorShutdown,
    started: Instant,
) -> Instant {
    enclosing.handle.request_since(started)
}

/// Classify `report` under the caller's promise that no shared-dependency work outlives any
/// callback future, however it ends. Forward the final earliest [`request_shutdown_since`]
/// cutoff before classifying (permits ignore later updates); stop-time interruptions stay `Unsettled`.
///
/// ```compile_fail
/// use runledger_runtime::{RuntimeSettlement, low_level};
///
/// fn reclassify(outcome: RuntimeSettlement) -> RuntimeSettlement {
///     low_level::classify_assuming_owned_callbacks(*outcome.report())
/// }
/// ```
///
/// ```compile_fail
/// use runledger_runtime::{RuntimeShutdownReport, low_level};
///
/// fn classify_twice(report: RuntimeShutdownReport) {
///     let _first = low_level::classify_assuming_owned_callbacks(report);
///     let _second = report.classify();
/// }
/// ```
#[must_use = "match the settlement before releasing dependencies or choosing process status"]
pub fn classify_assuming_owned_callbacks(report: RuntimeShutdownReport) -> RuntimeSettlement {
    report.classify_assuming_owned_callbacks()
}
