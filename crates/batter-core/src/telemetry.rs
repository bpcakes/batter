//! Execution outcome spans on `tracing` without global subscriber installation.
//! Never records errors, bodies, identities, URLs, or panic payloads; pass constant
//! operation names only.

use std::future::Future;
use tokio::time::Instant;
use tracing::Span;

macro_rules! closed_domain {
    (
        $(#[$attr:meta])*
        $vis:vis $values:ident, fn $label:ident $(<$generic:ident>)? ($value:ident: $input:ty) {
            $($pattern:pat => $text:literal,)+
        }
    ) => {
        $(#[$attr])*
        $vis const $values: &[&str] = &[$($text),+];

        pub(crate) const fn $label $(<$generic>)? ($value: $input) -> &'static str {
            match $value {
                $($pattern => $text,)+
            }
        }
    };
}

#[cfg(feature = "metrics")]
pub mod metrics;
pub(crate) mod record;

/// Bind the current `tracing` subscriber to `future` for both polling and destruction.
/// Captures the subscriber at call time (even if unpolled) without entering any span or
/// allocating; wrap outside [`tracing::Instrument::instrument`] to cover span drops.
///
/// ```
/// use batter_core::telemetry::with_current_dispatch;
/// use tracing::Instrument;
///
/// # async fn example() {
/// let mut value = String::from("borrowed");
/// let result = with_current_dispatch(
///     async {
///         value.push_str(" value");
///         tracing::info!("adapter work finished");
///         value.as_str()
///     }
///     .instrument(tracing::info_span!("adapter.work")),
/// )
/// .await;
/// assert_eq!(result, "borrowed value");
/// # }
/// ```
pub fn with_current_dispatch<F: Future>(future: F) -> impl Future<Output = F::Output> {
    crate::scoped_dispatch::scope(future)
}

/// Boundary outcome, independent of application error types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The operation returned success.
    Succeeded,
    /// The operation returned an application error.
    Failed,
    /// Cooperative cancellation won the boundary race.
    Cancelled,
    /// The deadline won the boundary race.
    DeadlineExceeded,
    /// The enclosing future was dropped before producing a result.
    Dropped,
}

closed_domain! {
    #[cfg_attr(
        not(feature = "metrics"),
        expect(dead_code, reason = "only metric recording reads outcome labels")
    )]
    pub(crate) OUTCOME_LABELS, fn outcome_label(value: Outcome) {
        Outcome::Succeeded => "succeeded",
        Outcome::Failed => "failed",
        Outcome::Cancelled => "cancelled",
        Outcome::DeadlineExceeded => "deadline_exceeded",
        Outcome::Dropped => "dropped",
    }
}

impl Outcome {
    /// Stable, low-cardinality spelling for telemetry adapters.
    pub const fn as_str(self) -> &'static str {
        outcome_label(self)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Boundary {
    Operation,
    Internal,
}

pub(crate) struct Observation {
    #[cfg(feature = "metrics")]
    operation: &'static str,
    #[cfg(feature = "metrics")]
    boundary: Boundary,
    span: Span,
    context: Span,
    started: Instant,
    outcome: Outcome,
}

impl Observation {
    #[cfg_attr(
        not(feature = "metrics"),
        expect(unused_variables, reason = "only metric recording reads the boundary")
    )]
    pub(crate) fn new(operation: &'static str, boundary: Boundary) -> Self {
        let span = tracing::info_span!(
            target: "batter",
            "batter.operation",
            operation,
            outcome = tracing::field::Empty,
            elapsed_ms = tracing::field::Empty,
        );
        // The diagnostic span may be filtered while its application parent is
        // enabled. Capture once; a later poll/drop must not adopt another parent.
        let context = span.clone().or_current();
        Self {
            #[cfg(feature = "metrics")]
            operation,
            #[cfg(feature = "metrics")]
            boundary,
            span,
            context,
            started: Instant::now(),
            outcome: Outcome::Dropped,
        }
    }

    pub(crate) fn context(&self) -> Span {
        self.context.clone()
    }

    pub(crate) fn finish(&mut self, outcome: Outcome) {
        self.outcome = outcome;
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let elapsed_ms = elapsed.as_secs_f64() * 1_000.0;
        self.span.record("outcome", self.outcome.as_str());
        self.span.record("elapsed_ms", elapsed_ms);
        if matches!(self.outcome, Outcome::Succeeded | Outcome::Cancelled) {
            tracing::info!(
                target: "batter",
                parent: &self.context,
                outcome = self.outcome.as_str(),
                elapsed_ms,
                "operation boundary finished"
            );
        } else {
            tracing::warn!(
                target: "batter",
                parent: &self.context,
                outcome = self.outcome.as_str(),
                elapsed_ms,
                "operation boundary finished"
            );
        }
        // Tracing diagnostics are emitted first so a faulty recorder cannot
        // suppress them.
        #[cfg(feature = "metrics")]
        metrics::operation(self.boundary, self.operation, self.outcome, elapsed);
    }
}
