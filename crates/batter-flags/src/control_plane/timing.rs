use std::{sync::Arc, time::Duration};

use batter_core::ConfigurationError;
use batter_flags_core::PrePublication;
use batter_flags_postgres::StoreTiming;

use super::RegisterError;
use crate::last_good::{LastGood, SnapshotDirectory};

const SECOND: Duration = Duration::from_secs(1);

// Reserve time to classify the store result before the periodic driver cancels the run.
pub(crate) const MARGIN: Duration = SECOND;

pub(crate) fn work_deadline(deadline: tokio::time::Instant) -> tokio::time::Instant {
    deadline.checked_sub(MARGIN).unwrap_or(deadline)
}
const LONGEST: Duration = Duration::from_secs(3_600);

/// Poll interval and maximum age for freshness and stale switch rules. Registration requires
/// enough time for one poll interval plus one run budget.
///
/// ```
/// use std::time::Duration;
/// use batter_flags::control_plane::RefreshTiming;
///
/// let timing = RefreshTiming::new(Duration::from_secs(15), Duration::from_secs(60)).unwrap();
/// assert!(RefreshTiming::new(Duration::from_secs(60), Duration::from_secs(15)).is_err());
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RefreshTiming {
    poll_interval: Duration,
    maximum_age: Duration,
}

impl RefreshTiming {
    /// Validates the cadence: both nonzero, at most an hour, and the maximum
    /// age at least the poll interval.
    pub fn new(poll_interval: Duration, maximum_age: Duration) -> Result<Self, ConfigurationError> {
        for (value, name) in [
            (poll_interval, "flags poll interval"),
            (maximum_age, "flags maximum age"),
        ] {
            if value.is_zero() {
                return Err(ConfigurationError::Zero(name));
            }
            if value > LONGEST {
                return Err(ConfigurationError::TooLarge(name));
            }
        }
        if maximum_age < poll_interval {
            return Err(ConfigurationError::TooLarge("flags poll interval"));
        }
        Ok(Self {
            poll_interval,
            maximum_age,
        })
    }

    /// How often the loader reads.
    pub fn poll_interval(self) -> Duration {
        self.poll_interval
    }

    /// How long a confirmed read keeps views fresh.
    pub fn maximum_age(self) -> Duration {
        self.maximum_age
    }
}

/// Controls readiness and serving before the first publication. Jobs under a switch gate defer
/// and periodic gates skip. A last-good directory belongs to a single registration.
///
/// ```compile_fail,E0599
/// fn twice(policy: batter_flags::control_plane::LoadPolicy) {
///     let _copy = policy.clone();
/// }
/// ```
#[derive(Debug)]
pub struct LoadPolicy {
    policy: Policy,
    last_good: LastGood,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Policy {
    UnreadyUntilLoaded {
        timing: RefreshTiming,
        allowance: Duration,
    },
    StartOnDefaults {
        timing: RefreshTiming,
    },
}

impl LoadPolicy {
    /// Requires publication from the store before readiness and drains on expiry. Earlier
    /// decisions report `provider_not_ready`. The allowance must fit an initial attempt and one
    /// retry.
    pub fn unready_until_loaded(timing: RefreshTiming, allowance: Duration) -> Self {
        Self {
            policy: Policy::UnreadyUntilLoaded { timing, allowance },
            last_good: LastGood::Off,
        }
    }

    /// Allows readiness after one bounded attempt even if it fails. Until publication,
    /// decisions serve the declared base with reason `default`.
    pub fn start_on_defaults(timing: RefreshTiming) -> Self {
        Self {
            policy: Policy::StartOnDefaults { timing },
            last_good: LastGood::Off,
        }
    }

    /// Restores a usable file before startup, including engaged switches. The file ages from
    /// registration and cannot satisfy `unready_until_loaded`. Each run gains a two-second file
    /// budget.
    pub fn with_last_good(self, directory: SnapshotDirectory) -> Self {
        Self {
            last_good: LastGood::File(Arc::new(directory)),
            ..self
        }
    }

    pub(crate) fn last_good(&self) -> &LastGood {
        &self.last_good
    }

    pub(crate) fn timing(&self) -> RefreshTiming {
        match self.policy {
            Policy::UnreadyUntilLoaded { timing, .. } | Policy::StartOnDefaults { timing } => {
                timing
            }
        }
    }

    pub(crate) fn pre_publication(&self) -> PrePublication {
        match self.policy {
            Policy::UnreadyUntilLoaded { .. } => PrePublication::Unready,
            Policy::StartOnDefaults { .. } => PrePublication::ServeDefaults,
        }
    }

    pub(crate) fn startup(&self, budgets: Budgets) -> Result<Startup, RegisterError> {
        let timing = self.timing();
        let minimum_age = timing.poll_interval + budgets.refresh;
        if timing.maximum_age < minimum_age {
            return Err(RegisterError::MaximumAgeTooShort {
                minimum: minimum_age,
            });
        }
        match self.policy {
            Policy::StartOnDefaults { .. } => Ok(Startup {
                first_failure: FirstFailure::Tolerated,
                allowance: budgets.refresh + SECOND,
            }),
            Policy::UnreadyUntilLoaded { allowance, .. } => {
                let minimum = if budgets.refresh < timing.poll_interval {
                    timing.poll_interval + budgets.refresh
                } else {
                    timing.poll_interval + budgets.refresh * 2
                };
                if allowance < minimum {
                    return Err(RegisterError::AllowanceTooShort { minimum });
                }
                Ok(Startup {
                    first_failure: FirstFailure::Recoverable,
                    allowance,
                })
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FirstFailure {
    Tolerated,
    Recoverable,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Startup {
    pub(crate) first_failure: FirstFailure,
    pub(crate) allowance: Duration,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Budgets {
    pub(crate) refresh: Duration,
    pub(crate) presence: Duration,
    pub(crate) prune: Duration,
}

pub(crate) const FILE_SUBDEADLINE: Duration = Duration::from_secs(2);

impl Budgets {
    pub(crate) fn for_policy(timing: StoreTiming, policy: &LoadPolicy) -> Self {
        let budgets = Self::of(timing);
        match policy.last_good {
            LastGood::Off => budgets,
            LastGood::File(_) => Self {
                refresh: budgets.refresh + FILE_SUBDEADLINE,
                ..budgets
            },
        }
    }

    pub(crate) fn of(timing: StoreTiming) -> Self {
        let statements = |count: u32| timing.acquire() + timing.statement() * count + MARGIN;
        Self {
            refresh: statements(2),
            presence: statements(7),
            prune: statements(3),
        }
    }
}
