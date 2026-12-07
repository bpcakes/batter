use std::time::Duration;

use super::{AttemptCompletion, AttemptDenial, AttemptLease, AttemptState, FailedAttempts};
use crate::Delay;

/// An evaluated reservation that the backend has not persisted yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingLease {
    pub(super) replaces: UnleasedAttempt,
    pub(super) until: Duration,
}

impl PendingLease {
    /// The subject's state at the evaluation instant, which the reservation
    /// replaces. A backend that cannot issue the lease stores this instead.
    pub const fn replaces(&self) -> UnleasedAttempt {
        self.replaces
    }
    /// Consecutive failures the new reservation carries forward.
    pub const fn failures(&self) -> u32 {
        match self.replaces {
            UnleasedAttempt::Clear => 0,
            UnleasedAttempt::Failed(failed) => failed.failures().get(),
        }
    }
    /// The instant from which the new reservation is expired: the evaluation
    /// instant plus the whole policy lease.
    pub const fn until(&self) -> Duration {
        self.until
    }
    /// Binds a backend lease token into an `AttemptLease` to store; the token must not match
    /// any receipt still outstanding for the subject (see [`AttemptState`]).
    pub const fn issue<T>(self, token: T) -> AttemptLease<T> {
        AttemptLease::new(token, self.failures(), self.until)
    }
}

/// Denials derivable from lease state alone (excluding backend storage-capacity limits).
/// Convert to `AttemptDenial` via `AttemptDenial::from`.
///
/// ```compile_fail,E0599
/// let _ = runlimit_core::attempts::LeaseDenial::StorageCapacity;
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseDenial {
    /// Another attempt holds the lease.
    Busy {
        /// Time until that lease expires.
        retry_after: Delay,
    },
    /// Consecutive failures require waiting.
    Backoff {
        /// Remaining delay.
        retry_after: Delay,
    },
}

impl From<LeaseDenial> for AttemptDenial {
    fn from(denial: LeaseDenial) -> Self {
        match denial {
            LeaseDenial::Busy { retry_after } => Self::Busy { retry_after },
            LeaseDenial::Backoff { retry_after } => Self::Backoff { retry_after },
        }
    }
}

/// The provisional result of evaluating one admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "an evaluation changes nothing until the backend stores its state"]
pub enum AdmitEvaluation<T> {
    /// Admission is possible. Nothing is reserved until the backend stores
    /// [`AttemptState::Leased`] with the issued lease.
    Grant(PendingLease),
    /// No reservation was made.
    Denied(DeniedAdmission<T>),
    /// Admission would succeed, but the lease deadline overflows representable time, so
    /// nothing is reserved; the payload is the settled state at the evaluation instant.
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use runlimit_core::{PolicyId, QuotaPeriod, ScopeId};
    /// use runlimit_core::attempts::{
    ///     AdmitEvaluation, AttemptPolicy, AttemptState, UnleasedAttempt,
    /// };
    /// # let seconds = |value| QuotaPeriod::new(Duration::from_secs(value)).unwrap();
    /// # let policy = AttemptPolicy::new(
    /// #     PolicyId::new("sign-in").unwrap(),
    /// #     ScopeId::new("account").unwrap(),
    /// #     seconds(10),
    /// #     seconds(40),
    /// #     seconds(100),
    /// #     seconds(20),
    /// # )
    /// # .unwrap();
    /// // Twenty seconds of lease do not fit after this instant.
    /// let late = Duration::MAX - Duration::from_secs(19);
    /// assert_eq!(
    ///     AttemptState::<u64>::Clear.admit(&policy, late),
    ///     AdmitEvaluation::DeadlineOverflow(UnleasedAttempt::Clear)
    /// );
    /// ```
    DeadlineOverflow(UnleasedAttempt),
}

/// The state of a subject that cannot be admitted. [`AttemptState::Clear`]
/// always admits, so it is not among them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeldAttempt<T> {
    /// A live lease reserves the subject.
    Leased(AttemptLease<T>),
    /// Consecutive failures delay the next admission.
    Failed(FailedAttempts),
}

impl<T> From<HeldAttempt<T>> for AttemptState<T> {
    fn from(held: HeldAttempt<T>) -> Self {
        match held {
            HeldAttempt::Leased(lease) => Self::Leased(lease),
            HeldAttempt::Failed(failed) => Self::Failed(failed),
        }
    }
}

/// A refused admission pairing the blocking subject state with the denial at the
/// evaluation instant:
///
/// ```compile_fail,E0451
/// use runlimit_core::{Delay, attempts::{DeniedAdmission, FailedAttempts, HeldAttempt}};
/// fn mismatched(failed: FailedAttempts, retry_after: Delay) -> DeniedAdmission<u64> {
///     DeniedAdmission { held: HeldAttempt::Failed(failed), retry_after }
/// }
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "an evaluation changes nothing until the backend stores its state"]
pub struct DeniedAdmission<T> {
    pub(super) held: HeldAttempt<T>,
    pub(super) retry_after: Delay,
}

impl<T> DeniedAdmission<T> {
    /// Returns the subject state at the evaluation instant (with any expired lease counted
    /// as a failure), which backends may persist or leave unsettled.
    pub fn held(self) -> HeldAttempt<T> {
        self.held
    }
    /// Why admission was refused, and for how long.
    pub const fn denial(&self) -> LeaseDenial {
        let retry_after = self.retry_after;
        match self.held {
            HeldAttempt::Leased(_) => LeaseDenial::Busy { retry_after },
            HeldAttempt::Failed(_) => LeaseDenial::Backoff { retry_after },
        }
    }
}

/// The provisional result of evaluating one completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "an evaluation changes nothing until the backend stores its state"]
pub enum CompleteEvaluation<T> {
    /// The token held the live lease.
    Applied(AppliedCompletion),
    /// The token holds no live lease: the lease expired, was completed, or was
    /// replaced. The outcome was not applied.
    Stale {
        /// The state at the evaluation instant with any expired lease counted as a failure
        /// (storing it follows the same rule as [`DeniedAdmission::held`]).
        settled: AttemptState<T>,
    },
}

/// Subject state when no lease is held (never [`AttemptState::Leased`]), representing
/// clear or failed retry state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnleasedAttempt {
    /// No failure is retained.
    Clear,
    /// Consecutive failures are retained.
    Failed(FailedAttempts),
}

impl<T> From<UnleasedAttempt> for AttemptState<T> {
    fn from(released: UnleasedAttempt) -> Self {
        match released {
            UnleasedAttempt::Clear => Self::Clear,
            UnleasedAttempt::Failed(failed) => Self::Failed(failed),
        }
    }
}

/// An applied completion pairing the next `UnleasedAttempt` state to store with the
/// resulting completion metadata:
///
/// ```compile_fail,E0451
/// use runlimit_core::attempts::{AppliedCompletion, AttemptCompletion, FailedAttempts, UnleasedAttempt};
/// fn mismatched(success: AttemptCompletion, failed: FailedAttempts) -> AppliedCompletion {
///     AppliedCompletion { released: UnleasedAttempt::Failed(failed), completion: success }
/// }
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use = "an evaluation changes nothing until the backend stores its state"]
pub struct AppliedCompletion {
    pub(super) released: UnleasedAttempt,
    pub(super) completion: AttemptCompletion,
}

impl AppliedCompletion {
    /// The state the backend must store before it reports
    /// [`Self::completion`].
    pub const fn released(&self) -> UnleasedAttempt {
        self.released
    }
    /// Metadata for the applied outcome.
    pub const fn completion(&self) -> AttemptCompletion {
        self.completion
    }
}
