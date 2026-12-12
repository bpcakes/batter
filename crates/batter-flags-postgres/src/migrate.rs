use crate::{
    PooledStore, StoreError,
    atomic::scope_error,
    errors::{ErrorKind, check_server},
    store::{bounded, remaining},
    write::RollbackFailure,
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDeadlineError, PgLease, PgMigrationTimeouts, low_level::PgAtomicTransaction};
use sqlx::migrate::Migrator;
use std::sync::LazyLock;
use tokio::time::Instant;

/// First immutable flags migration, for application vendoring.
pub const CREATE_FLAGS_SQL: &str = include_str!("../migrations/20261106000000_create_flags.sql");
/// Second immutable flags migration, for application vendoring: the index
/// keyed history reads use. It changes no column, so it needs no schema
/// revision.
pub const INDEX_AUDIT_BY_FLAG_SQL: &str =
    include_str!("../migrations/20261119000000_index_audit_by_flag.sql");
/// Third migration, adding immutable audit and heartbeat publication identity.
pub const PUBLICATION_IDENTITY_SQL: &str =
    include_str!("../migrations/20261119000001_publication_identity.sql");
/// Schema revision needed by this store. Newer revisions remain readable.
pub const REQUIRED_SCHEMA_REVISION: i32 = 2;
/// Strict migrator using only `flags._sqlx_migrations`, independent of host ledgers.
/// Low-level consumers own disposition; prefer [`PooledStore::migrate`].
pub static MIGRATOR: LazyLock<Migrator> = LazyLock::new(|| {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.dangerous_set_table_name("flags._sqlx_migrations");
    migrator.create_schema("flags");
    migrator
});
enum Resolution {
    Elsewhere,
    IntoFlags,
}

struct Session {
    version: i32,
    resolution: Resolution,
}

impl PooledStore {
    /// Applies the flags ledger on PostgreSQL 18+ using a retiring lease. A separate pool
    /// session probes the default search path before migration. Keep pool defaults stable.
    /// Failures can follow committed migrations.
    pub async fn migrate(&self, deadline: Instant) -> Result<(), StoreError> {
        let session = self.inspect_session(deadline).await?;
        check_server(session.version)?;
        refuse_flags_path(&session.resolution)?;
        let owner = OperationOwner::new(remaining(deadline)?.min(self.timing.acquire))
            .map_err(|e| StoreError(ErrorKind::Other(Box::new(e))))?;
        let lease = PgLease::acquire(&self.pool, owner.context())
            .await
            .map_err(|e| match e {
                batter_core::operation::OperationError::Failed(e) => StoreError(ErrorKind::Sql(e)),
                batter_core::operation::OperationError::Interrupted(_) => {
                    StoreError::classified(crate::ErrorClass::Deadline)
                }
            })?;
        let mut migrator = sqlx::migrate!("./migrations");
        migrator.dangerous_set_table_name("flags._sqlx_migrations");
        migrator.create_schema("flags");
        migrator.set_ignore_missing(true);
        let limits =
            PgMigrationTimeouts::new(self.timing.statement, self.timing.lock, self.timing.idle)
                .map_err(|e| StoreError(ErrorKind::Other(Box::new(e))))?;
        lease
            .migrate_until(&migrator, limits, deadline)
            .await
            .map_err(|e| match e {
                PgDeadlineError::Elapsed => StoreError::classified(crate::ErrorClass::Deadline),
                PgDeadlineError::Failed(e) => e.into(),
                PgDeadlineError::RecoveryElapsed(never) => match never {},
            })
    }

    async fn inspect_session(&self, deadline: Instant) -> Result<Session, StoreError> {
        let deadline = deadline.min(Instant::now() + self.timing.acquire);
        let tx = bounded(deadline, async {
            PgAtomicTransaction::begin(&self.pool)
                .await
                .map_err(StoreError::from)
        })
        .await?;
        let (tx, probed) = tx
            .operation_until(deadline, async |sql| {
                self.limit(sql, deadline).await?;
                sqlx::query("SET LOCAL search_path = pg_catalog, pg_temp")
                    .execute(sql.executor())
                    .await?;
                let version = sqlx::query_scalar::<_, i32>(
                    "SELECT pg_catalog.current_setting('server_version_num')::integer",
                )
                .fetch_one(sql.executor())
                .await
                .map_err(StoreError::from)?;
                // PostgreSQL omits nonexistent schemas from current_schemas. Create the schema
                // inside the probe’s rollback so the first migration gets the same check as
                // later ones.
                sqlx::query("CREATE SCHEMA IF NOT EXISTS flags")
                    .execute(sql.executor())
                    .await?;
                // DISCARD ALL restored the login defaults. PostgreSQL must resolve quoting and
                // "$user" itself. Pool sessions can disagree if those defaults change while
                // connections are open.
                sqlx::query(
                    "SELECT pg_catalog.set_config('search_path', reset_val, true) \
                     FROM pg_catalog.pg_settings WHERE name OPERATOR(pg_catalog.=) 'search_path'",
                )
                .execute(sql.executor())
                .await?;
                let into_flags = sqlx::query_scalar::<_, bool>(
                    "SELECT 'flags'::pg_catalog.name OPERATOR(pg_catalog.=) \
                     ANY (pg_catalog.current_schemas(false))",
                )
                .fetch_one(sql.executor())
                .await
                .map_err(StoreError::from)?;
                sqlx::query(
                    "SELECT pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true)",
                )
                .execute(sql.executor())
                .await?;
                let resolution = if into_flags {
                    Resolution::IntoFlags
                } else {
                    Resolution::Elsewhere
                };
                Ok(Session {
                    version,
                    resolution,
                })
            })
            .await
            .map_err(scope_error)?;
        let rolled_back = bounded(deadline, async {
            tx.rollback().await.map_err(StoreError::from)
        })
        .await;
        match (probed, rolled_back) {
            (Ok(session), Ok(_)) => Ok(session),
            (Err(error), Ok(_)) => Err(error),
            (Ok(_), Err(cleanup)) => Err(cleanup),
            (Err(error), Err(cleanup)) => Err(RollbackFailure::both(error, cleanup)),
        }
    }
}

fn refuse_flags_path(resolution: &Resolution) -> Result<(), StoreError> {
    match resolution {
        Resolution::Elsewhere => Ok(()),
        Resolution::IntoFlags => Err(StoreError::classified(crate::ErrorClass::SearchPath)),
    }
}
