//! The process stop clock as a shutdown signal reads it: the abort deadline,
//! its moves, and when forced cancellation began.

use super::{super::state::DeadlineEpoch, ShutdownSignal};

/// Observed supervisor abort deadline paired with its clock-domain epoch.
///
/// Returned by [`ShutdownSignal::abort_deadline`] and
/// [`super::RunningComponent::abort_deadline`], and passed back to
/// [`ShutdownSignal::abort_deadline_changed`] so a launch-time clock rebind
/// wakes waiters without comparing instants across unrelated Tokio clocks.
/// Call [`Self::instant`] to schedule timers on the active clock.
///
/// Migration: `ShutdownSignal::abort_deadline` and
/// `RunningComponent::abort_deadline` now return `Option<AbortDeadline>`
/// instead of `Option<tokio::time::Instant>`; call [`Self::instant`] for the
/// timestamp and pass the `AbortDeadline` witness to
/// [`ShutdownSignal::abort_deadline_changed`].
///
/// ```compile_fail,E0451
/// fn forge(instant: tokio::time::Instant) -> batter_core::lifecycle::AbortDeadline {
///     batter_core::lifecycle::AbortDeadline { instant, epoch: unreachable!() }
/// }
/// ```
///
/// ```compile_fail,E0369
/// fn compare(a: batter_core::lifecycle::AbortDeadline, b: batter_core::lifecycle::AbortDeadline) -> bool {
///     a < b
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbortDeadline {
    instant: tokio::time::Instant,
    epoch: DeadlineEpoch,
}

impl AbortDeadline {
    pub(crate) const fn new(instant: tokio::time::Instant, epoch: DeadlineEpoch) -> Self {
        Self { instant, epoch }
    }

    pub(crate) const fn epoch(self) -> DeadlineEpoch {
        self.epoch
    }

    /// The abort instant on the clock domain active when this observation was
    /// taken.
    #[must_use]
    pub const fn instant(self) -> tokio::time::Instant {
        self.instant
    }

    /// Whether this observation was translated onto the owning driver's clock
    /// after a prelaunch drain on a different Tokio clock domain.
    #[must_use]
    pub const fn was_rebound(self) -> bool {
        matches!(self.epoch, DeadlineEpoch::Rebound)
    }
}

impl ShutdownSignal {
    /// When the owning supervisor stops waiting for cooperative cancellation
    /// and requests abort of unfinished direct tasks: its recorded stop time
    /// plus its drain and cancel allowances.
    ///
    /// `None` before drain is requested, and always for a standalone handle,
    /// which no supervisor budget governs. A component that owns descendants
    /// can use the remaining interval to end them itself, so that it returns
    /// joined rather than aborted; an abort makes the supervisor skip
    /// dependent cleanup. This is an observation, not a guarantee: on a fixed
    /// clock a tighter stop moves the instant earlier, never later, and launch
    /// on a different Tokio clock transfers the elapsed time onto the driver's
    /// clock domain (with an unmeasurable remaining allowance expiring at
    /// launch). Pass the returned [`AbortDeadline`] to
    /// [`Self::abort_deadline_changed`] to wake on either tightening or clock
    /// rebinding without comparing instants across unrelated clocks; scheduling
    /// delay can still pass the deadline unnoticed, and an abandoned driver
    /// cancels without phases.
    ///
    /// Migration: returns `Option<AbortDeadline>` instead of
    /// `Option<tokio::time::Instant>`; read [`AbortDeadline::instant`] for the
    /// timestamp.
    ///
    /// ```
    /// use batter_core::{cleanup::CleanupBudget,
    ///     lifecycle::{ShutdownBudget, ShutdownHandle, Supervisor}};
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), batter_core::BoxError> {
    /// let second = std::time::Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let supervisor = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
    /// let handle = supervisor.handle();
    /// let signal = handle.signal();
    /// assert!(signal.abort_deadline().is_none());
    /// let before = tokio::time::Instant::now();
    /// handle.request();
    /// let abort = signal.abort_deadline().expect("drain was requested");
    /// assert!(abort.instant() >= before + 2 * second);
    /// assert!(!abort.was_rebound());
    /// assert!(ShutdownHandle::new_unapproved().signal().abort_deadline().is_none());
    /// # Ok(()) }
    /// ```
    pub fn abort_deadline(&self) -> Option<AbortDeadline> {
        self.shared.abort_deadline()
    }

    /// Wait until [`Self::abort_deadline`] either moves earlier on the same
    /// clock domain or rebinds onto the owning driver's clock domain, and
    /// return the updated [`AbortDeadline`].
    ///
    /// On a fixed clock the deadline moves only earlier, when a component
    /// reveals a stop time before the recorded one, such as a native runtime
    /// that had already begun stopping. If `known` was observed before launch
    /// and the supervisor launches on a different Tokio clock domain, this
    /// resolves immediately with the rebound deadline regardless of the numeric
    /// offset between the two clocks. Work scheduled against a deadline waits
    /// on this beside that work and reschedules when it resolves. It resolves
    /// at once if the current observation already differs in clock domain or
    /// precedes `known` on the same domain, and never resolves for a standalone
    /// handle, which no supervisor budget governs. Read-only: waiting changes
    /// nothing.
    ///
    /// Migration: replaces `ShutdownSignal::abort_deadline_before`; pass the
    /// [`AbortDeadline`] returned by [`Self::abort_deadline`] rather than a
    /// bare `tokio::time::Instant`.
    ///
    /// ```
    /// use batter_core::{cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor}};
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), batter_core::BoxError> {
    /// let second = std::time::Duration::from_secs(1);
    /// let cleanup = CleanupBudget::new(second, second, second)?;
    /// let supervisor = Supervisor::new(ShutdownBudget::new(second, second, second, cleanup)?);
    /// let handle = supervisor.handle();
    /// let signal = handle.signal();
    /// handle.request();
    /// let abort = signal.abort_deadline().expect("drain was requested");
    /// // Nothing revealed an earlier stop or rebound the clock, so waiting stays pending.
    /// let moved = signal.abort_deadline_changed(abort);
    /// assert!(tokio::time::timeout(second / 100, moved).await.is_err());
    /// # Ok(()) }
    /// ```
    ///
    /// ```compile_fail,E0599
    /// async fn old_api(signal: batter_core::lifecycle::ShutdownSignal, known: tokio::time::Instant) {
    ///     let _ = signal.abort_deadline_before(known).await;
    /// }
    /// ```
    pub async fn abort_deadline_changed(&self, known: AbortDeadline) -> AbortDeadline {
        self.shared.abort_deadline_changed(known).await
    }

    /// When forced cooperative cancellation was first requested: when the
    /// owning supervisor's drain phase ended, or when an emergency stop, such
    /// as an abandoned driver's, requested it. The drain phase ends when its
    /// allowance runs out if a direct task outlasts it, and earlier once every
    /// direct task has finished.
    ///
    /// `None` until then. The supervisor's driver records the instant as it
    /// requests the cancellation, before anyone can observe it, so work that
    /// shares the cancel allowance with the operations cancelled then, such as
    /// closing connections halfway to [`Self::abort_deadline`], measures from
    /// here rather than from its own, possibly later, observation of
    /// [`Self::cancelled`]. The driver's own scheduling delay can still make
    /// the instant later than the drain allowance. Read-only, like the
    /// deadline.
    ///
    /// ```
    /// use batter_core::{cleanup::CleanupBudget, lifecycle::{ShutdownBudget, Supervisor}};
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), batter_core::BoxError> {
    /// let allowance = std::time::Duration::from_millis(20);
    /// let cleanup = CleanupBudget::new(allowance, allowance, allowance)?;
    /// let budget = ShutdownBudget::new(allowance, allowance, allowance, cleanup)?;
    /// let mut supervisor = Supervisor::new(budget);
    /// let signal = supervisor.handle().signal();
    /// supervisor.register("worker", |startup| async move {
    ///     let running = startup.acknowledge_started();
    ///     // Outlasts drain, so the supervisor forces cancellation.
    ///     running.cancelled().await;
    ///     Ok(running.stopped())
    /// })?;
    /// let (handle, process) = (supervisor.handle(), supervisor.start());
    /// handle.status().wait_ready().await.expect("the worker acknowledged");
    /// assert!(signal.forced_cancellation_at().is_none());
    /// handle.request();
    /// let abort = signal.abort_deadline().expect("drain was requested").instant();
    /// let _report = process.wait().await.expect("the report is published");
    /// let forced = signal.forced_cancellation_at().expect("the drain phase ended");
    /// // The worker outlasted drain, so cancellation began no earlier than the
    /// // drain allowance after the stop; a busy runtime can only delay it.
    /// assert!(forced + allowance >= abort);
    /// # Ok(()) }
    /// ```
    pub fn forced_cancellation_at(&self) -> Option<tokio::time::Instant> {
        self.shared.cancelled_at()
    }
}
