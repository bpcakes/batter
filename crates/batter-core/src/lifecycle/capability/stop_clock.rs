use super::ShutdownSignal;

impl ShutdownSignal {
    /// Deadline when the supervisor requests abort of unfinished direct tasks, or `None` before
    /// drain or on a standalone handle. May move earlier; watch [`Self::abort_deadline_before`].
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
    /// assert!(abort >= before + 2 * second);
    /// assert!(ShutdownHandle::new_unapproved().signal().abort_deadline().is_none());
    /// # Ok(()) }
    /// ```
    pub fn abort_deadline(&self) -> Option<tokio::time::Instant> {
        self.shared.abort_deadline()
    }

    /// Wait until [`Self::abort_deadline`] moves earlier than `known` and return the new instant.
    /// Never resolves on a standalone handle; read-only.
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
    /// // Nothing revealed an earlier stop, so the deadline has not moved.
    /// let moved = signal.abort_deadline_before(abort);
    /// assert!(tokio::time::timeout(second / 100, moved).await.is_err());
    /// // A caller holding a later instant learns the current one at once.
    /// assert_eq!(signal.abort_deadline_before(abort + second).await, abort);
    /// # Ok(()) }
    /// ```
    pub async fn abort_deadline_before(&self, known: tokio::time::Instant) -> tokio::time::Instant {
        self.shared.abort_before(known).await
    }

    /// Timestamp when forced cooperative cancellation was first requested, or `None` before then.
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
    /// let abort = signal.abort_deadline().expect("drain was requested");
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
