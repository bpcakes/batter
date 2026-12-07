use crate::{ConfigurationError, validation};
use std::time::Duration;

/// Validated policy for when a periodic component acknowledges registered startup.
/// Acknowledging immediately marks the loop initialized, not maintenance success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeriodicStartup {
    allowance: Option<Duration>,
}

impl PeriodicStartup {
    /// Acknowledge once the loop itself is initialized.
    pub fn immediate() -> Self {
        Self { allowance: None }
    }

    /// Acknowledge after the first successful run within a positive total `allowance`.
    /// Measured from first live execution including retries/waits; expiry initiates drain.
    pub fn after_first_success(allowance: Duration) -> Result<Self, ConfigurationError> {
        validation::positive(allowance, "periodic initialization allowance")?;
        Ok(Self {
            allowance: Some(allowance),
        })
    }

    /// Total initialization allowance, or `None` for immediate acknowledgement.
    pub fn initialization_allowance(self) -> Option<Duration> {
        self.allowance
    }
}

/// Library-owned stopping class for a periodic component, required by [`PeriodicPolicy::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeriodicShutdown {
    /// Stop admitting runs and destroy an active run when the process drains.
    StopAtDrain,
    /// Keep running bounded work during drain while direct components, finite work, or
    /// settlement still need it, up to the global forced-cancellation boundary.
    SupportThroughDrain,
}

/// Validated periodic schedule, per-run budget, startup, and shutdown policy.
/// Invocations remain serial even when the run budget exceeds the interval.
///
/// ```
/// use batter_core::periodic::{PeriodicPolicy, PeriodicShutdown, PeriodicStartup};
/// use std::time::Duration;
///
/// let policy = PeriodicPolicy::new(
///     Duration::from_secs(30),
///     Duration::from_secs(45),
///     PeriodicStartup::immediate(),
///     PeriodicShutdown::StopAtDrain,
/// )?;
/// assert_eq!(policy.interval(), Duration::from_secs(30));
/// assert!(policy.run_budget() > policy.interval());
/// # Ok::<(), batter_core::ConfigurationError>(())
/// ```
///
/// ```
/// use batter_core::{ConfigurationError, periodic::{PeriodicPolicy, PeriodicShutdown, PeriodicStartup}};
/// use std::time::Duration;
///
/// assert_eq!(
///     PeriodicPolicy::new(
///         Duration::ZERO,
///         Duration::from_secs(1),
///         PeriodicStartup::immediate(),
///         PeriodicShutdown::StopAtDrain,
///     ),
///     Err(ConfigurationError::Zero("periodic interval")),
/// );
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeriodicPolicy {
    interval: Duration,
    run_budget: Duration,
    startup: PeriodicStartup,
    shutdown: PeriodicShutdown,
}

impl PeriodicPolicy {
    /// Validate a positive interval and per-run budget within the runtime's
    /// representable-duration limit.
    pub fn new(
        interval: Duration,
        run_budget: Duration,
        startup: PeriodicStartup,
        shutdown: PeriodicShutdown,
    ) -> Result<Self, ConfigurationError> {
        validation::positive(interval, "periodic interval")?;
        validation::positive(run_budget, "periodic run budget")?;
        Ok(Self {
            interval,
            run_budget,
            startup,
            shutdown,
        })
    }

    /// Fixed interval between invocation starts, with missed ticks skipped.
    pub fn interval(self) -> Duration {
        self.interval
    }

    /// Total budget for one run, measured from its own start.
    pub fn run_budget(self) -> Duration {
        self.run_budget
    }

    /// Selected startup acknowledgement policy.
    pub fn startup(self) -> PeriodicStartup {
        self.startup
    }

    /// Selected library-owned stopping class.
    pub fn shutdown(self) -> PeriodicShutdown {
        self.shutdown
    }
}
