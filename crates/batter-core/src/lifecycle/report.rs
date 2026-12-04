use super::{ManagedDisposition, ManagedRecord, ShutdownCause, TaskOutcome, TaskRecord};
use crate::{
    cleanup::{CleanupReport, SkipReason},
    periodic::PeriodicRecord,
};
use std::num::NonZeroU64;

/// Complete process report, including teardown failures and unreaped work.
/// Awaiting a raw driver outcome does not by itself establish successful shutdown.
/// Owned drivers expose checked completion for ordinary applications through
/// [`super::RunningSupervisor::wait_checked`] and
/// [`super::RunningSupervisor::shutdown_checked`], and exhaustive classification
/// through [`super::RunningSupervisor::wait_outcome`] and
/// [`super::RunningSupervisor::shutdown_outcome`]. Their raw report methods
/// return a [`super::SharedShutdownReport`] on coordinator success; binding or
/// explicitly dropping that raw report bypasses the `must_use` lint.
/// Debug and Display are redacted: retained task and cleanup errors are reachable
/// only through the public fields, never through formatting.
///
/// This struct gains fields as the foundation grows and is constructed only by
/// the coordinator; match it with `..` rather than exhaustively. Only an
/// immutable [`super::SharedShutdownReport`] published by an owned coordinator
/// can mint [`super::ShutdownSuccess`] or [`super::ShutdownOutcome`] witnesses.
///
/// Migration: `ShutdownReport` is now `#[non_exhaustive]`; replace exhaustive
/// struct patterns with `ShutdownReport { cause, .. }`, and obtain test reports
/// by driving a [`super::Supervisor`] (`run_until` or `shutdown_report`) rather
/// than constructing a `ShutdownReport` literal.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::lifecycle::Supervisor;
/// async fn ignored(supervisor: Supervisor) {
///     supervisor.run_until(async {}).await;
/// }
/// ```
///
/// ```compile_fail,E0639
/// use batter_core::{cleanup::CleanupReport, lifecycle::{ShutdownCause, ShutdownReport}};
/// fn forge(cleanup: CleanupReport) -> ShutdownReport {
///     ShutdownReport {
///         cause: ShutdownCause::Requested,
///         tasks: Vec::new(),
///         managed: Vec::new(),
///         periodic: Vec::new(),
///         completed_process_tasks: 0,
///         forced_cancellation: false,
///         abort_requested: Vec::new(),
///         unjoined: Vec::new(),
///         cleanup,
///     }
/// }
/// ```
///
/// ```compile_fail,E0599
/// use batter_core::lifecycle::{ShutdownOutcome, ShutdownReport};
/// fn witness_from_mutable(report: ShutdownReport) -> ShutdownOutcome {
///     report.into_outcome()
/// }
/// ```
#[non_exhaustive]
#[must_use = "inspect the report for failures and incomplete cleanup"]
pub struct ShutdownReport {
    /// Trigger selected by the coordinator; inspect task/cleanup outcomes for all failures.
    pub cause: ShutdownCause,
    /// Directly joined tasks, in observation order.
    pub tasks: Vec<TaskRecord>,
    /// Native initialization and descendant settlement retained independently of
    /// direct wrapper joins. Pending settlement prevents dependency cleanup.
    pub managed: Vec<ManagedRecord>,
    /// Bounded periodic-maintenance history, retained independently of each
    /// runner. Recoverable run failures recorded here do not by themselves make
    /// this report unsuccessful; a terminal run failure appears in `tasks`.
    pub periodic: Vec<PeriodicRecord>,
    /// Successful finite tasks are counted instead of retained individually.
    pub completed_process_tasks: u64,
    /// Whether directly registered tasks, or queued or active finite work,
    /// remained after the drain phase.
    pub forced_cancellation: bool,
    /// Tasks for which abort was requested, sorted for stable reporting.
    pub abort_requested: Vec<&'static str>,
    /// Direct tasks whose completion could not be observed, sorted by name.
    pub unjoined: Vec<&'static str>,
    /// Finalizer outcomes, including explicitly skipped hooks.
    pub cleanup: CleanupReport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReportClassification {
    Clean,
    CleanedUpAfterEarlierInterruptions(NonZeroU64),
    CleanupSkippedAfterEarlierInterruptions(NonZeroU64),
    Failed,
}

enum EarlierInterruptions {
    None,
    Permit(NonZeroU64),
    Skip(NonZeroU64),
}

impl EarlierInterruptions {
    fn merge(self, next: Self) -> Self {
        match (self, next) {
            (Self::None, other) | (other, Self::None) => other,
            (Self::Permit(a), Self::Permit(b)) => Self::Permit(a.saturating_add(b.get())),
            (Self::Skip(a), Self::Permit(b) | Self::Skip(b)) | (Self::Permit(a), Self::Skip(b)) => {
                Self::Skip(a.saturating_add(b.get()))
            }
        }
    }
}

impl ShutdownReport {
    /// Success excludes early exits, returned errors, panics, aborts,
    /// unobserved termination, earlier callback interruptions, and incomplete cleanup.
    pub fn is_success(&self) -> bool {
        matches!(self.classification(), ReportClassification::Clean)
    }

    pub(super) fn classification(&self) -> ReportClassification {
        let Self {
            cause,
            tasks,
            managed,
            periodic: _,
            completed_process_tasks: _,
            forced_cancellation,
            abort_requested,
            unjoined,
            cleanup,
        } = self;
        if *cause == ShutdownCause::EmptySupervisor
            || !tasks
                .iter()
                .all(|task| task.outcome == TaskOutcome::Stopped)
            || !abort_requested.is_empty()
            || !unjoined.is_empty()
        {
            return ReportClassification::Failed;
        }
        let mut earlier = EarlierInterruptions::None;
        for record in managed {
            let component = match record.outcome.clean_stop_disposition() {
                Some(ManagedDisposition::Clean) => continue,
                Some(ManagedDisposition::CleanupPermittedAfterEarlierInterruptions {
                    count,
                    ..
                }) => EarlierInterruptions::Permit(count),
                Some(ManagedDisposition::CleanupSkippedAfterEarlierInterruptions {
                    count, ..
                }) => EarlierInterruptions::Skip(count),
                Some(
                    ManagedDisposition::FailedWithCleanupPermitted { .. }
                    | ManagedDisposition::Unsettled,
                )
                | None => return ReportClassification::Failed,
            };
            earlier = earlier.merge(component);
        }
        match earlier {
            EarlierInterruptions::None if cleanup.is_success() => ReportClassification::Clean,
            EarlierInterruptions::None => ReportClassification::Failed,
            _ if *cause != ShutdownCause::Requested || *forced_cancellation => {
                ReportClassification::Failed
            }
            EarlierInterruptions::Permit(count) if cleanup.is_success() => {
                ReportClassification::CleanedUpAfterEarlierInterruptions(count)
            }
            EarlierInterruptions::Skip(count)
                if cleanup.records.is_empty()
                    && cleanup
                        .skipped
                        .iter()
                        .all(|hook| hook.reason == SkipReason::UnsafeTaskExit) =>
            {
                ReportClassification::CleanupSkippedAfterEarlierInterruptions(count)
            }
            EarlierInterruptions::Permit(_) | EarlierInterruptions::Skip(_) => {
                ReportClassification::Failed
            }
        }
    }

    /// Only direct tasks. This does NOT prove detached descendants terminated.
    pub fn all_direct_tasks_joined(&self) -> bool {
        self.unjoined.is_empty()
    }
}

impl std::fmt::Debug for ShutdownReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShutdownReport")
            .field("cause", &self.cause)
            .field("tasks", &self.tasks)
            .field("managed", &self.managed)
            .field("periodic", &self.periodic)
            .field("completed_process_tasks", &self.completed_process_tasks)
            .field("forced_cancellation", &self.forced_cancellation)
            .field("abort_requested", &self.abort_requested)
            .field("unjoined", &self.unjoined)
            .field("cleanup", &self.cleanup)
            .finish()
    }
}

impl std::fmt::Display for ShutdownReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let failures = self
            .tasks
            .iter()
            .filter(|t| t.outcome != TaskOutcome::Stopped)
            .count();
        write!(
            f,
            "shutdown {:?}: {failures} task failure(s), {} unjoined, {} unsuccessful managed component(s), {} pending native settlement(s); {}",
            self.cause,
            self.unjoined.len(),
            self.managed
                .iter()
                .filter(|record| !record.outcome.is_success())
                .count(),
            self.managed
                .iter()
                .filter(|record| !record.outcome.finished)
                .count(),
            self.cleanup
        )
    }
}
impl std::error::Error for ShutdownReport {}
