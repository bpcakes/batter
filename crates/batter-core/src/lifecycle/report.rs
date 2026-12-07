use super::{ManagedRecord, ShutdownCause, TaskOutcome, TaskRecord};
use crate::{cleanup::CleanupReport, periodic::PeriodicRecord};

/// Process shutdown report retaining teardown failures and unreaped work. `Debug` and
/// `Display` are redacted; inspect public fields directly and match with `..`.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::lifecycle::Supervisor;
/// async fn ignored(supervisor: Supervisor) {
///     supervisor.run_until(async {}).await;
/// }
/// ```
#[must_use = "inspect the report for failures and incomplete cleanup"]
pub struct ShutdownReport {
    /// Trigger selected by the coordinator; inspect task/cleanup outcomes for all failures.
    pub cause: ShutdownCause,
    /// Directly joined tasks, in observation order.
    pub tasks: Vec<TaskRecord>,
    /// Native initialization and descendant settlement retained independently of
    /// direct wrapper joins. Pending settlement prevents dependency cleanup.
    pub managed: Vec<ManagedRecord>,
    /// Bounded periodic-maintenance history; recoverable run failures here do not by
    /// themselves fail the report (terminal failures appear in `tasks`).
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

impl ShutdownReport {
    /// Success excludes early exits, returned errors, panics, aborts,
    /// unobserved termination, and incomplete cleanup.
    pub fn is_success(&self) -> bool {
        self.cause != ShutdownCause::EmptySupervisor
            && self
                .tasks
                .iter()
                .all(|task| task.outcome == TaskOutcome::Stopped)
            && self.abort_requested.is_empty()
            && self
                .managed
                .iter()
                .all(|record| record.outcome.is_success())
            && self.unjoined.is_empty()
            && self.cleanup.is_success()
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
