//! PostgreSQL limiters with bounded `cleanup_expired` registered via [`register_in`].
//! Runs serially under the limiter's login using [`crate::grants`]; failures are recoverable
//! and never trigger process drain. Pools and migrations remain caller-owned.
//!
//! ```no_run
//! use batter_core::{
//!     BoxError,
//!     periodic::{PeriodicShutdown, PeriodicStartup},
//!     startup::ProtectedStartupScope,
//! };
//! use batter_runlimit::{
//!     Quota,
//!     maintenance::{ExpiryMaintenance, MaintainedLimiter, register_in},
//!     postgres::{PostgresLimiter, PostgresSchema},
//! };
//! use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
//! use std::{num::NonZeroU32, time::Duration};
//!
//! const ROWS_PER_RUN: NonZeroU32 = NonZeroU32::new(1_000).unwrap();
//!
//! async fn quota(
//!     scope: &mut ProtectedStartupScope,
//!     connect: PgConnectOptions,
//! ) -> Result<Quota<MaintainedLimiter<PostgresLimiter>>, BoxError> {
//!     let login = connect.get_username();
//!     let profile = batter_sqlx::PgSessionProfile::new(
//!         login,
//!         login,
//!         vec!["public".into()],
//!         batter_sqlx::PgSessionTimeouts::disabled(),
//!     )?;
//!     // The pool's finalizer runs only after maintenance has stopped.
//!     let pool = batter_sqlx::pool_in(
//!         scope.reserve_cleanup("quota.pool")?,
//!         PgPoolOptions::new().max_connections(4),
//!         connect,
//!         profile,
//!     )?;
//!     let schema = PostgresSchema::new(pool.profile().schema())?;
//!     let limiter = PostgresLimiter::new(pool.pool().clone(), schema);
//!     limiter.migrate().await?;
//!     let limiter = register_in(
//!         scope,
//!         "quota.maintenance",
//!         limiter,
//!         ExpiryMaintenance::new(
//!             Duration::from_secs(30),
//!             ROWS_PER_RUN,
//!             PeriodicStartup::after_first_success(Duration::from_secs(30))?,
//!             PeriodicShutdown::StopAtDrain,
//!         )?,
//!     )?;
//!     Ok(Quota::new(limiter))
//! }
//! ```

use batter_core::{
    ConfigurationError, RegistrationError,
    periodic::{
        PeriodicFailure, PeriodicPolicy, PeriodicReader, PeriodicShutdown, PeriodicStartup,
        register_periodic_in,
    },
    registration::RegistrationTarget,
};
use runlimit_core::{BatchDecision, Check, Decision, Limiter};
use runlimit_postgres::{MaintenanceError, PostgresConfig, PostgresGcraLimiter, PostgresLimiter};
use std::{fmt, future::Future, num::NonZeroU32, time::Duration};

const NATIVE_CLASSIFICATION_MARGIN: Duration = Duration::from_secs(1);

/// Validated periodic cleanup schedule for a maintained PostgreSQL limiter.
/// Follows [`PeriodicPolicy`] semantics with a nonzero row bound and budget derived by
/// [`register_in`].
///
/// ```
/// use batter_core::{
///     ConfigurationError,
///     periodic::{PeriodicShutdown, PeriodicStartup},
/// };
/// use batter_runlimit::maintenance::ExpiryMaintenance;
/// use std::{num::NonZeroU32, time::Duration};
///
/// let rows = NonZeroU32::new(500).ok_or("nonzero")?;
/// let maintenance = ExpiryMaintenance::new(
///     Duration::from_secs(30),
///     rows,
///     PeriodicStartup::immediate(),
///     PeriodicShutdown::StopAtDrain,
/// )?;
/// assert_eq!(maintenance.maximum_rows(), rows);
///
/// // A zero interval is rejected before registration, not at the first tick.
/// assert_eq!(
///     ExpiryMaintenance::new(
///         Duration::ZERO,
///         rows,
///         PeriodicStartup::immediate(),
///         PeriodicShutdown::StopAtDrain,
///     ),
///     Err(ConfigurationError::Zero("periodic interval")),
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpiryMaintenance {
    interval: Duration,
    maximum_rows: NonZeroU32,
    startup: PeriodicStartup,
    shutdown: PeriodicShutdown,
}

impl ExpiryMaintenance {
    /// Validate a cleanup schedule. Returns [`ConfigurationError`] as [`PeriodicPolicy::new`] does
    /// for a zero or unrepresentable interval.
    pub fn new(
        interval: Duration,
        maximum_rows: NonZeroU32,
        startup: PeriodicStartup,
        shutdown: PeriodicShutdown,
    ) -> Result<Self, ConfigurationError> {
        // The interval doubles as a placeholder budget: this applies exactly the
        // validation registration later repeats with the derived budget.
        PeriodicPolicy::new(interval, interval, startup, shutdown)?;
        Ok(Self {
            interval,
            maximum_rows,
            startup,
            shutdown,
        })
    }

    /// Fixed interval between cleanup starts, with missed ticks skipped.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Most expired rows one run may delete.
    pub fn maximum_rows(&self) -> NonZeroU32 {
        self.maximum_rows
    }

    /// Selected startup acknowledgement policy.
    pub fn startup(&self) -> PeriodicStartup {
        self.startup
    }

    /// Selected library-owned stopping class.
    pub fn shutdown(&self) -> PeriodicShutdown {
        self.shutdown
    }

    fn policy(&self, config: PostgresConfig) -> PeriodicPolicy {
        let budget = config.pool_acquire_timeout()
            + config.operation_timeout()
            + NATIVE_CLASSIFICATION_MARGIN;
        PeriodicPolicy::new(self.interval, budget, self.startup, self.shutdown)
            .expect("a validated interval and a native budget of at most two minutes are valid")
    }
}

mod private {
    use runlimit_postgres::{MaintenanceError, PostgresConfig};
    use std::future::Future;

    pub trait Sealed {
        fn native_config(&self) -> PostgresConfig;

        fn cleanup(
            &self,
            maximum_rows: u32,
        ) -> impl Future<Output = Result<u64, MaintenanceError>> + Send;
    }
}

/// Sealed marker for native PostgreSQL limiters accepted by [`register_in`].
pub trait ExpiringStore: private::Sealed + Limiter + Clone + 'static {}

impl private::Sealed for PostgresLimiter {
    fn native_config(&self) -> PostgresConfig {
        self.config()
    }

    fn cleanup(
        &self,
        maximum_rows: u32,
    ) -> impl Future<Output = Result<u64, MaintenanceError>> + Send {
        PostgresLimiter::cleanup_expired(self, maximum_rows)
    }
}

impl ExpiringStore for PostgresLimiter {}

impl private::Sealed for PostgresGcraLimiter {
    fn native_config(&self) -> PostgresConfig {
        self.config()
    }

    fn cleanup(
        &self,
        maximum_rows: u32,
    ) -> impl Future<Output = Result<u64, MaintenanceError>> + Send {
        PostgresGcraLimiter::cleanup_expired(self, maximum_rows)
    }
}

impl ExpiringStore for PostgresGcraLimiter {}

/// PostgreSQL limiter constructed by [`register_in`] with registered periodic cleanup.
/// Delegates [`runlimit_core::Limiter`] checks; inspect [`Self::maintenance`] for run status.
#[derive(Clone)]
pub struct MaintainedLimiter<L> {
    limiter: L,
    maintenance: PeriodicReader,
}

impl<L> MaintainedLimiter<L> {
    /// Read-only handle to the registered cleanup schedule's run evidence.
    pub fn maintenance(&self) -> &PeriodicReader {
        &self.maintenance
    }
}

impl<L: fmt::Debug> fmt::Debug for MaintainedLimiter<L> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MaintainedLimiter")
            .field("limiter", &self.limiter)
            .finish_non_exhaustive()
    }
}

impl<L: Limiter> Limiter for MaintainedLimiter<L> {
    type Policy = L::Policy;
    type CheckError = L::CheckError;
    type CheckAllError = L::CheckAllError;

    fn check(
        &self,
        check: &Check<'_, Self::Policy>,
    ) -> impl Future<Output = Result<Decision, Self::CheckError>> + Send {
        self.limiter.check(check)
    }

    fn check_all(
        &self,
        checks: &[Check<'_, Self::Policy>],
    ) -> impl Future<Output = Result<BatchDecision, Self::CheckAllError>> + Send {
        self.limiter.check_all(checks)
    }
}

/// Inertly validate and register expiry cleanup for a PostgreSQL limiter, consuming it.
/// Returns [`RegistrationError`] on invalid or duplicate names (same as
/// [`register_periodic_in`]).
///
/// ```
/// use batter_core::{
///     cleanup::CleanupBudget,
///     lifecycle::{ShutdownBudget, Supervisor},
///     periodic::{PeriodicShutdown, PeriodicStartup},
/// };
/// use batter_runlimit::{
///     Quota,
///     maintenance::{ExpiryMaintenance, register_in},
///     postgres::{PostgresLimiter, PostgresSchema},
/// };
/// use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
/// use std::{num::NonZeroU32, time::Duration};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), batter_core::BoxError> {
/// let second = Duration::from_secs(1);
/// let mut supervisor = Supervisor::new(ShutdownBudget::new(
///     second,
///     second,
///     second,
///     CleanupBudget::new(second, second, second)?,
/// )?);
/// // A lazy pool: registration performs no database work.
/// let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
/// let limiter = register_in(
///     &mut supervisor,
///     "quota.maintenance",
///     PostgresLimiter::new(pool, PostgresSchema::new("public")?),
///     ExpiryMaintenance::new(
///         Duration::from_secs(30),
///         NonZeroU32::new(1_000).ok_or("nonzero")?,
///         PeriodicStartup::immediate(),
///         PeriodicShutdown::StopAtDrain,
///     )?,
/// )?;
/// assert_eq!(limiter.maintenance().snapshot().invocations, 0);
/// let _quota = Quota::new(limiter);
/// # Ok(()) }
/// ```
pub fn register_in<T, L>(
    target: &mut T,
    name: &'static str,
    limiter: L,
    maintenance: ExpiryMaintenance,
) -> Result<MaintainedLimiter<L>, RegistrationError>
where
    T: RegistrationTarget + ?Sized,
    L: ExpiringStore,
{
    let policy = maintenance.policy(limiter.native_config());
    let maximum_rows = maintenance.maximum_rows.get();
    let store = limiter.clone();
    let reader = register_periodic_in(target, name, policy, move |_run| {
        let store = store.clone();
        async move {
            private::Sealed::cleanup(&store, maximum_rows)
                .await
                .map(drop)
                .map_err(PeriodicFailure::recoverable)
        }
    })?;
    Ok(MaintainedLimiter {
        limiter,
        maintenance: reader,
    })
}
