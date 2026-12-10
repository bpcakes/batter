use super::{
    super::state::{ClockSample, DeadlineEpoch, DriverClock, Shared},
    ShutdownSignal,
};
use std::{fmt, sync::Arc, time::Duration};

/// Observed supervisor abort deadline bound to its coordinator, clock domain, and epoch.
///
/// Migration: `abort_deadline` returns `Option<AbortDeadline>` instead of `Option<Instant>`,
/// and [`Self::changed`] replaces `abort_deadline_before`.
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

    /// Return the abort instant if this epoch is still current and the current
    /// thread/runtime shares this observation's Tokio clock domain.
    #[must_use]
    pub fn instant_on_current_clock(&self) -> Option<tokio::time::Instant> {
        let compatible = self.clock.shares_domain(&DriverClock::capture());
        (compatible && self.is_current()).then_some(self.instant)
    }

    /// Remaining duration until this abort deadline on its owning clock, or `None`
    /// if superseded by launch-time clock rebinding or unsampleable.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        // Validate epoch after foreign-thread sampling so the sample preceded any launch rebind.
        let ClockSample::Current(now) = self.clock.sample() else {
            return None;
        };
        self.is_current()
            .then(|| self.instant.saturating_duration_since(now))
    }

    // Epoch moves at most once (Initial -> Rebound at launch).
    fn is_current(&self) -> bool {
        self.shared.is_current_deadline_epoch(self.epoch)
    }

    /// Whether launch-time rebinding translated this prelaunch observation onto the driver clock.
    #[must_use]
    pub const fn was_rebound(&self) -> bool {
        matches!(self.epoch, DeadlineEpoch::Rebound)
    }

    /// Wait until this abort deadline moves earlier or rebinds onto the driver clock.
    ///
    /// Migration: replaces `ShutdownSignal::abort_deadline_before` and `abort_deadline_changed`.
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
    /// Observed abort deadline (stop time plus drain and cancel allowances), or
    /// `None` before drain or on a standalone handle. Read-only; use
    /// [`AbortDeadline::changed`] to watch tightening or launch-time rebinding.
    ///
    /// Migration: returns `Option<AbortDeadline>` instead of `Option<tokio::time::Instant>`.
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

    /// Instant when forced cancellation began, or `None` before cancellation,
    /// without an exact sample, or on an incompatible clock domain. Use
    /// [`Self::is_cancelled`] for clock-independent checks.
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
