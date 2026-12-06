//! The process stop clock as a shutdown signal reads it: the abort deadline,
//! its moves, and when forced cancellation began.

use super::{
    super::state::{ClockSample, DeadlineEpoch, DriverClock, Shared},
    ShutdownSignal,
};
use std::{fmt, sync::Arc, time::Duration};

/// Observed supervisor abort deadline bound to its originating coordinator,
/// active Tokio clock domain, and clock-domain epoch.
///
/// Returned by [`ShutdownSignal::abort_deadline`] and
/// [`super::RunningComponent::abort_deadline`]. Wait for tightening or
/// launch-time clock rebinding with [`Self::changed`], validate clock-domain
/// compatibility before scheduling local timers with
/// [`Self::instant_on_current_clock`], or query the owner-clock remaining
/// interval with [`Self::remaining`].
///
/// Because every observation retains its originating supervisor and clock
/// domain, callers cannot compare one supervisor's deadline against another or
/// silently schedule a rebound instant on the wrong runtime's clock.
///
/// Migration: `ShutdownSignal::abort_deadline` and
/// `RunningComponent::abort_deadline` now return `Option<AbortDeadline>`
/// instead of `Option<tokio::time::Instant>`, and `ShutdownSignal::abort_deadline_before`
/// was replaced by [`AbortDeadline::changed`]. Call
/// [`Self::instant_on_current_clock`] to obtain a clock-validated
/// `tokio::time::Instant` or [`Self::remaining`] for cross-clock duration checks.
///
/// ```compile_fail,E0451
/// fn forge(instant: tokio::time::Instant) -> batter_core::lifecycle::AbortDeadline {
///     batter_core::lifecycle::AbortDeadline {
///         shared: unreachable!(),
///         clock: unreachable!(),
///         instant,
///         epoch: unreachable!(),
///     }
/// }
/// ```
///
/// ```compile_fail,E0369
/// fn compare(
///     a: batter_core::lifecycle::AbortDeadline,
///     b: batter_core::lifecycle::AbortDeadline,
/// ) -> bool {
///     a < b
/// }
/// ```
///
/// ```compile_fail,E0599
/// fn raw_instant(deadline: batter_core::lifecycle::AbortDeadline) -> tokio::time::Instant {
///     deadline.instant()
/// }
/// ```
#[derive(Clone)]
pub struct AbortDeadline {
    shared: Arc<Shared>,
    clock: DriverClock,
    instant: tokio::time::Instant,
    epoch: DeadlineEpoch,
}

impl AbortDeadline {
    pub(in crate::lifecycle) fn new(
        shared: Arc<Shared>,
        clock: DriverClock,
        instant: tokio::time::Instant,
        epoch: DeadlineEpoch,
    ) -> Self {
        Self {
            shared,
            clock,
            instant,
            epoch,
        }
    }

    pub(in crate::lifecycle) const fn epoch(&self) -> DeadlineEpoch {
        self.epoch
    }

    pub(in crate::lifecycle) const fn raw_instant(&self) -> tokio::time::Instant {
        self.instant
    }

    pub(in crate::lifecycle) fn belongs_to(&self, shared: &Arc<Shared>) -> bool {
        Arc::ptr_eq(&self.shared, shared)
    }

    /// Return the abort instant only if this observation's clock epoch is still
    /// active on the originating supervisor and the current thread/runtime
    /// shares this observation's Tokio clock domain (the same current-thread
    /// runtime, or any multithread/system clock).
    ///
    /// Returns `None` if launch-time clock rebinding superseded this prelaunch
    /// observation (refresh via [`Self::changed`] or
    /// [`ShutdownSignal::abort_deadline`]) or if the current thread/runtime
    /// uses an incompatible clock domain, so a caller cannot accidentally pass
    /// a stale or foreign instant into `tokio::time::sleep_until`.
    #[must_use]
    pub fn instant_on_current_clock(&self) -> Option<tokio::time::Instant> {
        let compatible = self.clock.shares_domain(&DriverClock::capture());
        (compatible && self.is_current()).then_some(self.instant)
    }

    /// Remaining duration until this abort deadline, sampled on the clock
    /// domain that owns it.
    ///
    /// Returns `Some(Duration::ZERO)` once the deadline has passed on its
    /// owning clock, or `None` if launch-time clock rebinding superseded this
    /// observation (refresh via [`Self::changed`] or
    /// [`ShutdownSignal::abort_deadline`]) or the owning clock could not be
    /// sampled.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        // Sampling a foreign runtime waits for a helper thread, and launch can
        // rebind the clock meanwhile. Validate afterwards so the sample was
        // taken while this observation was still current.
        let ClockSample::Current(now) = self.clock.sample() else {
            return None;
        };
        self.is_current()
            .then(|| self.instant.saturating_duration_since(now))
    }

    /// The epoch moves at most once, from initial to rebound at launch, so an
    /// epoch still current now was current for everything read before.
    fn is_current(&self) -> bool {
        self.shared.is_current_deadline_epoch(self.epoch)
    }

    /// Whether this observation was translated onto the owning driver's clock
    /// after a prelaunch drain on a different Tokio clock domain.
    #[must_use]
    pub const fn was_rebound(&self) -> bool {
        matches!(self.epoch, DeadlineEpoch::Rebound)
    }

    /// Wait until the originating supervisor's abort deadline either moves
    /// earlier on the same clock domain or rebinds onto the owning driver's
    /// clock domain, and return the updated [`AbortDeadline`].
    ///
    /// On a fixed clock the deadline moves only earlier, when a component
    /// reveals a stop time before the recorded one, such as a native runtime
    /// that had already begun stopping. If `self` was observed before launch
    /// and the supervisor launches on a different Tokio clock domain, this
    /// resolves immediately with the rebound observation regardless of the
    /// numeric offset between the two clocks. Resolves at once if the
    /// supervisor's current observation already differs in clock domain or
    /// precedes `self` on the same domain. Read-only: waiting changes nothing.
    ///
    /// Migration: replaces `ShutdownSignal::abort_deadline_before` and
    /// `ShutdownSignal::abort_deadline_changed`; call `abort.changed().await`
    /// directly on the observation returned by [`ShutdownSignal::abort_deadline`].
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
    /// assert!(tokio::time::timeout(second / 100, abort.changed()).await.is_err());
    /// # Ok(()) }
    /// ```
    ///
    /// ```compile_fail,E0599
    /// async fn old_api(signal: batter_core::lifecycle::ShutdownSignal, known: tokio::time::Instant) {
    ///     let _ = signal.abort_deadline_before(known).await;
    /// }
    /// ```
    pub async fn changed(&self) -> Self {
        self.shared.abort_deadline_changed(self).await
    }
}

impl PartialEq for AbortDeadline {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
            && self.epoch == other.epoch
            && self.instant == other.instant
    }
}

impl Eq for AbortDeadline {}

impl fmt::Debug for AbortDeadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AbortDeadline")
            .field("instant", &self.instant)
            .field("rebound", &self.was_rebound())
            .finish()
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
    /// launch). Call [`AbortDeadline::changed`] to wake on either tightening
    /// or clock rebinding, [`AbortDeadline::instant_on_current_clock`] to
    /// validate clock compatibility before scheduling local timers, and
    /// [`AbortDeadline::remaining`] to measure remaining time on the owning
    /// clock; scheduling delay can still pass the deadline unnoticed, and an
    /// abandoned driver cancels without phases.
    ///
    /// Migration: returns `Option<AbortDeadline>` instead of
    /// `Option<tokio::time::Instant>`; read
    /// [`AbortDeadline::instant_on_current_clock`] or
    /// [`AbortDeadline::remaining`].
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
    /// assert!(abort.instant_on_current_clock().expect("same clock") >= before + 2 * second);
    /// assert!(!abort.was_rebound());
    /// assert!(ShutdownHandle::new_unapproved().signal().abort_deadline().is_none());
    /// # Ok(()) }
    /// ```
    pub fn abort_deadline(&self) -> Option<AbortDeadline> {
        self.shared.abort_deadline()
    }

    /// When forced cooperative cancellation was first requested: when the
    /// owning supervisor's drain phase ended, or when an emergency stop, such
    /// as an abandoned driver's, requested it. The drain phase ends when its
    /// allowance runs out if a direct task outlasts it, and earlier once every
    /// direct task has finished.
    ///
    /// Returns `None` before forced cancellation or when the exact
    /// cancellation instant could not be sampled on the owning driver clock
    /// (for example, an uncertain lower-bound fallback on a foreign runtime or
    /// a translated prelaunch forced stop). Even with an exact sample, this
    /// method returns `None` if the caller uses a different clock domain.
    /// For a current-thread Tokio driver, the caller must be on that same
    /// runtime. Multithread Tokio runtimes and threads outside Tokio share
    /// the system clock. Use [`Self::is_cancelled`] to check cancellation
    /// from any thread.
    ///
    /// The supervisor's driver records the instant as it requests the
    /// cancellation, before anyone can observe it, so work that shares the
    /// cancel allowance with the operations cancelled then, such as closing
    /// connections halfway to [`Self::abort_deadline`], measures from here
    /// rather than from its own, possibly later, observation of
    /// [`Self::cancelled`]. The driver's own scheduling delay can still make
    /// the instant later than the drain allowance. Read-only, like the deadline.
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
    /// let abort = signal
    ///     .abort_deadline()
    ///     .expect("drain was requested")
    ///     .instant_on_current_clock()
    ///     .expect("same clock");
    /// let _report = process.wait().await.expect("the report is published");
    /// let forced = signal.forced_cancellation_at().expect("the drain phase ended");
    /// // The worker outlasted drain, so cancellation began no earlier than the
    /// // drain allowance after the stop; a busy runtime can only delay it.
    /// assert!(forced + allowance >= abort);
    /// std::thread::spawn(move || {
    ///     assert!(signal.is_cancelled());
    ///     assert!(signal.forced_cancellation_at().is_none());
    /// }).join().expect("observer thread finished");
    /// # Ok(()) }
    /// ```
    pub fn forced_cancellation_at(&self) -> Option<tokio::time::Instant> {
        self.shared.cancelled_at_on_current_clock()
    }
}
