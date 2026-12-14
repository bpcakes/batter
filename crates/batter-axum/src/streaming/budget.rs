use batter_core::ConfigurationError;
use std::time::Duration;
use tokio::time::Instant;

/// Validated `total` and `idle` bounds for one owned streaming response body. Reaching either
/// bound ends the body with an error on its next poll.
///
/// ```
/// use batter_axum::BodyBudget;
/// use std::time::Duration;
///
/// let budget = BodyBudget::new(Duration::from_secs(3600), Duration::from_secs(30))?;
/// assert_eq!(budget.total(), Duration::from_secs(3600));
/// assert_eq!(budget.idle(), Duration::from_secs(30));
/// // A wait that could never expire before the total is a configuration error.
/// assert!(BodyBudget::new(Duration::from_secs(1), Duration::from_secs(2)).is_err());
/// assert!(BodyBudget::new(Duration::from_secs(1), Duration::from_secs(1)).is_err());
/// assert!(BodyBudget::new(Duration::ZERO, Duration::ZERO).is_err());
/// # Ok::<(), batter_core::ConfigurationError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyBudget {
    total: Duration,
    idle: Duration,
}

impl BodyBudget {
    /// Validate positive `total` (at most 365 days, representable as a Tokio deadline) and `idle`
    /// shorter than `total`; rejects larger totals with [`ConfigurationError::TooLarge`].
    pub fn new(total: Duration, idle: Duration) -> Result<Self, ConfigurationError> {
        const TOTAL: &str = "HTTP body total budget";
        const IDLE: &str = "HTTP body idle budget";
        if total.is_zero() {
            return Err(ConfigurationError::Zero(TOTAL));
        }
        if idle.is_zero() {
            return Err(ConfigurationError::Zero(IDLE));
        }
        if total > Duration::from_secs(365 * 24 * 60 * 60)
            || Instant::now().checked_add(total).is_none()
        {
            return Err(ConfigurationError::TooLarge(TOTAL));
        }
        if idle >= total {
            return Err(ConfigurationError::TooLarge(IDLE));
        }
        Ok(Self { total, idle })
    }

    /// The validated bound on the whole body.
    pub const fn total(self) -> Duration {
        self.total
    }

    /// The validated bound on each wait for the next frame.
    pub const fn idle(self) -> Duration {
        self.idle
    }
}
