use crate::{ErrorClass, StoreError, ValidationError};
use sqlx::PgPool;
use std::time::Duration;
use tokio::time::Instant;

/// Required nonzero limits, each at most 60 seconds.
#[derive(Clone, Copy, Debug)]
pub struct StoreTiming {
    pub(crate) acquire: Duration,
    pub(crate) statement: Duration,
    pub(crate) lock: Duration,
    pub(crate) idle: Duration,
}
impl StoreTiming {
    /// Validate all budgets before any connection can be acquired.
    pub fn new(
        acquire: Duration,
        statement: Duration,
        lock: Duration,
        idle: Duration,
    ) -> Result<Self, ValidationError> {
        if [acquire, statement, lock, idle]
            .iter()
            .any(|v| *v < Duration::from_millis(1) || *v > Duration::from_secs(60))
        {
            return Err(ValidationError);
        }
        Ok(Self {
            acquire,
            statement,
            lock,
            idle,
        })
    }
    /// The pool-acquire timeout, which also bounds one load's inspection.
    pub fn acquire(self) -> Duration {
        self.acquire
    }
    /// The per-statement timeout.
    pub fn statement(self) -> Duration {
        self.statement
    }
    /// The lock-wait timeout.
    pub fn lock(self) -> Duration {
        self.lock
    }
    /// The idle-in-transaction timeout.
    pub fn idle(self) -> Duration {
        self.idle
    }
    pub(crate) fn settings(self, deadline: Instant) -> Result<[String; 3], StoreError> {
        Ok(self.caps(deadline)?.map(|d| format!("{}ms", d.as_millis())))
    }
    pub(crate) fn caps(self, deadline: Instant) -> Result<[Duration; 3], StoreError> {
        let remaining = remaining(deadline)?;
        Ok([self.statement, self.lock, self.idle]
            .map(|d| Duration::from_millis(d.min(remaining).as_millis().max(1) as u64)))
    }
}
/// Pool-backed store that owns acquisition, transaction completion and connection disposal.
/// Atomic operations, snapshots and migrations retire their sessions even on success.
#[derive(Clone)]
pub struct PooledStore {
    pub(crate) pool: PgPool,
    pub(crate) timing: StoreTiming,
    #[cfg(test)]
    pub(crate) pause: Option<std::sync::Arc<super::tests::Pause>>,
    #[cfg(test)]
    pub(crate) standby: bool,
}
impl std::fmt::Debug for PooledStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PooledStore")
    }
}
impl PooledStore {
    /// The timing every operation of this store runs under.
    pub fn timing(&self) -> StoreTiming {
        self.timing
    }
    /// Bind an application-owned pool to validated timing. The application owns
    /// pool shutdown. Transactions reset session state and use the login defaults.
    /// A registered serving process uses [`crate::ServingStore`] to reapply its profile.
    pub fn new(pool: PgPool, timing: StoreTiming) -> Self {
        Self {
            pool,
            timing,
            #[cfg(test)]
            pause: None,
            #[cfg(test)]
            standby: false,
        }
    }

    pub(crate) async fn refuse_standby(
        &self,
        sql: &mut batter_sqlx::PgReadOnlySql<'_>,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        if self.standby {
            return crate::errors::check_primary(true);
        }
        require_primary(sql).await
    }
}
pub(crate) async fn require_primary(
    sql: &mut batter_sqlx::PgReadOnlySql<'_>,
) -> Result<(), StoreError> {
    let recovery: bool = sqlx::query_scalar("SELECT pg_is_in_recovery()")
        .fetch_one(sql.executor())
        .await?;
    crate::errors::check_primary(recovery)
}

pub(crate) async fn require_schema<'a>(
    executor: impl sqlx::Executor<'a, Database = sqlx::Postgres>,
) -> Result<(), StoreError> {
    let found: i32 =
        sqlx::query_scalar("SELECT schema_revision FROM flags.flag_control WHERE singleton")
            .fetch_one(executor)
            .await
            .map_err(crate::errors::missing_schema)?;
    if found < crate::REQUIRED_SCHEMA_REVISION {
        return Err(StoreError::schema_behind(found));
    }
    Ok(())
}

pub(crate) fn remaining(deadline: Instant) -> Result<Duration, StoreError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|v| !v.is_zero())
        .ok_or_else(|| StoreError::classified(ErrorClass::Deadline))
}
pub(crate) async fn bounded<T>(
    deadline: Instant,
    future: impl Future<Output = Result<T, StoreError>>,
) -> Result<T, StoreError> {
    remaining(deadline)?;
    tokio::time::timeout_at(deadline, future)
        .await
        .map_err(|_| StoreError::classified(ErrorClass::Deadline))?
}
