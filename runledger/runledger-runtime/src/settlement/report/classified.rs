//! Consuming settlement classification and unforgeable cleanup authority.

use super::{RuntimeShutdownFailure, RuntimeShutdownReport};

/// The consuming, report-derived classification of shutdown and cleanup authority.
///
/// Match all three outcomes at the application shutdown boundary. The distinct,
/// opaque payloads cannot be constructed, relabeled, or separated from their
/// evidence by downstream code. Only the two cleanup-safe payloads can yield a
/// permit, and doing so consumes the payload. Neither reports nor payloads clone.
///
/// ```compile_fail
/// use runledger_runtime::{RuntimeSettlement, RuntimeStoppedWithFailures};
/// fn relabel(failed: RuntimeStoppedWithFailures) -> RuntimeSettlement {
///     RuntimeSettlement::Clean(failed)
/// }
/// ```
#[derive(Debug)]
#[must_use = "match the settlement before releasing dependencies or choosing process status"]
pub enum RuntimeSettlement {
    /// Shutdown succeeded and dependency cleanup is permitted.
    Clean(RuntimeCleanSettlement),
    /// Shutdown failed, but dependency cleanup is permitted.
    StoppedWithFailures(RuntimeStoppedWithFailures),
    /// Cleanup cannot be proven safe. Tracked tasks may all have joined, but an
    /// earlier interrupted callback can have left untracked application children.
    Unsettled(RuntimeUnsettled),
}

impl RuntimeSettlement {
    /// Retained evidence for diagnostics. Borrowing cannot reclassify the report
    /// or issue additional permits.
    pub fn report(&self) -> &RuntimeShutdownReport {
        match self {
            Self::Clean(outcome) => outcome.report(),
            Self::StoppedWithFailures(outcome) => outcome.report(),
            Self::Unsettled(outcome) => outcome.report(),
        }
    }
}

/// Proof of successful shutdown, with one owned cleanup capability.
///
/// ```compile_fail
/// use runledger_runtime::RuntimeCleanSettlement;
/// fn extract_twice(clean: RuntimeCleanSettlement) {
///     let first = clean.into_cleanup_permit();
///     let second = clean.into_cleanup_permit();
/// }
/// ```
///
/// ```compile_fail
/// use runledger_runtime::{RuntimeCleanSettlement, RuntimeShutdownReport, RuntimeShutdownCleanupPermit};
/// fn forge(report: RuntimeShutdownReport, cleanup: RuntimeShutdownCleanupPermit) -> RuntimeCleanSettlement {
///     RuntimeCleanSettlement { report, cleanup }
/// }
/// ```
#[derive(Debug)]
#[must_use = "consume the clean settlement at the dependency cleanup boundary"]
pub struct RuntimeCleanSettlement {
    pub(super) report: RuntimeShutdownReport,
    pub(super) cleanup: RuntimeShutdownCleanupPermit,
}

impl RuntimeCleanSettlement {
    pub fn report(&self) -> &RuntimeShutdownReport {
        &self.report
    }

    /// Transfer the sole cleanup capability for this report to an application
    /// adapter. Inspect or log the borrowed evidence before consuming this value.
    pub fn into_cleanup_permit(self) -> RuntimeShutdownCleanupPermit {
        self.cleanup
    }
}

/// A failed shutdown whose dependency cleanup is authorized either by
/// conservative [`RuntimeShutdownReport::classify`] or by
/// [`crate::low_level::classify_assuming_owned_callbacks`] under the caller's
/// callback-ownership obligation.
///
/// ```compile_fail
/// use runledger_runtime::RuntimeStoppedWithFailures;
/// fn duplicate(stopped: RuntimeStoppedWithFailures) {
///     let copy = stopped.clone();
/// }
/// ```
#[derive(Debug)]
#[must_use = "retain the failure and consume the cleanup capability"]
pub struct RuntimeStoppedWithFailures {
    pub(super) report: RuntimeShutdownReport,
    pub(super) failure: RuntimeShutdownFailure,
    pub(super) cleanup: RuntimeShutdownCleanupPermit,
}

impl RuntimeStoppedWithFailures {
    pub fn report(&self) -> &RuntimeShutdownReport {
        &self.report
    }

    /// The primary process failure; inspect the report for all retained evidence.
    #[must_use]
    pub fn failure(&self) -> &RuntimeShutdownFailure {
        &self.failure
    }

    /// Consume this outcome into its cleanup authority and process failure.
    /// The required failure cannot be lost through a success-shaped return value.
    pub fn into_parts(self) -> (RuntimeShutdownCleanupPermit, RuntimeShutdownFailure) {
        (self.cleanup, self.failure)
    }
}

/// Evidence insufficient to authorize dependency cleanup. No operation on this
/// payload yields a cleanup permit or an owned report that could be reclassified.
///
/// ```compile_fail
/// use runledger_runtime::RuntimeUnsettled;
/// fn release(outcome: RuntimeUnsettled) {
///     let permit = outcome.into_cleanup_permit();
/// }
/// ```
#[derive(Debug)]
#[must_use = "inspect the unsettled evidence and retain dependencies"]
pub struct RuntimeUnsettled {
    pub(super) report: RuntimeShutdownReport,
    pub(super) failure: RuntimeShutdownFailure,
}

impl RuntimeUnsettled {
    pub fn report(&self) -> &RuntimeShutdownReport {
        &self.report
    }

    #[must_use]
    pub fn failure(&self) -> &RuntimeShutdownFailure {
        &self.failure
    }

    /// Consume the evidence into its primary process failure, without authorizing
    /// dependency cleanup.
    #[must_use]
    pub fn into_failure(self) -> RuntimeShutdownFailure {
        self.failure
    }
}

/// An externally unforgeable capability to release dependencies after shutdown.
///
/// Values originate only from consuming [`RuntimeShutdownReport::classify`]
/// (conservative settlement) or
/// [`crate::low_level::classify_assuming_owned_callbacks`] (which authorizes
/// cleanup after strictly historical callback interruptions under the caller's
/// explicit callback-ownership promise) and extracting a cleanup-permitting
/// outcome. This type is neither `Clone` nor `Copy`. An application cleanup
/// adapter must require and consume the permit. When issued through
/// [`crate::low_level::classify_assuming_owned_callbacks`], its validity relies
/// on callback ownership and the cutoff observed at classification. An
/// enclosing owner must supply its final cutoff before classifying, or retain
/// the interruption evidence and reconcile it again before releasing shared
/// dependencies. The permit itself cannot observe later peer stops.
///
/// ```compile_fail
/// use runledger_runtime::RuntimeShutdownCleanupPermit;
///
/// let _ = RuntimeShutdownCleanupPermit { _private: () };
/// ```
///
/// ```compile_fail
/// use runledger_runtime::RuntimeShutdownCleanupPermit;
/// fn duplicate(permit: RuntimeShutdownCleanupPermit) {
///     let copy = permit.clone();
/// }
/// ```
#[derive(Debug)]
#[must_use = "pass the cleanup permit to the dependency-release boundary"]
pub struct RuntimeShutdownCleanupPermit {
    pub(super) _private: (),
}
