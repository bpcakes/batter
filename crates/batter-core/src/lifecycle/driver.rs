use super::{
    LifecycleStatus, OperationAdmission, ReadinessApproval, ShutdownHandle, ShutdownReport,
    Supervisor,
};
use crate::{completion::wait_published, scoped_dispatch};
use std::{
    future::{Future, pending},
    ops::Deref,
    sync::Arc,
};
use tokio::{sync::watch, task::JoinError};
use tracing::Instrument;

/// Owned driver's raw result, including coordinator `JoinError`; inspect `Ok` reports.
/// Prefer [`RunningSupervisor::wait_checked`] or [`RunningSupervisor::shutdown_checked`].
pub type DriverOutcome = Result<SharedShutdownReport, Arc<JoinError>>;

/// Evidence that [`ShutdownReport::is_success`] passed for local process outcomes.
/// Cannot be constructed directly; created only by checked completion methods.
///
/// ```no_run
/// #![deny(unused_must_use)]
/// use batter_core::lifecycle::{RunningSupervisor, ShutdownFailure};
/// async fn finish(running: &RunningSupervisor) -> Result<(), ShutdownFailure> {
///     running.shutdown_checked().await?;
///     Ok(())
/// }
/// ```
///
/// ```compile_fail,E0451
/// use batter_core::lifecycle::ShutdownSuccess;
/// fn forge() -> ShutdownSuccess {
///     ShutdownSuccess { report: panic!("cannot create success evidence") }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ShutdownSuccess {
    report: SharedShutdownReport,
}

impl ShutdownSuccess {
    /// Borrow the successful report for application-owned summary or policy checks.
    pub fn report(&self) -> &SharedShutdownReport {
        &self.report
    }

    /// Retain the same shared report after consuming the success witness.
    pub fn into_report(self) -> SharedShutdownReport {
        self.report
    }
}

/// Unsuccessful shutdown retaining task and cleanup outcomes. Direct `Debug`/`Display` is
/// redacted, though the error source chain still exposes a coordinator `JoinError` payload.
#[derive(Clone)]
pub enum ShutdownFailure {
    /// The driver completed, but its report contains unsuccessful outcomes.
    Report(SharedShutdownReport),
    /// The coordinator terminated without producing a shutdown report.
    Coordinator(Arc<JoinError>),
}

impl std::fmt::Display for ShutdownFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Report(report) => write!(f, "shutdown failed; {}", **report),
            Self::Coordinator(_) => f.write_str("shutdown coordinator terminated without a report"),
        }
    }
}
impl std::fmt::Debug for ShutdownFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for ShutdownFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Report(report) => Some(&**report),
            Self::Coordinator(error) => Some(&**error),
        }
    }
}

/// Interpret a legacy or explicitly raw driver outcome without discarding failure.
/// Prefer the checked wait or shutdown methods for ordinary applications.
///
/// ```no_run
/// # async fn example(running: batter_core::lifecycle::RunningSupervisor) -> Result<(), batter_core::lifecycle::ShutdownFailure> {
/// batter_core::lifecycle::check_shutdown(running.wait_report().await)
/// # }
/// ```
pub fn check_shutdown(outcome: DriverOutcome) -> Result<(), ShutdownFailure> {
    classify_shutdown(outcome).map(|_| ())
}

fn classify_shutdown(outcome: DriverOutcome) -> Result<ShutdownSuccess, ShutdownFailure> {
    match outcome {
        Ok(report) if report.is_success() => Ok(ShutdownSuccess { report }),
        Ok(report) => Err(ShutdownFailure::Report(report)),
        Err(error) => Err(ShutdownFailure::Coordinator(error)),
    }
}

/// Cheaply cloneable reference to a driver's [`ShutdownReport`] for callers classifying reports
/// directly; prefer checked completion otherwise. `Debug`/`Display` are redacted (names,
/// counts, outcomes only), while public report fields retain raw errors for trusted sinks.
///
/// ```no_run
/// #![deny(unused_must_use)]
/// use batter_core::{BoxError, lifecycle::RunningSupervisor};
/// use std::{io::Write, process::ExitCode};
///
/// // Internal propagation preserves the original failures for a trusted sink.
/// async fn stop(running: RunningSupervisor) -> Result<(), BoxError> {
///     let report = running.shutdown_report().await?;
///     if !report.is_success() {
///         // Retain the complete report for an application-selected error sink.
///         return Err(Box::new(report));
///     }
///     Ok(())
/// }
///
/// #[tokio::main(flavor = "current_thread")]
/// async fn main() -> ExitCode {
///     // Panic output follows the same policy: a location, never a payload.
///     std::panic::set_hook(batter_core::redacting_panic_hook());
///     match run().await {
///         Ok(()) => ExitCode::SUCCESS,
///         Err(_failure) => {
///             // Inspect _failure only through an application-selected trusted sink.
///             // Do not format it here; even Display is not universally sanitized.
///             let _ = writeln!(std::io::stderr().lock(), "service failed");
///             ExitCode::FAILURE
///         }
///     }
/// }
/// # async fn run() -> Result<(), BoxError> { Ok(()) }
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::lifecycle::RunningSupervisor;
/// async fn ignored(running: RunningSupervisor) {
///     running.wait_report().await.unwrap();
/// }
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::{BoxError, lifecycle::RunningSupervisor};
/// async fn ignored(running: RunningSupervisor) -> Result<(), BoxError> {
///     running.wait_report().await?;
///     Ok(())
/// }
/// ```
#[derive(Debug, Clone)]
#[must_use = "inspect the report for failures and incomplete cleanup"]
pub struct SharedShutdownReport(Arc<ShutdownReport>);

impl Deref for SharedShutdownReport {
    type Target = ShutdownReport;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::fmt::Display for SharedShutdownReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("owned shutdown report")
    }
}

impl std::error::Error for SharedShutdownReport {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// Cloneable completion observer that does not retain process ownership or stop the driver on
/// drop. Obtain via [`RunningSupervisor::observer`] or [`UnapprovedSupervisor::observer`].
#[derive(Clone)]
pub struct SupervisorObserver {
    completion: watch::Receiver<Option<DriverOutcome>>,
}

impl SupervisorObserver {
    /// Await checked completion without stopping the process. Panics if the completion monitor is
    /// dropped before publishing; see [`Self::wait_report`].
    pub async fn wait_checked(&self) -> Result<ShutdownSuccess, ShutdownFailure> {
        classify_shutdown(self.wait_report().await)
    }

    /// Await the raw driver outcome while the owning Tokio runtime remains alive.
    /// Panics if the completion monitor drops before publishing (e.g., on runtime shutdown).
    pub async fn wait_report(&self) -> DriverOutcome {
        wait_published(self.completion.clone())
            .await
            .expect("owned driver retains completion sender")
    }

    /// Legacy alias for [`Self::wait_report`]; prefer [`Self::wait_checked`].
    /// Panics if the completion monitor drops before publishing on the owning runtime.
    pub async fn wait(&self) -> DriverOutcome {
        self.wait_report().await
    }
}

/// Started process awaiting its single readiness decision via [`Self::approve_readiness`],
/// which returns [`RunningSupervisor`]. Dropping this value requests shutdown.
///
/// ```no_run
/// use batter_core::{
///     cleanup::CleanupBudget,
///     lifecycle::{ShutdownBudget, Supervisor, UnapprovedSupervisor},
/// };
/// use std::time::Duration;
///
/// # async fn example() -> Result<(), batter_core::BoxError> {
/// let second = Duration::from_secs(1);
/// let cleanup = CleanupBudget::new(second, second, second)?;
/// let mut supervisor = Supervisor::new(ShutdownBudget::new(
///     second, second, second, cleanup,
/// )?);
/// supervisor.register("worker", |startup| async move {
///     let running = startup.acknowledge_started();
///     running.draining().await;
///     Ok(running.stopped())
/// })?;
/// let pending: UnapprovedSupervisor = supervisor.start_unapproved()?;
/// let running = pending.approve_readiness();
/// running.shutdown_checked().await?;
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0599
/// use batter_core::lifecycle::UnapprovedSupervisor;
/// fn cannot_clone(pending: UnapprovedSupervisor) {
///     let duplicate = pending.clone();
/// }
/// ```
///
/// ```compile_fail,E0382
/// use batter_core::lifecycle::UnapprovedSupervisor;
/// fn cannot_approve_twice(pending: UnapprovedSupervisor) {
///     let running = pending.approve_readiness();
///     let again = pending.approve_readiness();
/// }
/// ```
#[must_use = "retain the process owner and decide whether to approve readiness"]
pub struct UnapprovedSupervisor {
    running: RunningSupervisor,
    approval: ReadinessApproval,
}

impl UnapprovedSupervisor {
    /// Approve application readiness and transition to `RunningSupervisor`.
    /// Does not bypass pending component startup, and a concurrent drain remains irreversible.
    pub fn approve_readiness(self) -> RunningSupervisor {
        let Self { running, approval } = self;
        approval.approve();
        running
    }

    /// Clone root shutdown control without exposing readiness approval.
    pub fn handle(&self) -> ShutdownHandle {
        self.running.handle()
    }

    /// Clone read-only readiness and lifecycle status.
    pub fn status(&self) -> LifecycleStatus {
        self.running.status()
    }

    /// Clone readiness-gated admission. It rejects while approval is pending.
    pub fn operation_admission(&self) -> OperationAdmission {
        self.running.operation_admission()
    }

    /// Observe completion without retaining process ownership.
    pub fn observer(&self) -> SupervisorObserver {
        self.running.observer()
    }

    /// Await checked completion without approving readiness or requesting shutdown.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn wait_checked(&self) -> Result<ShutdownSuccess, ShutdownFailure> {
        self.running.wait_checked().await
    }

    /// Request shutdown and await checked completion without approving readiness.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn shutdown_checked(&self) -> Result<ShutdownSuccess, ShutdownFailure> {
        self.running.shutdown_checked().await
    }

    /// Await the raw report without approving readiness or requesting shutdown.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn wait_report(&self) -> DriverOutcome {
        self.running.wait_report().await
    }

    /// Request shutdown and await the raw report without approving readiness.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn shutdown_report(&self) -> DriverOutcome {
        self.running.shutdown_report().await
    }

    /// Legacy raw completion spelling; prefer [`Self::wait_checked`].
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn wait(&self) -> DriverOutcome {
        self.wait_report().await
    }

    /// Legacy raw completion spelling; prefer [`Self::shutdown_checked`].
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn shutdown(&self) -> DriverOutcome {
        self.shutdown_report().await
    }
}

/// Shared ownership of a started, readiness-approved process driver.
/// Dropping the last clone requests graceful shutdown while the coordinator runs cleanup.
///
/// ```compile_fail,E0599
/// use batter_core::lifecycle::RunningSupervisor;
/// fn cannot_approve_again(running: RunningSupervisor) {
///     running.approve_readiness();
/// }
/// ```
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::lifecycle::Supervisor;
/// fn discarded(supervisor: Supervisor) {
///     supervisor.start();
/// }
/// ```
#[derive(Clone)]
#[must_use = "retain the running owner; dropping the last owner requests shutdown"]
pub struct RunningSupervisor {
    owner: Arc<DriverOwner>,
    observer: SupervisorObserver,
}

struct DriverOwner {
    handle: ShutdownHandle,
}

impl Drop for DriverOwner {
    fn drop(&mut self) {
        self.handle.request();
    }
}

impl RunningSupervisor {
    /// Clone root shutdown control without prolonging ownership of the driver.
    pub fn handle(&self) -> ShutdownHandle {
        self.owner.handle.clone()
    }

    /// Clone read-only readiness and lifecycle status without retaining control.
    pub fn status(&self) -> LifecycleStatus {
        self.owner.handle.status()
    }

    /// Clone readiness-gated admission for transient operation contexts.
    pub fn operation_admission(&self) -> OperationAdmission {
        self.owner.handle.operation_admission()
    }

    /// Return a `SupervisorObserver` that tracks completion without retaining ownership.
    /// Available immediately after `start`.
    pub fn observer(&self) -> SupervisorObserver {
        self.observer.clone()
    }

    /// Await checked completion without requesting shutdown or transferring ownership.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn wait_checked(&self) -> Result<ShutdownSuccess, ShutdownFailure> {
        self.observer.wait_checked().await
    }

    /// Request shutdown and await checked completion; dropping this future keeps cleanup running.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn shutdown_checked(&self) -> Result<ShutdownSuccess, ShutdownFailure> {
        self.owner.handle.request();
        self.wait_checked().await
    }

    /// Await the raw report without transferring ownership or requesting shutdown.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn wait_report(&self) -> DriverOutcome {
        self.observer.wait_report().await
    }

    /// Request shutdown and await its raw report.
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait_report`].
    pub async fn shutdown_report(&self) -> DriverOutcome {
        self.owner.handle.request();
        self.wait_report().await
    }

    /// Legacy raw completion spelling; prefer [`Self::wait_checked`].
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait`].
    pub async fn wait(&self) -> DriverOutcome {
        self.wait_report().await
    }

    /// Legacy raw completion spelling; prefer [`Self::shutdown_checked`].
    /// Panics if the monitor drops before publication; see [`SupervisorObserver::wait`].
    pub async fn shutdown(&self) -> DriverOutcome {
        self.shutdown_report().await
    }
}

/// Returned by [`Supervisor::start_unapproved`] when no components or process capacity are
/// registered, so the supervisor would immediately stop before readiness could be approved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmptySupervisorError;

impl std::fmt::Display for EmptySupervisorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "cannot start an unapproved supervisor with no registered components or process capacity; \
             register a component or use ShutdownHandle::new_with_readiness_approval",
        )
    }
}

impl std::error::Error for EmptySupervisorError {}

impl Supervisor {
    /// Spawn and start the supervisor driver on the current Tokio runtime with readiness approved.
    /// Use [`Self::start_unapproved`] when readiness approval is deferred to a later check.
    pub fn start(self) -> RunningSupervisor {
        let handle = self.handle();
        let (approval, driver) = self.into_unapproved_driver(pending());
        // Ordinary start approves before the coordinator can poll. Otherwise a
        // fast component can acknowledge initialization and still observe the
        // application as unapproved on another runtime worker.
        approval.approve();
        spawn_owned_driver(handle, driver)
    }

    /// Start the supervisor driver on the current Tokio runtime with readiness still pending.
    /// Call [`UnapprovedSupervisor::approve_readiness`] once ready; dropping requests shutdown.
    ///
    /// # Errors
    /// Returns [`EmptySupervisorError`] if no components or process capacity are registered,
    /// because an empty supervisor stops immediately and could never become ready.
    pub fn start_unapproved(self) -> Result<UnapprovedSupervisor, EmptySupervisorError> {
        if self.is_empty() {
            return Err(EmptySupervisorError);
        }
        Ok(self.start_unapproved_unchecked())
    }

    pub(crate) fn start_unapproved_unchecked(self) -> UnapprovedSupervisor {
        let handle = self.handle();
        let (approval, driver) = self.into_unapproved_driver(pending());
        UnapprovedSupervisor {
            running: spawn_owned_driver(handle, driver),
            approval,
        }
    }
}

fn spawn_owned_driver<F>(handle: ShutdownHandle, driver: F) -> RunningSupervisor
where
    F: Future<Output = ShutdownReport> + Send + 'static,
{
    let (sender, completion) = watch::channel(None);
    let observer = SupervisorObserver { completion };
    let coordinator = tokio::spawn(scoped_dispatch::scope(driver.in_current_span()));
    let monitor = async move {
        let outcome = coordinator
            .await
            .map(|report| SharedShutdownReport(Arc::new(report)))
            .map_err(Arc::new);
        let failed = outcome.is_err();
        // Publish before diagnostics: an application subscriber that panics
        // cannot prevent observers from receiving the coordinator failure.
        sender.send_replace(Some(outcome));
        if failed {
            tracing::error!(target: "batter", "owned process coordinator terminated without a shutdown report");
        }
    };
    drop(tokio::spawn(scoped_dispatch::scope(
        monitor.in_current_span(),
    )));
    RunningSupervisor {
        owner: Arc::new(DriverOwner { handle }),
        observer,
    }
}
