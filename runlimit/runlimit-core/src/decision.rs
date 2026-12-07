use std::{num::NonZeroUsize, time::Duration};

use thiserror::Error;

use crate::Capacity;

/// Backend-reported duration until retry or capacity replenishment; [`Delay::duration`]
/// gives the exact value and [`Delay::seconds`] rounds up to whole seconds for headers.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Delay {
    duration: Duration,
}

impl Delay {
    /// Wraps a backend-measured duration.
    pub const fn new(duration: Duration) -> Self {
        Self { duration }
    }

    /// Returns the exact backend-measured duration.
    pub const fn duration(self) -> Duration {
        self.duration
    }

    /// Returns the duration rounded up to whole seconds, saturating at [`u64::MAX`] on
    /// overflow.
    pub const fn seconds(self) -> u64 {
        let seconds = self.duration.as_secs();
        if self.duration.subsec_nanos() == 0 {
            seconds
        } else {
            seconds.saturating_add(1)
        }
    }
}

impl From<Duration> for Delay {
    fn from(duration: Duration) -> Self {
        Self::new(duration)
    }
}

/// Error returned by [`Allowance::new`] when `available` exceeds `capacity`.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("available quota {available} exceeds decision capacity {capacity}")]
pub struct AvailableExceedsCapacity {
    /// Decision capacity.
    pub capacity: Capacity,
    /// Invalid available quota.
    pub available: u64,
}

/// Error returned by [`BatchDecision::denied`] and [`BatchDecision::shadow_denied`] when
/// `index >= batch_size` (including empty batches).
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("denied batch index {index} is out of range for a batch of {batch_size} checks")]
pub struct DeniedIndexOutOfRange {
    /// Index of the denied input supplied by the caller.
    pub index: usize,
    /// Batch size supplied by the caller.
    pub batch_size: usize,
}

/// The one failure of [`Allowance::from_usage`]: stored usage above the
/// capacity, which leaves no valid allowance.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("stored usage {used} exceeds capacity {capacity}")]
pub struct UsageExceedsCapacity {
    /// Policy capacity.
    pub capacity: Capacity,
    /// Invalid stored usage.
    pub used: u64,
}

/// Error returned by [`BatchDecision::allowed`] when given no allowances.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("an allowed batch must carry at least one allowance")]
pub struct EmptyAllowedBatch;

/// Validated details for quota exhaustion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuotaDenial {
    capacity: Capacity,
    retry_after: Delay,
}

impl QuotaDenial {
    /// Constructs quota-denial details.
    ///
    /// The capacity is already validated, so construction cannot fail.
    pub const fn new(capacity: Capacity, retry_after: Duration) -> Self {
        Self {
            capacity,
            retry_after: Delay::new(retry_after),
        }
    }

    /// Returns the maximum immediately available policy allowance.
    pub const fn capacity(self) -> Capacity {
        self.capacity
    }

    /// Returns the delay until the rejected cost can be retried.
    pub const fn retry_after(self) -> Delay {
        self.retry_after
    }
}

/// An enforced denial discriminated by reason (with `serde`, tagged by `reason`).
/// Quota denials include capacity and retry delay; storage-capacity denials carry an
/// optional earliest-expiry delay (distributed backends may return a safe upper bound).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Denial {
    /// Consuming the requested cost would exceed the configured quota.
    QuotaExceeded(QuotaDenial),
    /// A bounded backend could not safely allocate storage for a new key.
    StorageCapacity {
        /// Delay until the backend's earliest known expiry, when known.
        retry_after: Option<Delay>,
    },
}

impl From<QuotaDenial> for Denial {
    fn from(denial: QuotaDenial) -> Self {
        Self::QuotaExceeded(denial)
    }
}

/// Validated allowance metadata (`capacity`, `available <= capacity`, and
/// `replenishes_after`); `serde` deserialization enforces [`Allowance::new`] validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Allowance {
    capacity: Capacity,
    available: u64,
    replenishes_after: Delay,
}

impl Allowance {
    /// Constructs a validated allowance from post-consumption `available` quota, failing with
    /// [`AvailableExceedsCapacity`] when `available > capacity`.
    ///
    /// # Errors
    ///
    /// Returns [`AvailableExceedsCapacity`] if `available > capacity`.
    pub const fn new(
        capacity: Capacity,
        available: u64,
        replenishes_after: Duration,
    ) -> Result<Self, AvailableExceedsCapacity> {
        if available > capacity.get() {
            return Err(AvailableExceedsCapacity {
                capacity,
                available,
            });
        }
        Ok(Self {
            capacity,
            available,
            replenishes_after: Delay::new(replenishes_after),
        })
    }

    /// Constructs an allowance from `used` units of `capacity` and replenishment delay,
    /// failing with [`UsageExceedsCapacity`] when `used > capacity`.
    ///
    /// # Errors
    ///
    /// Returns [`UsageExceedsCapacity`] if `used > capacity`.
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use runlimit_core::{Allowance, Capacity, UsageExceedsCapacity};
    /// let capacity = Capacity::new(3).unwrap();
    /// let left = Allowance::from_usage(capacity, 2, Duration::from_secs(60)).unwrap();
    /// assert_eq!(left.available(), 1);
    /// assert_eq!(
    ///     Allowance::from_usage(capacity, 4, Duration::from_secs(60)),
    ///     Err(UsageExceedsCapacity { capacity, used: 4 })
    /// );
    /// ```
    pub const fn from_usage(
        capacity: Capacity,
        used: u64,
        replenishes_after: Duration,
    ) -> Result<Self, UsageExceedsCapacity> {
        match capacity.get().checked_sub(used) {
            Some(available) => Ok(Self {
                capacity,
                available,
                replenishes_after: Delay::new(replenishes_after),
            }),
            None => Err(UsageExceedsCapacity { capacity, used }),
        }
    }

    /// Returns the maximum immediately available policy allowance.
    pub const fn capacity(self) -> Capacity {
        self.capacity
    }

    /// Returns the allowance available after consuming this check.
    pub const fn available(self) -> u64 {
        self.available
    }

    /// Returns the delay until the policy's full capacity is next available.
    pub const fn replenishes_after(self) -> Delay {
        self.replenishes_after
    }

    /// Replaces `replenishes_after` while preserving the validated capacity and availability.
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use runlimit_core::{Allowance, Capacity};
    /// let sampled = Allowance::new(Capacity::new(8).unwrap(), 3, Duration::from_secs(10)).unwrap();
    /// let reported = sampled.with_replenishes_after(Duration::from_secs(9));
    /// assert_eq!(reported.available(), 3);
    /// assert_eq!(reported.replenishes_after().duration(), Duration::from_secs(9));
    /// ```
    #[must_use]
    pub const fn with_replenishes_after(self, replenishes_after: Duration) -> Self {
        Self {
            replenishes_after: Delay::new(replenishes_after),
            ..self
        }
    }
}

/// Read-only discriminated view of an [`Admitted`] decision (either consumed allowance or
/// a shadowed [`QuotaDenial`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmittedView {
    /// Quota was consumed.
    Allowed {
        /// Validated allowance metadata.
        allowance: Allowance,
    },
    /// Quota was exceeded in shadow mode and nothing was consumed.
    ShadowDenied {
        /// Validated quota-exhaustion details.
        denial: QuotaDenial,
    },
}

/// A request-permitting decision produced by [`Decision::admit`], holding either a
/// consumed [`Allowance`] or a shadowed quota denial (never an enforced denial).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admitted {
    outcome: AdmittedOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AdmittedOutcome {
    Allowed(Allowance),
    ShadowDenied(QuotaDenial),
}

impl Admitted {
    /// Constructs an admitted decision from a consumed allowance.
    pub const fn allowed(allowance: Allowance) -> Self {
        Self {
            outcome: AdmittedOutcome::Allowed(allowance),
        }
    }

    /// Constructs an admitted shadow quota denial.
    pub const fn shadow_denied(denial: QuotaDenial) -> Self {
        Self {
            outcome: AdmittedOutcome::ShadowDenied(denial),
        }
    }

    /// Returns a read-only view that discriminates every admitted outcome.
    pub const fn view(&self) -> AdmittedView {
        match self.outcome {
            AdmittedOutcome::Allowed(allowance) => AdmittedView::Allowed { allowance },
            AdmittedOutcome::ShadowDenied(denial) => AdmittedView::ShadowDenied { denial },
        }
    }
}

impl From<Allowance> for Admitted {
    fn from(allowance: Allowance) -> Self {
        Self::allowed(allowance)
    }
}

/// Read-only discriminated view of a [`Decision`] exposing outcome-specific metadata
/// (shadow denials carry only quota details).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecisionView {
    /// Quota was consumed and the request may proceed.
    Allowed {
        /// Validated allowance metadata.
        allowance: Allowance,
    },
    /// The application must enforce this denial.
    Denied {
        /// Backend-reported denial reason and details.
        denial: Denial,
    },
    /// Quota was exceeded in shadow mode, so the request may proceed.
    ShadowDenied {
        /// Validated quota-exhaustion details.
        denial: QuotaDenial,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Admitted(Admitted),
    Denied(Denial),
}

/// Outcome of evaluating one check: allowed ([`Allowance`]), enforced denial ([`Denial`]),
/// or shadow quota denial ([`QuotaDenial`], which permits without consuming). Use
/// [`Decision::permits_request`], [`Decision::admit`], or [`Decision::view`] to inspect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Decision {
    outcome: Outcome,
}

impl Decision {
    /// Constructs an allowed decision from a consumed allowance.
    pub const fn allowed(allowance: Allowance) -> Self {
        Self {
            outcome: Outcome::Admitted(Admitted::allowed(allowance)),
        }
    }

    /// Constructs an enforced denial.
    pub fn denied(denial: impl Into<Denial>) -> Self {
        Self {
            outcome: Outcome::Denied(denial.into()),
        }
    }

    /// Constructs a shadow quota denial.
    pub const fn shadow_denied(denial: QuotaDenial) -> Self {
        Self {
            outcome: Outcome::Admitted(Admitted::shadow_denied(denial)),
        }
    }

    /// Returns a read-only view that discriminates every valid outcome.
    pub const fn view(&self) -> DecisionView {
        match self.outcome {
            Outcome::Admitted(admitted) => match admitted.view() {
                AdmittedView::Allowed { allowance } => DecisionView::Allowed { allowance },
                AdmittedView::ShadowDenied { denial } => DecisionView::ShadowDenied { denial },
            },
            Outcome::Denied(denial) => DecisionView::Denied { denial },
        }
    }

    /// Returns `true` if the request may proceed (allowed or shadow-denied), and `false` for
    /// enforced denials; see [`Decision::admit`] and [`Decision::view`] for details.
    pub const fn permits_request(&self) -> bool {
        matches!(self.outcome, Outcome::Admitted(_))
    }

    /// Splits the decision into `Ok` ([`Admitted`]) when [`Decision::permits_request`] holds,
    /// or `Err` (enforced [`Denial`]) when the request must be rejected.
    ///
    /// # Errors
    ///
    /// Returns [`Denial`] when the request must be rejected.
    pub const fn admit(self) -> Result<Admitted, Denial> {
        match self.outcome {
            Outcome::Admitted(admitted) => Ok(admitted),
            Outcome::Denied(denial) => Err(denial),
        }
    }
}

impl From<Allowance> for Decision {
    fn from(allowance: Allowance) -> Self {
        Self::allowed(allowance)
    }
}

impl From<Admitted> for Decision {
    fn from(admitted: Admitted) -> Self {
        Self {
            outcome: Outcome::Admitted(admitted),
        }
    }
}

/// Atomic outcome of a non-empty batch in caller order: either one [`Allowance`] per
/// check, or a denial/shadow denial with `index < batch_size` (tagged by `outcome` under
/// `serde`). Backends must not consume any check on an enforced denial.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchDecision {
    outcome: BatchOutcome,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum BatchOutcome {
    Allowed(Vec<Allowance>),
    Denied {
        index: usize,
        batch_size: NonZeroUsize,
        denial: Denial,
    },
    ShadowDenied {
        index: usize,
        batch_size: NonZeroUsize,
        denial: QuotaDenial,
    },
}

/// Read-only discriminated view of a [`BatchDecision`] with allowances in caller order
/// (non-empty) and validated denial indices (`index < batch_size`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchDecisionView<'a> {
    /// Every check was allowed and consumed atomically.
    Allowed {
        /// One allowance per input check, in caller order.
        allowances: &'a [Allowance],
    },
    /// The application must enforce the named input's denial.
    Denied {
        /// Index of the denied input in caller order.
        index: usize,
        /// Number of checks in the evaluated batch; `index` is below it.
        batch_size: NonZeroUsize,
        /// Backend-reported denial reason and details.
        denial: Denial,
    },
    /// The named input exceeded quota in shadow mode.
    ShadowDenied {
        /// Index of the shadow-denied input in caller order.
        index: usize,
        /// Number of checks in the evaluated batch; `index` is below it.
        batch_size: NonZeroUsize,
        /// Validated quota-exhaustion details.
        denial: QuotaDenial,
    },
}

const fn validate_batch_index(
    index: usize,
    batch_size: usize,
) -> Result<NonZeroUsize, DeniedIndexOutOfRange> {
    match NonZeroUsize::new(batch_size) {
        Some(batch_size) if index < batch_size.get() => Ok(batch_size),
        _ => Err(DeniedIndexOutOfRange { index, batch_size }),
    }
}

impl BatchDecision {
    /// Constructs an allowed batch from consumed allowances in caller order.
    ///
    /// # Errors
    ///
    /// Returns [`EmptyAllowedBatch`] if `allowances` is empty.
    pub fn allowed(allowances: Vec<Allowance>) -> Result<Self, EmptyAllowedBatch> {
        if allowances.is_empty() {
            return Err(EmptyAllowedBatch);
        }
        Ok(Self {
            outcome: BatchOutcome::Allowed(allowances),
        })
    }

    /// Constructs an enforced batch denial.
    ///
    /// # Errors
    ///
    /// Returns [`DeniedIndexOutOfRange`] if `index >= batch_size` (including empty batches).
    pub fn denied(
        index: usize,
        batch_size: usize,
        denial: impl Into<Denial>,
    ) -> Result<Self, DeniedIndexOutOfRange> {
        let batch_size = validate_batch_index(index, batch_size)?;
        Ok(Self {
            outcome: BatchOutcome::Denied {
                index,
                batch_size,
                denial: denial.into(),
            },
        })
    }

    /// Constructs a shadow batch denial.
    ///
    /// # Errors
    ///
    /// Returns [`DeniedIndexOutOfRange`] if `index >= batch_size` (including empty batches).
    pub const fn shadow_denied(
        index: usize,
        batch_size: usize,
        denial: QuotaDenial,
    ) -> Result<Self, DeniedIndexOutOfRange> {
        let batch_size = match validate_batch_index(index, batch_size) {
            Ok(batch_size) => batch_size,
            Err(error) => return Err(error),
        };
        Ok(Self {
            outcome: BatchOutcome::ShadowDenied {
                index,
                batch_size,
                denial,
            },
        })
    }

    /// Returns a read-only view that discriminates every valid outcome.
    pub fn view(&self) -> BatchDecisionView<'_> {
        match &self.outcome {
            BatchOutcome::Allowed(allowances) => BatchDecisionView::Allowed { allowances },
            BatchOutcome::Denied {
                index,
                batch_size,
                denial,
            } => BatchDecisionView::Denied {
                index: *index,
                batch_size: *batch_size,
                denial: *denial,
            },
            BatchOutcome::ShadowDenied {
                index,
                batch_size,
                denial,
            } => BatchDecisionView::ShadowDenied {
                index: *index,
                batch_size: *batch_size,
                denial: *denial,
            },
        }
    }

    /// Returns `true` for allowed and shadow-denied batches, and `false` for enforced denials.
    /// Match [`BatchDecision::view`] to distinguish allowed from shadow-denied batches.
    pub const fn permits_request(&self) -> bool {
        !matches!(self.outcome, BatchOutcome::Denied { .. })
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum DenialRef {
    QuotaExceeded {
        capacity: u64,
        retry_after: Duration,
    },
    StorageCapacity {
        retry_after: Option<Duration>,
    },
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
enum DenialWire {
    QuotaExceeded {
        capacity: u64,
        retry_after: Duration,
    },
    StorageCapacity {
        retry_after: Option<Duration>,
    },
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
enum QuotaDenialWire {
    QuotaExceeded {
        capacity: u64,
        retry_after: Duration,
    },
}

#[cfg(feature = "serde")]
impl QuotaDenialWire {
    fn validate<E: serde::de::Error>(self) -> Result<QuotaDenial, E> {
        let Self::QuotaExceeded {
            capacity,
            retry_after,
        } = self;
        Capacity::new(capacity)
            .map(|capacity| QuotaDenial::new(capacity, retry_after))
            .map_err(E::custom)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Denial {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = match *self {
            Self::QuotaExceeded(denial) => DenialRef::QuotaExceeded {
                capacity: denial.capacity().get(),
                retry_after: denial.retry_after().duration(),
            },
            Self::StorageCapacity { retry_after } => DenialRef::StorageCapacity {
                retry_after: retry_after.map(Delay::duration),
            },
        };
        serde::Serialize::serialize(&wire, serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for Denial {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = <DenialWire as serde::Deserialize>::deserialize(deserializer)?;
        match wire {
            DenialWire::QuotaExceeded {
                capacity,
                retry_after,
            } => Capacity::new(capacity)
                .map(|capacity| Self::QuotaExceeded(QuotaDenial::new(capacity, retry_after)))
                .map_err(serde::de::Error::custom),
            DenialWire::StorageCapacity { retry_after } => Ok(Self::StorageCapacity {
                retry_after: retry_after.map(Delay::new),
            }),
        }
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct AllowanceWire {
    capacity: u64,
    available: u64,
    replenishes_after: Duration,
}

#[cfg(feature = "serde")]
impl AllowanceWire {
    fn validate<E: serde::de::Error>(self) -> Result<Allowance, E> {
        let capacity = Capacity::new(self.capacity).map_err(E::custom)?;
        Allowance::new(capacity, self.available, self.replenishes_after).map_err(E::custom)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Allowance {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = AllowanceWire {
            capacity: self.capacity.get(),
            available: self.available,
            replenishes_after: self.replenishes_after.duration(),
        };
        serde::Serialize::serialize(&wire, serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for Allowance {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        <AllowanceWire as serde::Deserialize>::deserialize(deserializer)?.validate()
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum DecisionRef<'a> {
    Allowed {
        capacity: u64,
        available: u64,
        replenishes_after: Duration,
    },
    Denied {
        denial: &'a Denial,
    },
    ShadowDenied {
        denial: Denial,
    },
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum DecisionWire {
    Allowed {
        capacity: u64,
        available: u64,
        replenishes_after: Duration,
    },
    Denied {
        denial: Denial,
    },
    ShadowDenied {
        denial: QuotaDenialWire,
    },
}

#[cfg(feature = "serde")]
impl serde::Serialize for Decision {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = match &self.outcome {
            Outcome::Admitted(admitted) => match admitted.view() {
                AdmittedView::Allowed { allowance } => DecisionRef::Allowed {
                    capacity: allowance.capacity().get(),
                    available: allowance.available(),
                    replenishes_after: allowance.replenishes_after().duration(),
                },
                AdmittedView::ShadowDenied { denial } => DecisionRef::ShadowDenied {
                    denial: Denial::QuotaExceeded(denial),
                },
            },
            Outcome::Denied(denial) => DecisionRef::Denied { denial },
        };
        serde::Serialize::serialize(&wire, serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for Decision {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = <DecisionWire as serde::Deserialize>::deserialize(deserializer)?;
        match wire {
            DecisionWire::Allowed {
                capacity,
                available,
                replenishes_after,
            } => AllowanceWire {
                capacity,
                available,
                replenishes_after,
            }
            .validate()
            .map(Self::allowed),
            DecisionWire::Denied { denial } => Ok(Self::denied(denial)),
            DecisionWire::ShadowDenied { denial } => denial.validate().map(Self::shadow_denied),
        }
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum BatchDecisionRef<'a> {
    Allowed {
        allowances: &'a [Allowance],
    },
    Denied {
        index: usize,
        batch_size: NonZeroUsize,
        denial: &'a Denial,
    },
    ShadowDenied {
        index: usize,
        batch_size: NonZeroUsize,
        denial: Denial,
    },
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum BatchDecisionWire {
    Allowed {
        allowances: Vec<Allowance>,
    },
    Denied {
        index: usize,
        batch_size: usize,
        denial: Denial,
    },
    ShadowDenied {
        index: usize,
        batch_size: usize,
        denial: QuotaDenialWire,
    },
}

#[cfg(feature = "serde")]
impl serde::Serialize for BatchDecision {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = match &self.outcome {
            BatchOutcome::Allowed(allowances) => BatchDecisionRef::Allowed { allowances },
            BatchOutcome::Denied {
                index,
                batch_size,
                denial,
            } => BatchDecisionRef::Denied {
                index: *index,
                batch_size: *batch_size,
                denial,
            },
            BatchOutcome::ShadowDenied {
                index,
                batch_size,
                denial,
            } => BatchDecisionRef::ShadowDenied {
                index: *index,
                batch_size: *batch_size,
                denial: Denial::QuotaExceeded(*denial),
            },
        };
        serde::Serialize::serialize(&wire, serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for BatchDecision {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = <BatchDecisionWire as serde::Deserialize>::deserialize(deserializer)?;
        match wire {
            BatchDecisionWire::Allowed { allowances } => {
                Self::allowed(allowances).map_err(serde::de::Error::custom)
            }
            BatchDecisionWire::Denied {
                index,
                batch_size,
                denial,
            } => Self::denied(index, batch_size, denial).map_err(serde::de::Error::custom),
            BatchDecisionWire::ShadowDenied {
                index,
                batch_size,
                denial,
            } => Self::shadow_denied(index, batch_size, denial.validate()?)
                .map_err(serde::de::Error::custom),
        }
    }
}

#[cfg(test)]
mod tests;
