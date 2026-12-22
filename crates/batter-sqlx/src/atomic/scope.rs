use super::PgTransactionError;
use crate::PgSessionProfile;
use futures_util::TryStreamExt;
use sqlx::{Connection, Either, Executor, PgConnection, Postgres, Row, postgres::PgRow};
use std::pin::pin;

pub(crate) const UNPROFILED_VALIDATE_SQL: &str = "\
SELECT pg_catalog.pg_current_xact_id_if_assigned()::text, \
pg_catalog.current_setting('transaction_isolation'), \
pg_catalog.current_setting('transaction_read_only')";

/// Library-owned SQL execution scope without exposed connection or completion methods.
/// Detects broken transaction boundaries before returning, though arbitrary SQL is not
/// sandboxed against irreversible side effects.
///
/// ```compile_fail,E0616
/// fn forge(connection: &mut sqlx::PgConnection) {
///     let _ = batter_sqlx::PgScopedSql { connection };
/// }
/// ```
///
/// ```compile_fail,E0614
/// fn extract<'a>(sql: &'a mut batter_sqlx::PgScopedSql<'_>) -> &'a mut sqlx::PgConnection {
///     &mut **sql
/// }
/// ```
///
/// ```compile_fail,E0624
/// fn extract<'a>(sql: &'a mut batter_sqlx::PgScopedSql<'_>) -> &'a mut sqlx::PgConnection {
///     sql.native_connection()
/// }
/// ```
pub struct PgScopedSql<'a> {
    pub(crate) connection: &'a mut PgConnection,
}

impl PgScopedSql<'_> {
    pub(crate) fn native_connection(&mut self) -> &mut PgConnection {
        self.connection
    }

    /// Borrow the same retained physical connection for a native SQLx query.
    pub fn executor(&mut self) -> impl Executor<'_, Database = Postgres> {
        &mut *self.connection
    }
}

impl crate::PgExecutor for PgScopedSql<'_> {
    fn executor(&mut self) -> impl Executor<'_, Database = Postgres> {
        self.executor()
    }
}

pub(crate) async fn command(
    connection: &mut PgConnection,
    statement: &'static str,
) -> Result<(), PgTransactionError> {
    sqlx::raw_sql(statement).execute(connection).await?;
    Ok(())
}

// Clear the driver's statement cache before server-side DEALLOCATE ALL.
// Raw-pool acquisitions always retire afterward, so always discard plans too.
// Any failure leaves the owning lease armed for retirement.
pub(crate) async fn normalize(connection: &mut PgConnection) -> Result<(), PgTransactionError> {
    connection.clear_cached_statements().await?;
    match sqlx::raw_sql(crate::profile::validation::RESET_COMMIT_DISCARD)
        .execute(&mut *connection)
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if crate::profile::validation::is_insufficient_privilege(&error) => {
            // Hardened databases may revoke EXECUTE on pg_advisory_unlock_all();
            // native DISCARD ALL releases advisory locks internally without SQL EXECUTE.
            sqlx::raw_sql("ROLLBACK").execute(&mut *connection).await?;
            sqlx::raw_sql("DISCARD ALL")
                .execute(&mut *connection)
                .await?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

// Identifier comes solely from a locally generated UUID. Never interpolate
// application input. A fresh name prevents collisions with ordinary SQL and
// releasing this parent also removes every application-created child savepoint.
pub(crate) struct ScopeSavepoint(String);

impl ScopeSavepoint {
    pub(crate) fn fresh() -> Self {
        Self(format!("batter_{}", uuid::Uuid::new_v4().simple()))
    }

    pub(crate) fn name(&self) -> &str {
        &self.0
    }

    pub(crate) async fn begin(connection: &mut PgConnection) -> Result<Self, PgTransactionError> {
        let scope = Self::fresh();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SAVEPOINT {}", scope.0)))
            .execute(connection)
            .await?;
        Ok(scope)
    }

    pub(crate) async fn release(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), PgTransactionError> {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("RELEASE SAVEPOINT {}", self.0)))
            .execute(connection)
            .await?;
        Ok(())
    }

    pub(crate) async fn rollback(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), PgTransactionError> {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ROLLBACK TO SAVEPOINT {0}; RELEASE SAVEPOINT {0}",
            self.0
        )))
        .execute(connection)
        .await?;
        Ok(())
    }
}

pub(crate) fn transaction_validate_sql(profile: Option<&PgSessionProfile>) -> &str {
    profile.map_or(UNPROFILED_VALIDATE_SQL, PgSessionProfile::verify_sql)
}

pub(crate) fn check_transaction_row(
    row: &PgRow,
    expected_xid: &str,
    profile: Option<&PgSessionProfile>,
) -> Result<(), PgTransactionError> {
    let (xid, isolation, read_only) = if let Some(profile) = profile {
        let verified = profile.check_row(row)?;
        (verified.xid, verified.isolation, verified.read_only)
    } else {
        (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)
    };
    if xid.as_deref() != Some(expected_xid) {
        return Err(PgTransactionError::TransactionBoundaryLost);
    }
    if isolation != "read committed" {
        return Err(PgTransactionError::TransactionIsolationChanged);
    }
    if read_only != "off" {
        return Err(PgTransactionError::TransactionAccessChanged);
    }
    Ok(())
}

pub(crate) async fn validate_and_follow(
    connection: &mut PgConnection,
    sql: String,
    check: impl FnOnce(&PgRow) -> Result<(), PgTransactionError>,
) -> Result<(), PgTransactionError> {
    let mut check = Some(check);
    let mut stream = pin!(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).fetch_many(connection));
    while let Some(item) = stream.try_next().await? {
        if let Either::Right(row) = item {
            let Some(verify) = check.take() else {
                return Err(sqlx::Error::Protocol(
                    "PostgreSQL transaction validation returned multiple rows".into(),
                )
                .into());
            };
            // Check the validation row before reading trailing commands so
            // boundary loss or profile drift is not masked by savepoint errors.
            verify(&row)?;
        }
    }
    if check.is_some() {
        return Err(sqlx::Error::RowNotFound.into());
    }
    Ok(())
}

pub(crate) async fn validate_transaction(
    connection: &mut PgConnection,
    expected_xid: &str,
    profile: Option<&PgSessionProfile>,
) -> Result<(), PgTransactionError> {
    let sql = transaction_validate_sql(profile).to_owned();
    validate_and_follow(connection, sql, |row| {
        check_transaction_row(row, expected_xid, profile)
    })
    .await
}
