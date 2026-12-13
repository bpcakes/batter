use std::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use batter_core::settings::SecretString;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use super::FixtureError;

static NEXT_PLAN: AtomicU64 = AtomicU64::new(1);

/// Validated pool and standalone-connection capacity declaration for one database lease;
/// `reserved` must cover blockers, observers, and admin connections.
#[derive(Clone)]
pub struct ConnectionPlan {
    pools: Vec<PlannedPool>,
    total: u32,
    id: u64,
}

impl ConnectionPlan {
    /// Declare pools using the lease owner's login and `reserved` standalone capacity;
    /// use [`Self::declare`] for pools with separately provisioned logins.
    pub fn new(pools: Vec<PgPoolOptions>, reserved: u32) -> Result<Self, FixtureError> {
        let mut declaration = Self::declare(reserved);
        for options in pools {
            declaration.pool(PlannedPool::lease_login(options));
        }
        declaration.finish()
    }

    /// Start a multi-login plan declaration; [`PlanDeclaration::pool`] yields a [`PoolKey`] for
    /// unambiguous lookup (capacity rules match [`Self::new`]).
    ///
    /// ```no_run
    /// use batter_core::settings::SecretString;
    /// use batter_sqlx::test_support::{ConnectionPlan, FixtureError, FixtureSuite, PlannedPool};
    /// use sqlx::postgres::PgPoolOptions;
    /// # async fn example(suite: FixtureSuite, role: String, password: SecretString)
    /// # -> Result<(), Box<dyn std::error::Error>> {
    /// // The outer test owner created `role` (LOGIN, fresh password, VALID UNTIL)
    /// // before the run and drops it after inspecting the report.
    /// let run = suite.start(move |scope| Box::pin(async move {
    ///     let mut plan = ConnectionPlan::declare(0);
    ///     let owner = plan.pool(PlannedPool::lease_login(PgPoolOptions::new().max_connections(1)));
    ///     let login = plan.pool(PlannedPool::password_login(
    ///         PgPoolOptions::new().max_connections(1), role.clone(), password));
    ///     let plan = plan.finish()?;
    ///     let db = scope.empty(&plan).await?;
    ///     let (owner, restricted) = (db.pool(owner).unwrap(), db.pool(login).unwrap());
    ///     let session: String = sqlx::query_scalar("SELECT session_user::text")
    ///         .fetch_one(restricted).await.map_err(FixtureError::Observe)?;
    ///     assert_eq!(session, role);
    ///     sqlx::query("CREATE TABLE item (id bigint)")
    ///         .execute(owner).await.map_err(FixtureError::Observe)?;
    ///     let grant: String = sqlx::query_scalar("SELECT format('GRANT SELECT ON item TO %I', $1::text)")
    ///         .bind(&role).fetch_one(owner).await.map_err(FixtureError::Observe)?;
    ///     sqlx::query(sqlx::AssertSqlSafe(grant))
    ///         .execute(owner).await.map_err(FixtureError::Observe)?;
    ///     sqlx::query("SELECT id FROM item")
    ///         .fetch_all(restricted).await.map_err(FixtureError::Observe)?;
    ///     Ok::<_, FixtureError>(())
    /// }));
    /// run.into_report().await?.into_result()?;
    /// # Ok(()) }
    /// ```
    pub fn declare(reserved: u32) -> PlanDeclaration {
        PlanDeclaration {
            id: NEXT_PLAN.fetch_add(1, Ordering::Relaxed),
            pools: Vec::new(),
            reserved,
        }
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    /// Reject a declaration larger than the selected per-database capacity.
    pub fn validate(&self, per_database: u32) -> Result<(), FixtureError> {
        if self.total > per_database {
            Err(FixtureError::InvalidBudget)
        } else {
            Ok(())
        }
    }

    pub(super) fn resolve(
        &self,
        lease_url: &str,
        lease_name: &str,
    ) -> Result<Vec<(PgPoolOptions, PgConnectOptions)>, sqlx::Error> {
        self.resolve_with(lease_url, lease_name, ambient_hostaddr_env())
    }

    fn resolve_with(
        &self,
        lease_url: &str,
        lease_name: &str,
        hostaddr_env: HostAddressEnv,
    ) -> Result<Vec<(PgPoolOptions, PgConnectOptions)>, sqlx::Error> {
        reject_ambient_hostaddr_with(hostaddr_env)?;
        let lease: PgConnectOptions = lease_url.parse()?;
        if lease.get_database() != Some(lease_name) {
            return Err(sqlx::Error::Configuration(Box::new(LeaseDatabaseMismatch)));
        }
        Ok(self
            .pools
            .iter()
            .map(|pool| (pool.options.clone(), pool.login.apply(lease.clone())))
            .collect())
    }
}

#[derive(Clone, Copy)]
pub(super) enum HostAddressEnv {
    Absent,
    Present,
}

fn ambient_hostaddr_env() -> HostAddressEnv {
    if std::env::vars_os().any(|(name, _)| name.as_encoded_bytes() == b"PGHOSTADDR") {
        HostAddressEnv::Present
    } else {
        HostAddressEnv::Absent
    }
}

pub(super) fn reject_ambient_hostaddr() -> Result<(), sqlx::Error> {
    reject_ambient_hostaddr_with(ambient_hostaddr_env())
}

pub(super) fn reject_ambient_hostaddr_with(
    hostaddr_env: HostAddressEnv,
) -> Result<(), sqlx::Error> {
    if matches!(hostaddr_env, HostAddressEnv::Present) {
        return Err(sqlx::Error::Configuration(Box::new(AmbientHostAddress)));
    }
    Ok(())
}

/// An unfinished [`ConnectionPlan`] that hands out a [`PoolKey`] per pool.
#[must_use = "finish the declaration to obtain a ConnectionPlan"]
pub struct PlanDeclaration {
    id: u64,
    pools: Vec<PlannedPool>,
    reserved: u32,
}

impl PlanDeclaration {
    /// Declare one pool and return the key that selects it after acquisition.
    pub fn pool(&mut self, pool: PlannedPool) -> PoolKey {
        self.pools.push(pool);
        PoolKey {
            plan: self.id,
            index: self.pools.len() - 1,
        }
    }

    /// Validate the declaration: at least one pool, a positive maximum for each,
    /// and a checked sum of maxima plus reserved capacity.
    pub fn finish(self) -> Result<ConnectionPlan, FixtureError> {
        let total = self
            .pools
            .iter()
            .try_fold(self.reserved, |total, pool| {
                total.checked_add(pool.options.get_max_connections())
            })
            .ok_or(FixtureError::InvalidBudget)?;
        if self.pools.is_empty()
            || self
                .pools
                .iter()
                .any(|pool| pool.options.get_max_connections() == 0)
        {
            return Err(FixtureError::InvalidBudget);
        }
        Ok(ConnectionPlan {
            pools: self.pools,
            total,
            id: self.id,
        })
    }
}

/// Opaque handle to a pool declared on a `ConnectionPlan`; looking up against another
/// plan returns `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PoolKey {
    plan: u64,
    index: usize,
}

pub(super) fn lookup(pools: &[PgPool], plan: u64, key: PoolKey) -> Option<&PgPool> {
    if key.plan == plan {
        pools.get(key.index)
    } else {
        None
    }
}

/// One declared native pool and its authentication login, bound to the lease server and
/// database. Never `Debug`-format `PgPool::connect_options`, which exposes credentials.
#[derive(Clone)]
pub struct PlannedPool {
    options: PgPoolOptions,
    login: Login,
}

#[derive(Clone)]
enum Login {
    Lease,
    Password {
        username: String,
        password: SecretString,
    },
}

impl Login {
    fn apply(&self, lease: PgConnectOptions) -> PgConnectOptions {
        match self {
            Self::Lease => lease,
            Self::Password { username, password } => {
                lease.username(username).password(password.expose_secret())
            }
        }
    }
}

impl PlannedPool {
    /// Authenticate with the lease URL's own credentials: the harness admin
    /// login that owns the disposable database. `ConnectionPlan::new` uses this.
    pub fn lease_login(options: PgPoolOptions) -> Self {
        Self {
            options,
            login: Login::Lease,
        }
    }

    /// Authenticate as a separately provisioned role using username and [`SecretString`],
    /// overriding any lease password or passfile. Caller owns role lifecycle outside
    /// cleanup and configures session policy via `options` hooks.
    pub fn password_login(
        options: PgPoolOptions,
        username: impl Into<String>,
        password: SecretString,
    ) -> Self {
        Self {
            options,
            login: Login::Password {
                username: username.into(),
                password,
            },
        }
    }
}

/// The lease URL selects a database other than the lease's own (e.g., via `dbname`).
/// Raised in `sqlx::Error::Configuration` before pool construction; formatting is redacted.
///
/// ```
/// # fn example(error: &sqlx::Error) -> bool {
/// use batter_sqlx::test_support::LeaseDatabaseMismatch;
/// matches!(error, sqlx::Error::Configuration(source) if source.is::<LeaseDatabaseMismatch>())
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaseDatabaseMismatch;

impl fmt::Display for LeaseDatabaseMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("fixture lease URL does not select the leased database")
    }
}

impl std::error::Error for LeaseDatabaseMismatch {}

/// Ambient `PGHOSTADDR` would redirect SQLx connections away from the harness host.
/// Raised in `sqlx::Error::Configuration` before allocation; unset `PGHOSTADDR`.
///
/// ```
/// # fn example(error: &sqlx::Error) -> bool {
/// use batter_sqlx::test_support::AmbientHostAddress;
/// matches!(error, sqlx::Error::Configuration(source) if source.is::<AmbientHostAddress>())
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AmbientHostAddress;

impl fmt::Display for AmbientHostAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unset PGHOSTADDR before running PostgreSQL fixtures")
    }
}

impl std::error::Error for AmbientHostAddress {}

pub(super) fn construct(
    resolved: Vec<(PgPoolOptions, PgConnectOptions)>,
    registry: &mut Vec<PgPool>,
) -> Vec<PgPool> {
    let mut pools = Vec::with_capacity(resolved.len());
    for (options, connect) in resolved {
        let pool = options.connect_lazy_with(connect);
        registry.push(pool.clone());
        pools.push(pool);
    }
    pools
}

pub(super) async fn check(pools: &[PgPool]) -> Result<(), sqlx::Error> {
    for pool in pools {
        drop(pool.acquire().await?);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
