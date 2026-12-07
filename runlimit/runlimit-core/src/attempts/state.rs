use std::{num::NonZeroU32, time::Duration};

use super::{
    AdmitEvaluation, AppliedCompletion, AttemptCompletion, AttemptOutcome, AttemptPolicy,
    CompleteEvaluation, DeniedAdmission, HeldAttempt, PendingLease, UnleasedAttempt,
};
use crate::Delay;

/// Per-subject state under an attempt policy, parameterized by the backend lease token `T`
/// (or [`StorageFenced`] when storage checks tokens itself). Backends must serialize
/// transitions per subject, use one clock and matching policy fingerprint, never reuse a
/// token while an old receipt may exist, and persist state changes before reporting.
///
/// ```
/// use std::time::Duration;
///
/// use runlimit_core::{
///     PolicyId, QuotaPeriod, ScopeId,
///     attempts::{
///         AdmitEvaluation, AttemptOutcome, AttemptPolicy, AttemptState, CompleteEvaluation,
///         LeaseDenial, UnleasedAttempt,
///     },
/// };
///
/// let seconds = |value| QuotaPeriod::new(Duration::from_secs(value)).unwrap();
/// let policy = AttemptPolicy::new(
///     PolicyId::new("sign-in").unwrap(),
///     ScopeId::new("account").unwrap(),
///     seconds(10),
///     seconds(40),
///     seconds(100),
///     seconds(20),
/// )
/// .unwrap();
///
/// // A subject without a row is `Clear`. The backend issues its own token.
/// let now = Duration::from_secs(1_000);
/// let AdmitEvaluation::Grant(pending) = AttemptState::<u64>::Clear.admit(&policy, now) else {
///     unreachable!("a clear subject is always admitted");
/// };
/// let leased = AttemptState::Leased(pending.issue(7));
///
/// // A second admission is denied and leaves the stored state alone.
/// let AdmitEvaluation::Denied(denied) = leased.admit(&policy, now) else {
///     unreachable!("one lease is live");
/// };
/// assert!(matches!(denied.denial(), LeaseDenial::Busy { .. }));
/// assert_eq!(AttemptState::from(denied.held()), leased);
///
/// // Only the token that holds the live lease completes it.
/// let CompleteEvaluation::Applied(applied) =
///     leased.complete(&policy, now, &7, AttemptOutcome::Failure)
/// else {
///     unreachable!("the token holds the live lease");
/// };
/// assert_eq!(applied.completion().retry_after().duration(), Duration::from_secs(10));
/// assert!(matches!(applied.released(), UnleasedAttempt::Failed(_)));
/// ```
///
/// ```compile_fail,E0308
/// # use std::time::Duration;
/// use runlimit_core::attempts::FailedAttempts;
/// let no_failures: u32 = 0;
/// FailedAttempts::new(no_failures, Duration::ZERO, Duration::ZERO);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptState<T> {
    /// No reservation and no retained failure. A subject the backend has never
    /// stored is in this state, as is one whose last attempt succeeded.
    Clear,
    /// One attempt is reserved. When its lease ends uncompleted it counts as a
    /// failure at the lease deadline, not at the time it is noticed.
    Leased(AttemptLease<T>),
    /// No reservation; consecutive failures delay the next admission.
    Failed(FailedAttempts),
}

/// An active lease reservation and preceding failure count; `Debug` redacts the lease
/// token so state and busy-denial formatting never leak it.
///
/// ```
/// # use std::time::Duration;
/// use runlimit_core::attempts::AttemptLease;
/// let lease = AttemptLease::new("fence-9f2c", 0, Duration::from_secs(5));
/// assert!(!format!("{lease:?}").contains("fence-9f2c"));
/// ```
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct AttemptLease<T> {
    token: T,
    failures: u32,
    until: Duration,
}

impl<T> std::fmt::Debug for AttemptLease<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttemptLease")
            .field("failures", &self.failures)
            .field("until", &self.until)
            .finish_non_exhaustive()
    }
}

impl<T> AttemptLease<T> {
    /// Rebuilds a lease from backend storage. A new lease comes from
    /// [`PendingLease::issue`] instead.
    pub const fn new(token: T, failures: u32, until: Duration) -> Self {
        Self {
            token,
            failures,
            until,
        }
    }
    /// The backend token that completes this reservation.
    pub const fn token(&self) -> &T {
        &self.token
    }
    /// Consecutive failures before this reservation was admitted.
    pub const fn failures(&self) -> u32 {
        self.failures
    }
    /// The instant from which the reservation is expired.
    pub const fn until(&self) -> Duration {
        self.until
    }
}

/// Marker token for states decoded without a token because storage fences completion.
/// Deliberately omits [`Eq`] so [`AttemptState::complete`] cannot be called directly.
///
/// ```compile_fail,E0277
/// # use std::time::Duration;
/// use runlimit_core::attempts::{AttemptOutcome, AttemptPolicy, AttemptState, StorageFenced};
/// fn complete(policy: &AttemptPolicy, decoded: AttemptState<StorageFenced>) {
///     let _ = decoded.complete(policy, Duration::ZERO, &StorageFenced, AttemptOutcome::Success);
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StorageFenced;

/// Nonzero consecutive failure count and its stored `retry_at` deadline; failures still
/// clear once the quiet period elapses after `last_failure`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FailedAttempts {
    failures: NonZeroU32,
    last_failure: Duration,
    retry_at: Duration,
}

impl FailedAttempts {
    /// Rebuilds failure state from backend storage. Transitions derive it from
    /// the policy; nothing else should compute `retry_at`.
    pub const fn new(failures: NonZeroU32, last_failure: Duration, retry_at: Duration) -> Self {
        Self {
            failures,
            last_failure,
            retry_at,
        }
    }
    /// Consecutive failures, saturating at `u32::MAX`.
    pub const fn failures(&self) -> NonZeroU32 {
        self.failures
    }
    /// When the latest failure counted. The quiet period runs from here.
    pub const fn last_failure(&self) -> Duration {
        self.last_failure
    }
    /// The stored end of the delay. Another attempt may be admitted from this
    /// instant, or from the end of the quiet period when that comes first.
    pub const fn retry_at(&self) -> Duration {
        self.retry_at
    }
    fn clears_at(&self, policy: &AttemptPolicy) -> Duration {
        self.last_failure
            .saturating_add(policy.quiet_period().duration())
    }
    fn retry_after(&self, policy: &AttemptPolicy, now: Duration) -> Delay {
        let admits_at = self.retry_at.min(self.clears_at(policy));
        Delay::new(admits_at.saturating_sub(now))
    }
}

impl<T> AttemptState<T> {
    /// Idempotently applies time-only transitions at `now`: counts an expired lease as a
    /// failure at its deadline, then clears failures if the quiet period has elapsed.
    #[must_use]
    pub fn settle(self, policy: &AttemptPolicy, now: Duration) -> Self {
        let failed = match self {
            Self::Clear => return Self::Clear,
            Self::Leased(lease) if now < lease.until => return Self::Leased(lease),
            Self::Leased(lease) => fail(policy, lease.failures, lease.until),
            Self::Failed(failed) => failed,
        };
        if now >= failed.clears_at(policy) {
            Self::Clear
        } else {
            Self::Failed(failed)
        }
    }

    /// Purely evaluates admission at `now`, returning [`AdmitEvaluation::DeadlineOverflow`] if
    /// an otherwise grantable lease deadline would exceed [`Duration::MAX`].
    pub fn admit(self, policy: &AttemptPolicy, now: Duration) -> AdmitEvaluation<T> {
        let unleased = match self.settle(policy, now) {
            Self::Clear => UnleasedAttempt::Clear,
            Self::Leased(lease) => {
                return AdmitEvaluation::Denied(DeniedAdmission {
                    retry_after: Delay::new(lease.until.saturating_sub(now)),
                    held: HeldAttempt::Leased(lease),
                });
            }
            Self::Failed(failed) if now < failed.retry_at => {
                return AdmitEvaluation::Denied(DeniedAdmission {
                    retry_after: failed.retry_after(policy, now),
                    held: HeldAttempt::Failed(failed),
                });
            }
            Self::Failed(failed) => UnleasedAttempt::Failed(failed),
        };
        match now.checked_add(policy.lease().duration()) {
            Some(until) => AdmitEvaluation::Grant(PendingLease {
                replaces: unleased,
                until,
            }),
            None => AdmitEvaluation::DeadlineOverflow(unleased),
        }
    }

    /// Evaluates completion for `token` at `now`; applies only if `token` matches an
    /// unexpired live lease (requires `T: Eq` with reflexive equality).
    pub fn complete(
        self,
        policy: &AttemptPolicy,
        now: Duration,
        token: &T,
        outcome: AttemptOutcome,
    ) -> CompleteEvaluation<T>
    where
        T: Eq,
    {
        let lease = match self.settle(policy, now) {
            Self::Leased(lease) if lease.token == *token => lease,
            settled => return CompleteEvaluation::Stale { settled },
        };
        match outcome {
            AttemptOutcome::Success => CompleteEvaluation::Applied(AppliedCompletion {
                released: UnleasedAttempt::Clear,
                completion: AttemptCompletion {
                    outcome,
                    consecutive_failures: 0,
                    retry_after: Delay::new(Duration::ZERO),
                },
            }),
            AttemptOutcome::Failure | AttemptOutcome::Abandoned => {
                let failed = fail(policy, lease.failures, now);
                CompleteEvaluation::Applied(AppliedCompletion {
                    released: UnleasedAttempt::Failed(failed),
                    completion: AttemptCompletion {
                        outcome,
                        consecutive_failures: failed.failures.get(),
                        retry_after: failed.retry_after(policy, now),
                    },
                })
            }
        }
    }
}

fn fail(policy: &AttemptPolicy, prior: u32, at: Duration) -> FailedAttempts {
    let failures = NonZeroU32::MIN.saturating_add(prior);
    FailedAttempts {
        failures,
        last_failure: at,
        retry_at: at.saturating_add(policy.delay(failures.get())),
    }
}
