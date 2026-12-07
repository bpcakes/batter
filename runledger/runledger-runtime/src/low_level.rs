//! Lower-level runtime shutdown boundaries with caller-owned obligations.
//!
//! Ordinary callers consume [`crate::RuntimeShutdownReport::classify`], which
//! treats earlier callback interruptions as permanently disqualifying dependency
//! cleanup because Rust cannot prove an interrupted callback spawned no
//! untracked tasks. [`classify_assuming_owned_callbacks`] relaxes only that
//! historical-interruption gate when the application root explicitly accepts callback ownership.

use crate::{EnclosingSupervisorShutdown, RuntimeSettlement, RuntimeShutdownReport};
use tokio::time::Instant;

/// Forward an enclosing owner's recorded stop instant to the native supervisor.
///
/// The owner must supply the actual stop instant sampled on the clock domain
/// validated by [`crate::PreparedSupervisor::start_with_enclosing_clock`].
/// Forwarding may happen on another thread. Tokio instants do not identify
/// their source clock, and a later sample can incorrectly classify a callback
/// interrupted during shutdown as historical. Forward the earliest enclosing
/// stop before using [`classify_assuming_owned_callbacks`] to authorize cleanup.
///
/// Returns the earliest known native or enclosing stop. If the first native
/// stop could not be timed, the earliest known enclosing stop is acknowledged.
/// If clock sampling fails during forwarding, the supplied stop instant still
/// governs callback classification and acknowledgement. Local shutdown deadlines
/// may start earlier using the supervisor's clock capture as a conservative bound.
/// An earlier enclosing stop tightens active shutdown deadlines. Later requests preserve the earliest
/// deadline and the first native cause.
///
/// Migration: `EnclosingSupervisorShutdown::request_shutdown_since` and
/// `SupervisorShutdown::request_shutdown_since` moved to this function. Pass
/// the enclosing handle returned by [`crate::PreparedSupervisor::start_with_enclosing_clock`].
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

/// Classify `report` under the caller's promise that every callback registered
/// on the originating supervisor owns all its work within its callback future.
///
/// This obligation covers main job handlers, dead-letter hooks,
/// [`crate::JobLifecycleObserver`] callbacks, and
/// [`runledger_core::jobs::JobInvocation::on_end`] hooks or custom wakers: none
/// may leave detached tasks (`tokio::spawn`, `spawn_blocking`, or OS threads)
/// accessing shared dependencies after the callback returns, panics, or is
/// dropped on timeout or lease loss.
///
/// This call checks the captured interruptions against the latest enclosing
/// clock supplied through
/// [`request_shutdown_since`],
/// including clocks forwarded after the terminal driver queued its report.
/// A direct enclosing owner must finish forwarding its earliest stop instant
/// before classification. If a peer can still tighten it, retain the report and
/// defer classification until that clock is final. A permit already extracted
/// from the settlement cannot observe a later clock update.
///
/// Earlier callback interruptions remain recorded on the report and still
/// prevent [`RuntimeSettlement::Clean`], producing
/// [`RuntimeSettlement::StoppedWithFailures`] with
/// [`crate::RuntimeShutdownFailure::EarlierCallbackInterruptions`] when the
/// stop itself settled cooperatively. Callbacks interrupted while stopping,
/// panicking signals, loop or descendant join failures, abort timeouts, and
/// interrupted settlement still return [`RuntimeSettlement::Unsettled`].
///
/// Consuming `report` prevents reclassifying an already-settled report:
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
