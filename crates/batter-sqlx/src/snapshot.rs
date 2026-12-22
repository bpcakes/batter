use crate::{
    PgLease, PgSessionProfile, PgTransactionError,
    atomic::scope::{ScopeSavepoint, normalize, validate_and_follow},
};
use sqlx::{Executor, PgConnection, PgPool, Postgres, Row, postgres::PgRow};
use std::{error::Error, fmt};

const SNAPSHOT_VALIDATE_SQL: &str = "\
SELECT pg_catalog.current_setting('transaction_isolation'), \
pg_catalog.current_setting('transaction_read_only')";

/// Owned read-only inspection on a single `REPEATABLE READ` snapshot, returning only after
/// rollback is acknowledged. Use direct qualified catalog reads rather than cache helpers.
///
/// ```no_run
/// # async fn example(pool: &sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
/// let count = batter_sqlx::PgReadOnlySnapshot::inspect(pool, async |sql| {
///     sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_catalog.pg_class")
///         .fetch_one(sql.executor()).await
/// }).await?;
/// # let _ = count;
/// # Ok(()) }
/// ```
pub struct PgReadOnlySnapshot;

/// Read-only SQL capability, distinct from write-oriented [`crate::PgScopedSql`]
/// and [`crate::PgExecutor`]. PostgreSQL enforces arbitrary SQL text's read-only
/// restrictions; this type prevents accidental composition with write helpers.
///
/// ```compile_fail,E0451
/// fn forge(connection: &mut sqlx::PgConnection) {
///     let _ = batter_sqlx::PgReadOnlySql { connection };
/// }
/// ```
/// ```compile_fail,E0308
/// async fn writer(sql: &mut batter_sqlx::PgScopedSql<'_>) {}
/// # async fn example(pool: &sqlx::PgPool) {
/// batter_sqlx::PgReadOnlySnapshot::inspect(pool, async |sql| {
///     writer(sql).await;
///     Ok::<_, ()>(())
/// }).await;
/// # }
/// ```
pub struct PgReadOnlySql<'a> {
    connection: &'a mut PgConnection,
}

impl PgReadOnlySql<'_> {
    /// Execute SQL on the retained read-only snapshot. No native resource escapes.
    pub fn executor(&mut self) -> impl Executor<'_, Database = Postgres> {
        &mut *self.connection
    }
}

/// Inspection and cleanup failures, with original causes explicitly retained.
pub enum PgSnapshotError<E> {
    /// Inspection returned an error after successful rollback.
    Inspection(E),
    /// Transaction setup, continuity or rollback failed.
    Transaction(PgTransactionError),
    /// Both inspection and rollback failed.
    Cleanup {
        /// Original inspection error.
        inspection: E,
        /// Original rollback failure.
        cleanup: PgTransactionError,
    },
}

impl PgReadOnlySnapshot {
    /// Acquire a fresh lease, reset session state, and run one read-only inspection; every
    /// completion path retires the connection.
    pub async fn inspect<T, E>(
        pool: &PgPool,
        inspect: impl AsyncFnOnce(&mut PgReadOnlySql<'_>) -> Result<T, E>,
    ) -> Result<T, PgSnapshotError<E>> {
        Self::inspect_with_profile(pool, None, inspect).await
    }

    /// Establish session authority before BEGIN. Profile verification cannot
    /// take the inspection snapshot before the inspector acquires its locks.
    pub async fn inspect_profiled<T, E>(
        pool: &PgPool,
        profile: &crate::PgSessionProfile,
        inspect: impl AsyncFnOnce(&mut PgReadOnlySql<'_>) -> Result<T, E>,
    ) -> Result<T, PgSnapshotError<E>> {
        Self::inspect_with_profile(pool, Some(profile), inspect).await
    }

    async fn inspect_with_profile<T, E>(
        pool: &PgPool,
        profile: Option<&crate::PgSessionProfile>,
        inspect: impl AsyncFnOnce(&mut PgReadOnlySql<'_>) -> Result<T, E>,
    ) -> Result<T, PgSnapshotError<E>> {
        let mut lease = PgLease {
            connection: Some(
                pool.acquire()
                    .await
                    .map_err(PgTransactionError::from)
                    .map_err(PgSnapshotError::Transaction)?,
            ),
        };
        let setup = async {
            if let Some(profile) = profile {
                profile
                    .reset_and_apply_retiring_raw(lease.connection_mut())
                    .await?;
            } else {
                normalize(lease.connection_mut()).await?;
            }
            let guard = ScopeSavepoint::fresh();
            // No SELECT before the inspector: it may lock authoritative objects
            // before its first query establishes the snapshot.
            let begin_sql = if profile.is_none() {
                format!(
                    "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; \
                     SET LOCAL search_path = pg_catalog, pg_temp; \
                     SAVEPOINT {}",
                    guard.name()
                )
            } else {
                format!(
                    "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SAVEPOINT {}",
                    guard.name()
                )
            };
            sqlx::raw_sql(sqlx::AssertSqlSafe(begin_sql))
                .execute(lease.connection_mut())
                .await?;
            Ok::<_, PgTransactionError>(guard)
        }
        .await;
        let guard = setup.map_err(PgSnapshotError::Transaction)?;
        let result = inspect(&mut PgReadOnlySql {
            connection: lease.connection_mut(),
        })
        .await;
        let validate_sql = profile.map_or(SNAPSHOT_VALIDATE_SQL, PgSessionProfile::verify_sql);
        match result {
            Ok(value) => {
                let sql = format!(
                    "{validate_sql}; RELEASE SAVEPOINT {}; ROLLBACK",
                    guard.name()
                );
                validate_and_follow(lease.connection_mut(), sql, |row| {
                    check_snapshot_row(row, profile)
                })
                .await
                .map_err(PgSnapshotError::Transaction)?;
                Ok(value)
            }
            Err(inspection) => {
                // The private guard proves this is still the original boundary,
                // including after an aborted statement. Bare ROLLBACK outside a
                // transaction only emits a warning and cannot prove this.
                let sql = format!(
                    "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}; {validate_sql}; ROLLBACK",
                    sp = guard.name()
                );
                let cleanup = validate_and_follow(lease.connection_mut(), sql, |row| {
                    check_snapshot_row(row, profile)
                })
                .await;
                match cleanup {
                    Ok(()) => Err(PgSnapshotError::Inspection(inspection)),
                    Err(cleanup) => Err(PgSnapshotError::Cleanup {
                        inspection,
                        cleanup,
                    }),
                }
            }
        }
    }
}

fn check_snapshot_row(
    row: &PgRow,
    profile: Option<&PgSessionProfile>,
) -> Result<(), PgTransactionError> {
    let (isolation, read_only) = if let Some(profile) = profile {
        let verified = profile.check_row(row)?;
        (verified.isolation, verified.read_only)
    } else {
        (row.try_get(0)?, row.try_get(1)?)
    };
    if isolation != "repeatable read" {
        return Err(PgTransactionError::TransactionIsolationChanged);
    }
    if read_only != "on" {
        return Err(PgTransactionError::TransactionAccessChanged);
    }
    Ok(())
}

impl<E> fmt::Debug for PgSnapshotError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<E> fmt::Display for PgSnapshotError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PostgreSQL snapshot inspection failed")
    }
}

impl<E: Error + 'static> Error for PgSnapshotError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::Inspection(error) => error,
            Self::Transaction(error) => error,
            Self::Cleanup { cleanup, .. } => cleanup,
        })
    }
}
