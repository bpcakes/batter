use std::{error::Error, future::Future};

use crate::{BatchDecision, Check, Decision, RateLimitPolicy};

/// Evaluates one check or an atomic batch with the backend's clock.
/// The returned futures are [`Send`]. The trait uses `impl Future` and cannot be used as a trait object.
pub trait Limiter: Send + Sync {
    /// Policy algorithm supported by this backend.
    type Policy: RateLimitPolicy;

    /// Backend-specific failure of a single check.
    type CheckError: Error + Send + Sync + 'static;

    /// Backend-specific failure of an atomic batch, including structural
    /// batch validation.
    type CheckAllError: Error + Send + Sync + 'static;

    /// Evaluates and, if allowed, consumes one check. A denial is `Ok`; enforce the [`Decision`].
    /// Implementations must not evaluate or consume quota before the returned future is polled.
    fn check(
        &self,
        check: &Check<'_, Self::Policy>,
    ) -> impl Future<Output = Result<Decision, Self::CheckError>> + Send;

    /// Atomically evaluates a nonempty batch (rejects empty with [`crate::BatchError::EmptyBatch`]);
    /// consumes quota only if all pass and only once the returned future is polled.
    /// A denial is `Ok`; inspect the [`BatchDecision`].
    fn check_all(
        &self,
        checks: &[Check<'_, Self::Policy>],
    ) -> impl Future<Output = Result<BatchDecision, Self::CheckAllError>> + Send;
}
