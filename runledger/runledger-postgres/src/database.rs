use crate::DbPool;
use batter_sqlx::PgProfiledPool;
pub use batter_sqlx::{PgProfileError, PgSessionProfile, PgSessionTimeouts};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

/// A database pool whose connections enforce the declared Runledger profile.
/// Connections are normalized before entering the idle queue and cannot override pool hooks.
///
/// ```compile_fail,E0308
/// async fn unprofiled(pool: &sqlx::PgPool) {
///     runledger_postgres::run_atomic(pool, async |_| Ok::<_, ()>(())).await;
/// }
/// ```
#[derive(Clone)]
pub struct RunledgerDatabase {
    database: PgProfiledPool,
}

impl std::fmt::Debug for RunledgerDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunledgerDatabase")
    }
}

impl RunledgerDatabase {
    /// Shares an existing profiled pool without creating extra capacity or a finalizer.
    /// Requires exactly one authoritative schema; distinct authorities need distinct pools.
    ///
    /// ```no_run
    /// # fn example(pool: batter_sqlx::PgProfiledPool) -> Result<(), sqlx::Error> {
    /// let database = runledger_postgres::RunledgerDatabase::from_profiled(pool.clone())?;
    /// assert!(std::ptr::eq(database.profile(), pool.profile()));
    /// # Ok(()) }
    /// ```
    pub fn from_profiled(database: PgProfiledPool) -> Result<Self, sqlx::Error> {
        Self::validate(
            database.profile(),
            database.pool().options().get_max_connections(),
        )?;
        Ok(Self { database })
    }

    pub(crate) async fn connect(
        options: PgConnectOptions,
        profile: PgSessionProfile,
        max_connections: u32,
    ) -> Result<Self, sqlx::Error> {
        Self::validate(&profile, max_connections)?;
        Ok(Self {
            database: batter_sqlx::low_level::connect_profiled_pool(
                options,
                profile,
                max_connections,
            )
            .await?,
        })
    }

    pub(crate) fn connect_lazy(
        options: PgConnectOptions,
        profile: PgSessionProfile,
        pool_options: PgPoolOptions,
    ) -> Result<Self, sqlx::Error> {
        Self::validate(&profile, pool_options.get_max_connections())?;
        Ok(Self {
            database: batter_sqlx::low_level::connect_profiled_pool_lazy(
                options,
                profile,
                pool_options,
            )?,
        })
    }

    fn validate(profile: &PgSessionProfile, max_connections: u32) -> Result<(), sqlx::Error> {
        // Runledger's static queries use unqualified names. A single ordinary
        // schema prevents a missing object silently resolving in a fallback
        // schema. Application objects elsewhere must be explicitly qualified.
        if profile.trusted_schemas().len() != 1 {
            return Err(sqlx::Error::Protocol(
                "Runledger requires one authoritative schema, without fallback schemas".into(),
            ));
        }
        if max_connections == 0 {
            return Err(sqlx::Error::Protocol(
                "Runledger pool capacity must be positive".into(),
            ));
        }
        Ok(())
    }

    /// Returns the underlying pool configured with this database's profile.
    /// Raw SQL via this pool bypasses `run_atomic` outcome guarantees.
    pub fn pool(&self) -> &DbPool {
        self.database.pool()
    }

    pub fn profile(&self) -> &PgSessionProfile {
        self.database.profile()
    }

    pub fn schema(&self) -> &str {
        self.profile().schema()
    }

    pub(crate) fn profiled(&self) -> &PgProfiledPool {
        &self.database
    }

    pub(crate) fn relation(&self, name: &str) -> String {
        format!(
            "\"{}\".\"{}\"",
            self.schema().replace('"', "\"\""),
            name.replace('"', "\"\"")
        )
    }

    pub(crate) fn schema_identifier(&self) -> String {
        format!("\"{}\"", self.schema().replace('"', "\"\""))
    }
}
