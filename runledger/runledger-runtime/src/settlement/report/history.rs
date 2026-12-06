use super::{
    RuntimeCallbackFailure, RuntimeCallbackHistory, RuntimeShutdownReport, RuntimeTaskRecord,
};
use tokio::time::Instant;

impl RuntimeShutdownReport {
    /// Callback interruptions observed after shutdown began.
    #[must_use]
    pub fn callback_failures(&self) -> &[RuntimeCallbackFailure] {
        &self.descendants.callback_failures
    }

    /// Proven lower bound on callback interruptions observed before shutdown
    /// began; exact unless [`Self::callback_history`] is
    /// [`RuntimeCallbackHistory::UncertainBoundary`] or unsampled events
    /// could fall on either side of an enclosing stop.
    #[must_use]
    pub fn prior_callback_interruptions(&self) -> u64 {
        self.descendants.history.min_prior_count()
    }

    /// Monotonic timestamp of the most recent prior callback or best-effort
    /// descendant-abort interruption, when [`Self::callback_history`] is
    /// [`RuntimeCallbackHistory::Exact`].
    ///
    /// Returns `None` when no historical interruption occurred or when ring
    /// eviction spanned an enclosing stop boundary so the latest pre-stop
    /// timestamp is unrecoverable. Unsampled pre-request interruptions also
    /// prevent publishing an exact latest timestamp.
    #[must_use]
    pub fn latest_prior_callback_interruption_at(&self) -> Option<Instant> {
        self.descendants.history.exact_latest_prior_at()
    }

    /// Exhaustive pre-forwarding callback and best-effort-abort history
    /// accounting, including exact counts or inclusive bounds when ring eviction
    /// spanned an enclosing stop timestamp or clock sampling failed.
    ///
    /// ```no_run
    /// use runledger_runtime::{RuntimeCallbackHistory, RuntimeShutdownReport};
    ///
    /// fn exact_prior_count(report: &RuntimeShutdownReport) -> Option<u64> {
    ///     match report.callback_history() {
    ///         RuntimeCallbackHistory::None { .. } => Some(0),
    ///         RuntimeCallbackHistory::Exact { prior_count, .. } => Some(prior_count.get()),
    ///         RuntimeCallbackHistory::UncertainBoundary { .. } => None,
    ///         RuntimeCallbackHistory::Unsampled { min_prior_count, max_prior_count, .. } =>
    ///             (min_prior_count == max_prior_count).then_some(min_prior_count),
    ///     }
    /// }
    /// ```
    #[must_use]
    pub fn callback_history(&self) -> RuntimeCallbackHistory {
        self.descendants.history
    }

    /// Total UTF-8 bytes omitted from panic messages retained in
    /// [`Self::unsampled_callback_failures`] or promoted into
    /// [`Self::callback_failures`] from the bounded pre-forwarding ring.
    ///
    /// ```no_run
    /// # fn had_truncated_panic_bytes(report: &runledger_runtime::RuntimeShutdownReport) -> bool {
    /// report.truncated_callback_panic_bytes() > 0
    /// # }
    /// ```
    #[must_use]
    pub fn truncated_callback_panic_bytes(&self) -> u64 {
        self.descendants.truncated_callback_panic_bytes
    }

    /// Recent callback failures recorded before the native request without
    /// a timestamp. These share the 64-entry pre-stop callback ring and its
    /// per-message byte limit. See [`Self::callback_history`] for total counts.
    pub fn unsampled_callback_failures(&self) -> &[RuntimeCallbackFailure] {
        &self.descendants.unsampled_callbacks
    }

    /// Recent interrupted best-effort joins without a timestamp, retained in
    /// the same 64-entry pre-stop abort ring as timestamped joins.
    pub fn unsampled_aborts(&self) -> &[RuntimeTaskRecord] {
        &self.descendants.unsampled_aborts
    }
}
