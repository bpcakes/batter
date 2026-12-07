use super::{RuntimeTaskRecord, UnsettledRuntimeTask};

/// Handler, observer, or hook interruption from timeout, panic, lease handling, or
/// `JobExecution::record_contained_interruption`. Formatting redacts panic payloads and
/// main-handler messages; access payloads explicitly.
#[derive(Clone)]
pub enum RuntimeCallbackFailure {
    TimedOut {
        callback: &'static str,
    },
    Panicked {
        callback: &'static str,
        message: String,
    },
    LeaseMaintenance {
        callback: &'static str,
    },
}

impl RuntimeCallbackFailure {
    #[must_use]
    pub fn callback(&self) -> &'static str {
        match self {
            Self::TimedOut { callback }
            | Self::Panicked { callback, .. }
            | Self::LeaseMaintenance { callback } => callback,
        }
    }
}

impl std::fmt::Debug for RuntimeCallbackFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut { callback } => f.debug_tuple("TimedOut").field(callback).finish(),
            Self::Panicked { callback, .. } => f.debug_tuple("Panicked").field(callback).finish(),
            Self::LeaseMaintenance { callback } => {
                f.debug_tuple("LeaseMaintenance").field(callback).finish()
            }
        }
    }
}
use crate::{RuntimeError, RuntimeLoopExit, RuntimeShutdownSignalError};
use std::{num::NonZeroUsize, sync::Arc, time::Duration};
use tokio::{task::JoinError, time::Instant};

mod failure;
pub use failure::RuntimeShutdownFailure;

/// Validated graceful and abort/join intervals. Both consume one first-stop clock.
#[derive(Clone, Copy, Debug)]
pub struct RuntimeShutdownBudget {
    graceful: Duration,
    abort: Duration,
}

impl RuntimeShutdownBudget {
    pub(crate) fn graceful_allowance(self) -> Duration {
        self.graceful
    }

    /// Validates the `graceful` and `abort` shutdown allowances before starting work.
    /// Returns [`RuntimeError::ShutdownBudgetOverflow`] on duration overflow or
    /// [`RuntimeError::ShutdownTimeoutTooLarge`] if the total cannot form an instant.
    pub fn new(graceful: Duration, abort: Duration) -> Result<Self, RuntimeError> {
        let total = graceful
            .checked_add(abort)
            .ok_or(RuntimeError::ShutdownBudgetOverflow { graceful, abort })?;
        Instant::now()
            .checked_add(total)
            .ok_or(RuntimeError::ShutdownTimeoutTooLarge { timeout: total })?;
        Ok(Self { graceful, abort })
    }

    pub fn total_allowance(self) -> Duration {
        self.graceful + self.abort
    }

    pub(crate) fn deadlines(self, start: Instant) -> Option<(Instant, Instant)> {
        Some((
            start.checked_add(self.graceful)?,
            start.checked_add(self.total_allowance())?,
        ))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeShutdownCause {
    Requested,
    SignalFailed,
    LoopFailure(&'static str),
    DescendantFailure {
        task: &'static str,
        id: tokio::task::Id,
    },
}

#[derive(Clone)]
pub struct RuntimeLoopRecord {
    pub task: &'static str,
    pub result: Result<RuntimeLoopExit, Arc<JoinError>>,
    /// A request was issued; a successful join means completion won the race.
    pub abort_requested: bool,
}

impl std::fmt::Debug for RuntimeLoopRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeLoopRecord")
            .field("task", &self.task)
            .field("abort_requested", &self.abort_requested)
            .field("joined", &true)
            .field("failed", &self.failed())
            .finish()
    }
}

impl RuntimeLoopRecord {
    pub fn failed(&self) -> bool {
        !matches!(self.result, Ok(RuntimeLoopExit::Shutdown))
    }

    /// Whether this loop's only failure is the cancellation the supervisor asked
    /// for. Such a record is a consequence of stopping, not a reason for it.
    #[must_use]
    pub fn cancelled_by_abort(&self) -> bool {
        self.abort_requested
            && self
                .result
                .as_ref()
                .is_err_and(|source| source.is_cancelled())
    }

    #[must_use]
    pub fn failure(&self) -> Option<RuntimeShutdownFailure> {
        match &self.result {
            Ok(RuntimeLoopExit::Shutdown) => None,
            Ok(RuntimeLoopExit::Completed) => {
                Some(RuntimeShutdownFailure::LoopExitedUnexpectedly { task: self.task })
            }
            Ok(RuntimeLoopExit::InvalidConfig(source)) => {
                Some(RuntimeShutdownFailure::LoopInvalidConfig {
                    task: self.task,
                    source: *source,
                })
            }
            Err(source) => Some(RuntimeShutdownFailure::LoopJoin {
                task: self.task,
                source: Arc::clone(source),
            }),
        }
    }
}

/// Mutually exclusive terminal state of bounded native shutdown settlement, recording
/// whether the abort phase ran and any tasks still unjoined at the report boundary.
#[derive(Clone, Debug)]
pub enum RuntimeShutdownSettlement {
    Settled,
    GracefulTimeout,
    AbortTimeout {
        unjoined: UnjoinedRuntimeTasks,
    },
    /// Owner was cancelled or unwound before its final settlement boundary; `unjoined` lists
    /// only known unjoined tasks and an empty list does not prove settlement.
    Interrupted {
        unjoined: Vec<UnsettledRuntimeTask>,
    },
}

/// Nonempty collection of native tasks still unjoined at a report boundary, preventing
/// construction of an empty [`RuntimeShutdownSettlement::AbortTimeout`].
#[derive(Clone, Debug)]
pub struct UnjoinedRuntimeTasks {
    tasks: Vec<UnsettledRuntimeTask>,
}

impl UnjoinedRuntimeTasks {
    pub(crate) fn new(tasks: Vec<UnsettledRuntimeTask>) -> Option<Self> {
        (!tasks.is_empty()).then_some(Self { tasks })
    }

    #[must_use]
    pub fn as_slice(&self) -> &[UnsettledRuntimeTask] {
        &self.tasks
    }

    #[must_use]
    pub fn len(&self) -> NonZeroUsize {
        NonZeroUsize::new(self.tasks.len()).expect("unjoined runtime tasks are nonempty")
    }
}

impl RuntimeShutdownSettlement {
    pub(crate) fn after_graceful_timeout(unjoined: Vec<UnsettledRuntimeTask>) -> Self {
        match UnjoinedRuntimeTasks::new(unjoined) {
            Some(unjoined) => Self::AbortTimeout { unjoined },
            None => Self::GracefulTimeout,
        }
    }

    fn unjoined(&self) -> &[UnsettledRuntimeTask] {
        match self {
            Self::AbortTimeout { unjoined } => unjoined.as_slice(),
            Self::Interrupted { unjoined } => unjoined,
            Self::Settled | Self::GracefulTimeout => &[],
        }
    }

    fn graceful_timed_out(&self) -> bool {
        matches!(self, Self::GracefulTimeout | Self::AbortTimeout { .. })
    }

    fn abort_timed_out(&self) -> bool {
        matches!(self, Self::AbortTimeout { .. })
    }
}

/// Consuming, report-derived classification of shutdown and dependency-cleanup authority.
/// Unforgeable payloads ensure only cleanup-safe outcomes can yield a cleanup permit.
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
    Clean(RuntimeCleanSettlement),
    /// Shutdown failed, but dependency cleanup is permitted.
    StoppedWithFailures(RuntimeStoppedWithFailures),
    /// Cleanup cannot be proven safe. Tracked tasks may all have joined, but an
    /// earlier interrupted callback can have left untracked application children.
    Unsettled(RuntimeUnsettled),
}

impl RuntimeSettlement {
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
    report: RuntimeShutdownReport,
    cleanup: RuntimeShutdownCleanupPermit,
}

impl RuntimeCleanSettlement {
    pub fn report(&self) -> &RuntimeShutdownReport {
        &self.report
    }

    pub fn into_cleanup_permit(self) -> RuntimeShutdownCleanupPermit {
        self.cleanup
    }
}

/// A failed shutdown whose dependency cleanup has nevertheless been proven safe.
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
    report: RuntimeShutdownReport,
    failure: RuntimeShutdownFailure,
    cleanup: RuntimeShutdownCleanupPermit,
}

impl RuntimeStoppedWithFailures {
    pub fn report(&self) -> &RuntimeShutdownReport {
        &self.report
    }

    #[must_use]
    pub fn failure(&self) -> &RuntimeShutdownFailure {
        &self.failure
    }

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
    report: RuntimeShutdownReport,
    failure: RuntimeShutdownFailure,
}

impl RuntimeUnsettled {
    pub fn report(&self) -> &RuntimeShutdownReport {
        &self.report
    }

    #[must_use]
    pub fn failure(&self) -> &RuntimeShutdownFailure {
        &self.failure
    }

    #[must_use]
    pub fn into_failure(self) -> RuntimeShutdownFailure {
        self.failure
    }
}

/// Unforgeable, non-`Clone` capability from [`RuntimeShutdownReport::classify`] authorizing
/// dependency release after this runtime settles; does not cover other runtimes or pools.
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
    _private: (),
}

/// Internal bounded native settlement evidence, explicitly partial when interrupted.
/// Retains observed loop outcomes and descendant failures for inspection before cleanup.
#[must_use = "inspect native settlement before releasing its dependencies"]
pub struct RuntimeShutdownReport {
    cause: RuntimeShutdownCause,
    loops: Vec<RuntimeLoopRecord>,
    descendants: Vec<RuntimeTaskRecord>,
    settlement: RuntimeShutdownSettlement,
    observations: RuntimeShutdownObservations,
    callback_failures: Vec<RuntimeCallbackFailure>,
    prior_callback_interruptions: u64,
}

#[derive(Default)]
pub(crate) struct RuntimeShutdownObservations {
    pub(crate) deadline_error: Option<RuntimeError>,
    pub(crate) signal_error: Option<RuntimeShutdownSignalError>,
    pub(crate) signal_panic: Option<crate::RuntimeShutdownSignalPanic>,
}

impl RuntimeShutdownObservations {
    pub(crate) fn from_shutdown(
        shutdown: &crate::shutdown::ShutdownSignal,
        deadline_error: Option<RuntimeError>,
    ) -> Self {
        Self {
            deadline_error,
            signal_error: shutdown.signal_error(),
            signal_panic: shutdown.signal_panic(),
        }
    }
}

impl RuntimeShutdownReport {
    pub(crate) fn unavailable(shutdown: &crate::shutdown::ShutdownSignal) -> Self {
        Self::new(
            shutdown.cause(),
            Vec::new(),
            Vec::new(),
            RuntimeShutdownSettlement::Interrupted {
                unjoined: Vec::new(),
            },
            RuntimeShutdownObservations::from_shutdown(shutdown, None),
            Vec::new(),
            0,
        )
    }

    pub(crate) fn new(
        cause: RuntimeShutdownCause,
        loops: Vec<RuntimeLoopRecord>,
        descendants: Vec<RuntimeTaskRecord>,
        settlement: RuntimeShutdownSettlement,
        observations: RuntimeShutdownObservations,
        callback_failures: Vec<RuntimeCallbackFailure>,
        prior_callback_interruptions: u64,
    ) -> Self {
        Self {
            cause,
            loops,
            descendants,
            settlement,
            observations,
            callback_failures,
            prior_callback_interruptions,
        }
    }

    #[must_use]
    pub fn cause(&self) -> RuntimeShutdownCause {
        self.cause.clone()
    }

    /// Every observed top-level loop outcome, in observation order.
    #[must_use]
    pub fn loops(&self) -> &[RuntimeLoopRecord] {
        &self.loops
    }

    /// Every observed native descendant outcome, in observation order.
    #[must_use]
    pub fn descendants(&self) -> &[RuntimeTaskRecord] {
        &self.descendants
    }

    #[must_use]
    pub fn settlement(&self) -> &RuntimeShutdownSettlement {
        &self.settlement
    }

    /// Known native tasks still unjoined at the report boundary; for interrupted reports, an
    /// empty slice does not prove all native work stopped.
    #[must_use]
    pub fn unjoined(&self) -> &[UnsettledRuntimeTask] {
        self.settlement.unjoined()
    }

    #[must_use]
    pub fn graceful_timed_out(&self) -> bool {
        self.settlement.graceful_timed_out()
    }

    #[must_use]
    pub fn abort_timed_out(&self) -> bool {
        self.settlement.abort_timed_out()
    }

    #[must_use]
    pub fn deadline_error(&self) -> Option<&RuntimeError> {
        self.observations.deadline_error.as_ref()
    }

    /// Returned shutdown-signal error, if observed. Fails shutdown but still permits
    /// dependency cleanup after normal destruction and join (unlike signal panics or aborts).
    #[must_use]
    pub fn signal_error(&self) -> Option<&RuntimeShutdownSignalError> {
        self.observations.signal_error.as_ref()
    }

    /// Observed signal polling and/or destruction panics, if any. Interrupted reports retain
    /// only observations recorded before the settlement owner was lost.
    #[must_use]
    pub fn signal_panic(&self) -> Option<&crate::RuntimeShutdownSignalPanic> {
        self.observations.signal_panic.as_ref()
    }

    /// Callback interruptions observed after shutdown began.
    #[must_use]
    pub fn callback_failures(&self) -> &[RuntimeCallbackFailure] {
        &self.callback_failures
    }

    #[must_use]
    pub fn prior_callback_interruptions(&self) -> u64 {
        self.prior_callback_interruptions
    }

    /// Consumes this report into the authoritative shutdown and cleanup outcome.
    /// Historical callback interruptions remain `Unsettled` even if all tracked tasks join.
    ///
    /// ```compile_fail
    /// use runledger_runtime::RuntimeShutdownReport;
    /// fn classify_twice(report: RuntimeShutdownReport) {
    ///     let first = report.classify();
    ///     let second = report.classify();
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use runledger_runtime::RuntimeShutdownReport;
    /// fn duplicate_report(report: RuntimeShutdownReport) {
    ///     let copy = report.clone();
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use runledger_runtime::RuntimeSettlement;
    /// fn reclassify(outcome: RuntimeSettlement) {
    ///     let duplicate = outcome.report().classify();
    /// }
    /// ```
    pub fn classify(self) -> RuntimeSettlement {
        match (self.permits_dependency_cleanup(), self.failure()) {
            (true, None) => RuntimeSettlement::Clean(RuntimeCleanSettlement {
                report: self,
                cleanup: RuntimeShutdownCleanupPermit { _private: () },
            }),
            (true, Some(failure)) => {
                RuntimeSettlement::StoppedWithFailures(RuntimeStoppedWithFailures {
                    report: self,
                    failure,
                    cleanup: RuntimeShutdownCleanupPermit { _private: () },
                })
            }
            (false, failure) => RuntimeSettlement::Unsettled(RuntimeUnsettled {
                failure: failure.expect("denied cleanup retains a shutdown failure"),
                report: self,
            }),
        }
    }

    pub(crate) fn is_success(&self) -> bool {
        self.permits_dependency_cleanup()
            && matches!(&self.settlement, RuntimeShutdownSettlement::Settled)
            && self.deadline_error().is_none()
            && self.signal_error().is_none()
            && self.loops.iter().all(|record| !record.failed())
            && self.descendants.iter().all(|record| record.error.is_none())
    }

    /// Primary retained failure cause for logs and exit codes (`None` iff classification is
    /// [`RuntimeSettlement::Clean`]). Precedence follows first cause; use
    /// [`Self::classify`] for cleanup authorization.
    #[must_use]
    pub fn failure(&self) -> Option<RuntimeShutdownFailure> {
        match &self.cause {
            RuntimeShutdownCause::SignalFailed => self
                .signal_failure()
                .or_else(|| self.settlement_failure())
                .or_else(|| self.triggering_failure()),
            RuntimeShutdownCause::LoopFailure(_)
            | RuntimeShutdownCause::DescendantFailure { .. } => self
                .triggering_failure()
                .or_else(|| self.settlement_failure()),
            RuntimeShutdownCause::Requested => self
                .settlement_failure()
                .or_else(|| self.triggering_failure()),
        }
    }

    fn triggering_failure(&self) -> Option<RuntimeShutdownFailure> {
        let triggering = match &self.cause {
            RuntimeShutdownCause::LoopFailure(task) => self
                .loops
                .iter()
                .find(|record| record.task == *task)
                .and_then(RuntimeLoopRecord::failure),
            RuntimeShutdownCause::DescendantFailure { id, task } => self
                .descendants
                .iter()
                .find(|record| record.id == *id)
                .and_then(RuntimeTaskRecord::failure)
                .or_else(|| {
                    // Signal polling publishes its fatal cause before Drop or
                    // join. Its retained panic is already triggering evidence;
                    // unrelated failures while draining must not displace it.
                    use crate::RuntimeShutdownSignalPanic::{Poll, PollAndDestruction};
                    match (*task, self.signal_panic()) {
                        (
                            crate::shutdown_signal::TASK_NAME,
                            Some(Poll { .. } | PollAndDestruction { .. }),
                        ) => Some(RuntimeShutdownFailure::SignalPanicked),
                        _ => None,
                    }
                }),
            RuntimeShutdownCause::Requested | RuntimeShutdownCause::SignalFailed => None,
        };
        triggering
            .or_else(|| self.task_failure(true))
            .or_else(|| self.task_failure(false))
            // The normal production path also retains a failed descendant join.
            // This fallback keeps independently retained panic evidence fatal if
            // join normalization or an interrupted producer omits that record.
            .or_else(|| self.signal_panic().map(|_| RuntimeShutdownFailure::SignalPanicked))
    }

    fn task_failure(&self, exclude_own_aborts: bool) -> Option<RuntimeShutdownFailure> {
        let keep = |cancelled_by_abort: bool| !(exclude_own_aborts && cancelled_by_abort);
        self.loops
            .iter()
            .filter(|record| keep(record.cancelled_by_abort()))
            .find_map(RuntimeLoopRecord::failure)
            .or_else(|| {
                self.descendants
                    .iter()
                    .filter(|record| keep(record.cancelled_by_abort()))
                    .find_map(RuntimeTaskRecord::failure)
            })
    }

    fn settlement_failure(&self) -> Option<RuntimeShutdownFailure> {
        if matches!(
            self.settlement,
            RuntimeShutdownSettlement::Interrupted { .. }
        ) {
            return Some(RuntimeShutdownFailure::SettlementInterrupted);
        }
        if self.deadline_error().is_some() {
            return Some(RuntimeShutdownFailure::UnrepresentableDeadline);
        }
        match &self.settlement {
            RuntimeShutdownSettlement::Settled => {}
            RuntimeShutdownSettlement::GracefulTimeout => {
                return Some(RuntimeShutdownFailure::GracefulTimeout);
            }
            RuntimeShutdownSettlement::AbortTimeout { unjoined } => {
                return Some(RuntimeShutdownFailure::AbortTimeout {
                    unjoined: unjoined.len(),
                });
            }
            RuntimeShutdownSettlement::Interrupted { .. } => unreachable!("handled above"),
        }
        if let Some(failure) = self.signal_failure() {
            return Some(failure);
        }
        if let Some(interrupted) = self.callback_failures.first() {
            return Some(RuntimeShutdownFailure::CallbackInterrupted {
                callback: interrupted.callback(),
            });
        }
        if self.prior_callback_interruptions > 0 {
            return Some(RuntimeShutdownFailure::EarlierCallbackInterruptions {
                count: self.prior_callback_interruptions,
            });
        }
        None
    }

    fn signal_failure(&self) -> Option<RuntimeShutdownFailure> {
        self.signal_error()
            .cloned()
            .map(|source| RuntimeShutdownFailure::Signal { source })
    }

    #[must_use]
    pub(crate) fn is_cooperatively_stopped(&self) -> bool {
        self.permits_dependency_cleanup()
    }

    fn permits_dependency_cleanup(&self) -> bool {
        self.prior_callback_interruptions == 0
            && self.callback_failures.is_empty()
            && self.signal_panic().is_none()
            && matches!(
                self.settlement,
                RuntimeShutdownSettlement::Settled | RuntimeShutdownSettlement::GracefulTimeout
            )
            && self.loops.iter().all(|record| record.result.is_ok())
            && self.descendants.iter().all(|record| record.error.is_none())
    }
}

impl std::fmt::Debug for RuntimeShutdownReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeShutdownReport")
            .field("cause", &self.cause)
            .field("loops", &self.loops)
            .field("descendants", &self.descendants)
            .field("settlement", &self.settlement)
            .field("deadline_failed", &self.deadline_error().is_some())
            .field("signal_failed", &self.signal_error().is_some())
            .field("signal_panic", &self.signal_panic())
            .field("callback_failures", &self.callback_failures)
            .field(
                "prior_callback_interruptions",
                &self.prior_callback_interruptions,
            )
            .finish()
    }
}

#[cfg(test)]
mod tests;
