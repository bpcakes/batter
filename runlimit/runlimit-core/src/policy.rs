use std::{fmt, num::NonZeroU64, time::Duration};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{PolicyId, ScopeId};

// These domain strings and the byte layouts in `fingerprint` and
// `gcra_fingerprint` are persistent cross-replica protocols. Changing any byte
// splits storage keys during rolling deployments. A deliberate incompatible
// change therefore requires a new domain version and a semver-signaled storage
// migration, never an in-place rewrite of either v1 encoding.
const FIXED_WINDOW_FINGERPRINT_DOMAIN: &[u8] = b"runlimit/fixed-window-policy/v1\0";
const GCRA_FINGERPRINT_DOMAIN: &[u8] = b"runlimit/gcra-policy/v1\0";
const MAX_EXACT_DOUBLE_INTEGER: u64 = 1_u64 << f64::MANTISSA_DIGITS;

/// Maximum quota or burst capacity (`i64::MAX`) portable across persistent backends.
pub const MAX_LIMIT: u64 = i64::MAX as u64;

/// Maximum whole-millisecond policy duration portable across backend time representations.
pub const MAX_WINDOW_MILLIS: u64 = MAX_EXACT_DOUBLE_INTEGER / 1_000;

/// Largest policy duration supported by built-in policies.
pub const MAX_WINDOW: Duration = Duration::from_millis(MAX_WINDOW_MILLIS);

/// Non-zero quota or burst capacity bounded by [`MAX_LIMIT`], safe for signed 64-bit storage.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Capacity(NonZeroU64);

impl Capacity {
    /// The largest portable capacity, [`MAX_LIMIT`].
    pub const MAX: Self = Self(NonZeroU64::new(MAX_LIMIT).expect("MAX_LIMIT is nonzero"));

    /// Validates a capacity in `1..=MAX_LIMIT`.
    ///
    /// # Errors
    ///
    /// Returns [`CapacityError::Zero`] or [`CapacityError::TooLarge`] when out of range.
    pub const fn new(value: u64) -> Result<Self, CapacityError> {
        match NonZeroU64::new(value) {
            None => Err(CapacityError::Zero),
            Some(_) if value > MAX_LIMIT => Err(CapacityError::TooLarge {
                actual: value,
                maximum: MAX_LIMIT,
            }),
            Some(value) => Ok(Self(value)),
        }
    }

    /// Returns the capacity as a plain integer.
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// Returns the capacity as an exact `i64` (guaranteed since `self <=` [`MAX_LIMIT`]).
    ///
    /// ```
    /// # use runlimit_core::{Capacity, MAX_LIMIT};
    /// assert_eq!(Capacity::MAX.get_i64(), i64::MAX);
    /// assert_eq!(Capacity::new(8).unwrap().get_i64(), 8);
    /// ```
    pub const fn get_i64(self) -> i64 {
        // `MAX_LIMIT` is `i64::MAX`, checked below at compile time.
        self.0.get().cast_signed()
    }
}

const _: () = assert!(MAX_LIMIT == i64::MAX.cast_unsigned());

impl fmt::Display for Capacity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl From<Capacity> for u64 {
    fn from(capacity: Capacity) -> Self {
        capacity.get()
    }
}

/// An invalid quota or immediate capacity.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum CapacityError {
    /// The capacity was zero.
    #[error("capacity must be greater than zero")]
    Zero,
    /// The capacity exceeded the portable backend maximum.
    #[error("capacity {actual} exceeds portable maximum {maximum}")]
    TooLarge {
        /// Supplied capacity.
        actual: u64,
        /// Largest capacity supported by every backend.
        maximum: u64,
    },
}

/// Non-zero, whole-millisecond replenishment period bounded by [`MAX_WINDOW`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct QuotaPeriod(NonZeroU64);

impl QuotaPeriod {
    /// The longest portable period, [`MAX_WINDOW`].
    pub const MAX: Self = Self(NonZeroU64::new(MAX_WINDOW_MILLIS).expect("MAX_WINDOW is nonzero"));

    /// Validates a replenishment period.
    ///
    /// # Errors
    ///
    /// Errors if zero, sub-millisecond, or greater than [`MAX_WINDOW`].
    pub fn new(period: Duration) -> Result<Self, QuotaPeriodError> {
        if period.is_zero() {
            return Err(QuotaPeriodError::Zero);
        }
        if !period.subsec_nanos().is_multiple_of(1_000_000) {
            return Err(QuotaPeriodError::NotWholeMilliseconds);
        }
        if period > MAX_WINDOW {
            return Err(QuotaPeriodError::TooLarge {
                actual: period,
                maximum: MAX_WINDOW,
            });
        }

        let millis = u64::try_from(period.as_millis()).map_err(|_| QuotaPeriodError::TooLarge {
            actual: period,
            maximum: MAX_WINDOW,
        })?;
        NonZeroU64::new(millis)
            .map(Self)
            .ok_or(QuotaPeriodError::Zero)
    }

    /// Returns the period as a duration.
    pub const fn duration(self) -> Duration {
        Duration::from_millis(self.0.get())
    }

    /// Returns the period as an exact, nonzero millisecond count.
    pub const fn millis(self) -> u64 {
        self.0.get()
    }

    /// Returns the whole-millisecond period as an exact `i64` (bounded by [`MAX_WINDOW`]).
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use runlimit_core::QuotaPeriod;
    /// let period = QuotaPeriod::new(Duration::from_secs(60)).unwrap();
    /// assert_eq!(period.millis_i64(), 60_000);
    /// ```
    pub const fn millis_i64(self) -> i64 {
        // Bounded by `MAX_WINDOW_MILLIS`, checked below at compile time.
        self.0.get().cast_signed()
    }

    pub(crate) fn scaled(self, factor: NonZeroU64, cap: Self) -> Self {
        Self(self.0.saturating_mul(factor).min(cap.0))
    }
}

const _: () = assert!(MAX_WINDOW_MILLIS.checked_mul(1_000).is_some());
const _: () = assert!(MAX_WINDOW_MILLIS * 1_000 <= i64::MAX.cast_unsigned());

impl From<QuotaPeriod> for Duration {
    fn from(period: QuotaPeriod) -> Self {
        period.duration()
    }
}

/// An invalid replenishment period.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum QuotaPeriodError {
    /// The period was zero.
    #[error("period must be greater than zero")]
    Zero,
    /// The period had finer precision than a whole millisecond.
    #[error("period must be an exact whole number of milliseconds")]
    NotWholeMilliseconds,
    /// The period exceeded the portable backend maximum.
    #[error("period {actual:?} exceeds portable maximum {maximum:?}")]
    TooLarge {
        /// Supplied period.
        actual: Duration,
        /// Largest period supported by every backend.
        maximum: Duration,
    },
}

/// Whether quota exhaustion is enforced or shadow-reported.
/// Excluded from policy fingerprints so [`QuotaMode::Shadow`] warms [`QuotaMode::Enforce`].
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize, serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum QuotaMode {
    /// Quota exhaustion denies the operation.
    #[default]
    Enforce,
    /// Quota exhaustion is reported but permits the operation to proceed.
    Shadow,
}

/// Backend-independent policy metadata with pre-validated non-zero capacities and periods.
/// Backends constrain their algorithm via [`crate::Limiter::Policy`].
pub trait RateLimitPolicy: fmt::Debug + Send + Sync {
    /// Returns the application-defined policy identifier.
    fn id(&self) -> &PolicyId;

    /// Returns the application-defined policy scope.
    fn scope(&self) -> &ScopeId;

    /// Returns the quota replenished during [`Self::quota_period`].
    fn quota(&self) -> Capacity;

    /// Returns the period during which [`Self::quota`] is replenished.
    fn quota_period(&self) -> QuotaPeriod;

    /// Returns the largest single cost and maximum immediately available
    /// allowance supported by this policy.
    fn capacity(&self) -> Capacity;

    /// Returns the deterministic storage-key fingerprint.
    fn fingerprint(&self) -> PolicyFingerprint;

    /// Returns whether quota exhaustion is enforced or shadowed.
    fn quota_mode(&self) -> QuotaMode;
}

/// Stable deterministic digest of a policy's storage-relevant fields used in counter keys.
/// Pinned by protocol tests; deliberately omits Serde serialization.
#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PolicyFingerprint([u8; 32]);

impl PolicyFingerprint {
    /// Wraps an already domain-separated digest for custom [`RateLimitPolicy`] implementations.
    /// Must hash algorithm identity and storage-relevant fields, excluding [`QuotaMode`].
    pub const fn from_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// Returns the 32-byte SHA-256 fingerprint.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Consumes the value and returns the 32-byte SHA-256 fingerprint.
    pub const fn into_bytes(self) -> [u8; 32] {
        self.0
    }
}

impl fmt::Debug for PolicyFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PolicyFingerprint(")?;
        write_hex(formatter, &self.0)?;
        formatter.write_str(")")
    }
}

impl fmt::Display for PolicyFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(formatter, &self.0)
    }
}

fn write_hex(formatter: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    for byte in bytes {
        write!(formatter, "{byte:02x}")?;
    }
    Ok(())
}

/// Anchored fixed-window policy starting on the first allowed check (millisecond precision).
/// With `serde`, recomputes fingerprint on deserialize; omitted `quota_mode` enforces.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct FixedWindowPolicy {
    id: PolicyId,
    scope: ScopeId,
    limit: Capacity,
    window: QuotaPeriod,
    fingerprint: PolicyFingerprint,
    quota_mode: QuotaMode,
}

impl FixedWindowPolicy {
    /// Validates and constructs an anchored fixed-window policy.
    ///
    /// # Errors
    ///
    /// Errors if `limit` exceeds `1..=`[`MAX_LIMIT`] or `window` is invalid for [`MAX_WINDOW`].
    pub fn new(
        id: PolicyId,
        scope: ScopeId,
        limit: u64,
        window: Duration,
    ) -> Result<Self, PolicyError> {
        let limit = Capacity::new(limit).map_err(|error| match error {
            CapacityError::Zero => PolicyError::ZeroLimit,
            CapacityError::TooLarge { actual, maximum } => {
                PolicyError::LimitTooLarge { actual, maximum }
            }
        })?;
        let window = QuotaPeriod::new(window).map_err(|error| match error {
            QuotaPeriodError::Zero => PolicyError::ZeroWindow,
            QuotaPeriodError::NotWholeMilliseconds => PolicyError::WindowNotWholeMilliseconds,
            QuotaPeriodError::TooLarge { actual, maximum } => {
                PolicyError::WindowTooLarge { actual, maximum }
            }
        })?;
        let fingerprint = fingerprint(&id, &scope, limit, window);

        Ok(Self {
            id,
            scope,
            limit,
            window,
            fingerprint,
            quota_mode: QuotaMode::Enforce,
        })
    }

    /// Returns this policy with `quota_mode` updated (fingerprint is unchanged).
    #[must_use]
    pub const fn with_quota_mode(mut self, quota_mode: QuotaMode) -> Self {
        self.quota_mode = quota_mode;
        self
    }

    /// Returns the application-defined policy identifier.
    pub const fn id(&self) -> &PolicyId {
        &self.id
    }

    /// Returns the application-defined policy scope.
    pub const fn scope(&self) -> &ScopeId {
        &self.scope
    }

    /// Returns the maximum cost allowed during one window.
    pub const fn limit(&self) -> Capacity {
        self.limit
    }

    /// Returns the anchored window duration.
    pub const fn window(&self) -> QuotaPeriod {
        self.window
    }

    /// Returns the deterministic configuration fingerprint.
    pub const fn fingerprint(&self) -> PolicyFingerprint {
        self.fingerprint
    }

    /// Returns whether quota exhaustion is enforced or shadowed.
    pub const fn quota_mode(&self) -> QuotaMode {
        self.quota_mode
    }
}

impl RateLimitPolicy for FixedWindowPolicy {
    fn id(&self) -> &PolicyId {
        self.id()
    }

    fn scope(&self) -> &ScopeId {
        self.scope()
    }

    fn quota(&self) -> Capacity {
        self.limit()
    }

    fn quota_period(&self) -> QuotaPeriod {
        self.window()
    }

    fn capacity(&self) -> Capacity {
        self.limit()
    }

    fn fingerprint(&self) -> PolicyFingerprint {
        self.fingerprint()
    }

    fn quota_mode(&self) -> QuotaMode {
        self.quota_mode()
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct FixedWindowPolicyRef<'a> {
    id: &'a PolicyId,
    scope: &'a ScopeId,
    limit: u64,
    window_millis: u64,
    quota_mode: QuotaMode,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FixedWindowPolicyWire {
    id: PolicyId,
    scope: ScopeId,
    limit: u64,
    window_millis: u64,
    #[serde(default)]
    quota_mode: QuotaMode,
}

#[cfg(feature = "serde")]
impl serde::Serialize for FixedWindowPolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serde::Serialize::serialize(
            &FixedWindowPolicyRef {
                id: self.id(),
                scope: self.scope(),
                limit: self.limit().get(),
                window_millis: self.window().millis(),
                quota_mode: self.quota_mode(),
            },
            serializer,
        )
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for FixedWindowPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = <FixedWindowPolicyWire as serde::Deserialize>::deserialize(deserializer)?;
        Self::new(
            wire.id,
            wire.scope,
            wire.limit,
            Duration::from_millis(wire.window_millis),
        )
        .map(|policy| policy.with_quota_mode(wire.quota_mode))
        .map_err(serde::de::Error::custom)
    }
}

fn fingerprint(
    id: &PolicyId,
    scope: &ScopeId,
    limit: Capacity,
    window: QuotaPeriod,
) -> PolicyFingerprint {
    let mut digest = Sha256::new();
    digest.update(FIXED_WINDOW_FINGERPRINT_DOMAIN);
    digest.update(id.as_str().as_bytes());
    digest.update([0]);
    digest.update(scope.as_str().as_bytes());
    digest.update([0]);
    digest.update(limit.get().to_be_bytes());
    digest.update(window.millis().to_be_bytes());
    PolicyFingerprint(digest.finalize().into())
}

/// GCRA policy replenishing `quota` units over `period` with an immediate `burst_capacity`.
/// Avoids fixed-window boundary bursts with constant-size per-key state.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct GcraPolicy {
    id: PolicyId,
    scope: ScopeId,
    quota: Capacity,
    period: QuotaPeriod,
    burst_capacity: Capacity,
    fingerprint: PolicyFingerprint,
    quota_mode: QuotaMode,
}

impl GcraPolicy {
    /// Validates and constructs a GCRA policy.
    ///
    /// # Errors
    ///
    /// Errors if `quota`/`burst_capacity` is outside `1..=`[`MAX_LIMIT`] or `period` is invalid.
    pub fn new(
        id: PolicyId,
        scope: ScopeId,
        quota: u64,
        period: Duration,
        burst_capacity: u64,
    ) -> Result<Self, GcraPolicyError> {
        let quota = Capacity::new(quota).map_err(|error| match error {
            CapacityError::Zero => GcraPolicyError::ZeroQuota,
            CapacityError::TooLarge { actual, maximum } => {
                GcraPolicyError::QuotaTooLarge { actual, maximum }
            }
        })?;
        let burst_capacity = Capacity::new(burst_capacity).map_err(|error| match error {
            CapacityError::Zero => GcraPolicyError::ZeroBurstCapacity,
            CapacityError::TooLarge { actual, maximum } => {
                GcraPolicyError::BurstCapacityTooLarge { actual, maximum }
            }
        })?;
        let period = QuotaPeriod::new(period).map_err(|error| match error {
            QuotaPeriodError::Zero => GcraPolicyError::ZeroPeriod,
            QuotaPeriodError::NotWholeMilliseconds => GcraPolicyError::PeriodNotWholeMilliseconds,
            QuotaPeriodError::TooLarge { actual, maximum } => {
                GcraPolicyError::PeriodTooLarge { actual, maximum }
            }
        })?;
        let full_refill_millis = div_ceil_u128(
            u128::from(burst_capacity.get()) * u128::from(period.millis()),
            u128::from(quota.get()),
        );
        if full_refill_millis > u128::from(MAX_WINDOW_MILLIS) {
            return Err(GcraPolicyError::RefillDurationTooLarge {
                actual_millis: full_refill_millis,
                maximum_millis: MAX_WINDOW_MILLIS,
            });
        }
        let fingerprint = gcra_fingerprint(&id, &scope, quota, period, burst_capacity);

        Ok(Self {
            id,
            scope,
            quota,
            period,
            burst_capacity,
            fingerprint,
            quota_mode: QuotaMode::Enforce,
        })
    }

    /// Returns this policy with the requested quota deployment mode.
    #[must_use]
    pub const fn with_quota_mode(mut self, quota_mode: QuotaMode) -> Self {
        self.quota_mode = quota_mode;
        self
    }

    /// Returns the application-defined policy identifier.
    pub const fn id(&self) -> &PolicyId {
        &self.id
    }

    /// Returns the application-defined policy scope.
    pub const fn scope(&self) -> &ScopeId {
        &self.scope
    }

    /// Returns the number of units replenished during one period.
    pub const fn quota(&self) -> Capacity {
        self.quota
    }

    /// Returns the replenishment period.
    pub const fn period(&self) -> QuotaPeriod {
        self.period
    }

    /// Returns the maximum immediately available allowance.
    pub const fn burst_capacity(&self) -> Capacity {
        self.burst_capacity
    }

    /// Returns the deterministic configuration fingerprint.
    pub const fn fingerprint(&self) -> PolicyFingerprint {
        self.fingerprint
    }

    /// Returns whether quota exhaustion is enforced or shadowed.
    pub const fn quota_mode(&self) -> QuotaMode {
        self.quota_mode
    }
}

impl RateLimitPolicy for GcraPolicy {
    fn id(&self) -> &PolicyId {
        self.id()
    }

    fn scope(&self) -> &ScopeId {
        self.scope()
    }

    fn quota(&self) -> Capacity {
        self.quota()
    }

    fn quota_period(&self) -> QuotaPeriod {
        self.period()
    }

    fn capacity(&self) -> Capacity {
        self.burst_capacity()
    }

    fn fingerprint(&self) -> PolicyFingerprint {
        self.fingerprint()
    }

    fn quota_mode(&self) -> QuotaMode {
        self.quota_mode()
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct GcraPolicyRef<'a> {
    id: &'a PolicyId,
    scope: &'a ScopeId,
    quota: u64,
    period_millis: u64,
    burst_capacity: u64,
    quota_mode: QuotaMode,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GcraPolicyWire {
    id: PolicyId,
    scope: ScopeId,
    quota: u64,
    period_millis: u64,
    burst_capacity: u64,
    #[serde(default)]
    quota_mode: QuotaMode,
}

#[cfg(feature = "serde")]
impl serde::Serialize for GcraPolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serde::Serialize::serialize(
            &GcraPolicyRef {
                id: self.id(),
                scope: self.scope(),
                quota: self.quota().get(),
                period_millis: self.period().millis(),
                burst_capacity: self.burst_capacity().get(),
                quota_mode: self.quota_mode(),
            },
            serializer,
        )
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for GcraPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = <GcraPolicyWire as serde::Deserialize>::deserialize(deserializer)?;
        Self::new(
            wire.id,
            wire.scope,
            wire.quota,
            Duration::from_millis(wire.period_millis),
            wire.burst_capacity,
        )
        .map(|policy| policy.with_quota_mode(wire.quota_mode))
        .map_err(serde::de::Error::custom)
    }
}

fn gcra_fingerprint(
    id: &PolicyId,
    scope: &ScopeId,
    quota: Capacity,
    period: QuotaPeriod,
    burst_capacity: Capacity,
) -> PolicyFingerprint {
    let mut digest = Sha256::new();
    digest.update(GCRA_FINGERPRINT_DOMAIN);
    digest.update(id.as_str().as_bytes());
    digest.update([0]);
    digest.update(scope.as_str().as_bytes());
    digest.update([0]);
    digest.update(quota.get().to_be_bytes());
    digest.update(period.millis().to_be_bytes());
    digest.update(burst_capacity.get().to_be_bytes());
    PolicyFingerprint(digest.finalize().into())
}

const fn div_ceil_u128(numerator: u128, denominator: u128) -> u128 {
    numerator / denominator
        + if numerator.is_multiple_of(denominator) {
            0
        } else {
            1
        }
}

/// An invalid fixed-window policy configuration.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum PolicyError {
    /// The configured limit was zero.
    #[error("fixed-window limit must be greater than zero")]
    ZeroLimit,
    /// The configured limit exceeded the portable backend maximum.
    #[error("fixed-window limit {actual} exceeds portable maximum {maximum}")]
    LimitTooLarge {
        /// Supplied limit.
        actual: u64,
        /// Largest limit supported by every backend.
        maximum: u64,
    },
    /// The configured window was zero.
    #[error("fixed-window duration must be greater than zero")]
    ZeroWindow,
    /// The configured window had finer precision than a whole millisecond.
    #[error("fixed-window duration must be an exact whole number of milliseconds")]
    WindowNotWholeMilliseconds,
    /// The configured window exceeded the portable backend maximum.
    #[error("fixed-window duration {actual:?} exceeds portable maximum {maximum:?}")]
    WindowTooLarge {
        /// Supplied window.
        actual: Duration,
        /// Largest window supported by every backend.
        maximum: Duration,
    },
}

/// An invalid GCRA policy configuration.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum GcraPolicyError {
    /// The replenishment quota was zero.
    #[error("GCRA quota must be greater than zero")]
    ZeroQuota,
    /// The replenishment quota exceeded the portable backend maximum.
    #[error("GCRA quota {actual} exceeds portable maximum {maximum}")]
    QuotaTooLarge {
        /// Supplied quota.
        actual: u64,
        /// Largest quota supported by every backend.
        maximum: u64,
    },
    /// The burst capacity was zero.
    #[error("GCRA burst capacity must be greater than zero")]
    ZeroBurstCapacity,
    /// The burst capacity exceeded the portable backend maximum.
    #[error("GCRA burst capacity {actual} exceeds portable maximum {maximum}")]
    BurstCapacityTooLarge {
        /// Supplied burst capacity.
        actual: u64,
        /// Largest burst capacity supported by every backend.
        maximum: u64,
    },
    /// The replenishment period was zero.
    #[error("GCRA period must be greater than zero")]
    ZeroPeriod,
    /// The replenishment period had finer precision than a millisecond.
    #[error("GCRA period must be an exact whole number of milliseconds")]
    PeriodNotWholeMilliseconds,
    /// The replenishment period exceeded the portable backend maximum.
    #[error("GCRA period {actual:?} exceeds portable maximum {maximum:?}")]
    PeriodTooLarge {
        /// Supplied period.
        actual: Duration,
        /// Largest supported period.
        maximum: Duration,
    },
    /// Filling the complete burst would take longer than the portable maximum.
    #[error(
        "GCRA full-refill duration {actual_millis}ms exceeds portable maximum {maximum_millis}ms"
    )]
    RefillDurationTooLarge {
        /// Computed full-refill duration in milliseconds.
        actual_millis: u128,
        /// Largest supported full-refill duration in milliseconds.
        maximum_millis: u64,
    },
}

#[cfg(test)]
mod tests;
