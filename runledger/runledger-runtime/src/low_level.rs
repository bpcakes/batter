//! Lower-level runtime classification boundaries with caller-owned obligations.
//!
//! Ordinary callers consume [`crate::RuntimeShutdownReport::classify`], which
//! treats earlier callback interruptions as permanently disqualifying dependency
//! cleanup because Rust cannot prove an interrupted callback spawned no
//! untracked tasks. The helper below relaxes only that historical-interruption
//! gate when the application root explicitly accepts callback ownership.

use crate::{RuntimeSettlement, RuntimeShutdownReport};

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
/// [`crate::EnclosingSupervisorShutdown::request_shutdown_since`],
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
