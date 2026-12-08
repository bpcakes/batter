use super::PgTransactionError;
use sqlx::{Connection, Executor, PgConnection, Postgres, Row};

/// Native SQL execution confined to a library-owned scope; no connection or
/// completion method escapes. Explicit transaction control or forging
/// runner-owned savepoints/prepared state is outside the runner's guarantees.
///
/// ```compile_fail,E0451
/// fn forge(connection: &mut sqlx::PgConnection) {
///     let _ = batter_sqlx::PgScopedSql { connection };
/// }
/// ```
/// ```compile_fail,E0614
/// fn extract<'a>(sql: &'a mut batter_sqlx::PgScopedSql<'_>) -> &'a mut sqlx::PgConnection {
///     &mut **sql
/// }
/// ```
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

// Clear SQLx's client statement cache before DISCARD ALL deallocates server statements.
pub(crate) async fn normalize(connection: &mut PgConnection) -> Result<(), PgTransactionError> {
    command(connection, "ROLLBACK").await?;
    connection.clear_cached_statements().await?;
    command(connection, "DISCARD ALL").await
}

// UUID-only savepoint identifier; never interpolate caller input.
pub(crate) struct ScopeSavepoint(String);

impl ScopeSavepoint {
    pub(crate) async fn begin(connection: &mut PgConnection) -> Result<Self, PgTransactionError> {
        let scope = Self(format!("batter_{}", uuid::Uuid::new_v4().simple()));
        scope.execute(connection, "SAVEPOINT").await?;
        Ok(scope)
    }

    pub(crate) async fn release(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), PgTransactionError> {
        self.execute(connection, "RELEASE SAVEPOINT").await
    }

    pub(crate) async fn rollback(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), PgTransactionError> {
        self.rewind(connection).await?;
        self.release(connection).await
    }

    pub(crate) async fn rewind(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), PgTransactionError> {
        self.execute(connection, "ROLLBACK TO SAVEPOINT").await
    }

    async fn execute(
        &self,
        connection: &mut PgConnection,
        verb: &str,
    ) -> Result<(), PgTransactionError> {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("{verb} {}", self.0)))
            .execute(connection)
            .await?;
        Ok(())
    }
}

// No profile check here: body SQL controls the session and could replace prepared statements;
// profile checks run only before work and before COMMIT.
pub(crate) async fn validate_transaction(
    connection: &mut PgConnection,
    expected_xid: &str,
) -> Result<(), PgTransactionError> {
    Continuity::read(connection).await?.check(expected_xid)
}

// Simple-query protocol + `pg_catalog`-qualified objects prevent body SQL from
// hijacking continuity reads via prepared statements or `search_path`.
pub(super) const OBSERVE_CONTINUITY: &str = "SELECT pg_catalog.pg_current_xact_id_if_assigned()::pg_catalog.text, \
     pg_catalog.current_setting('transaction_isolation'), \
     pg_catalog.current_setting('transaction_read_only')";

pub(crate) struct Continuity {
    xid: Option<String>,
    isolation: String,
    read_only: String,
}

impl Continuity {
    pub(crate) async fn read(connection: &mut PgConnection) -> Result<Self, sqlx::Error> {
        let row = sqlx::raw_sql(OBSERVE_CONTINUITY)
            .fetch_one(connection)
            .await?;
        Ok(Self {
            xid: row.try_get(0)?,
            isolation: row.try_get(1)?,
            read_only: row.try_get(2)?,
        })
    }

    pub(crate) fn check(&self, expected_xid: &str) -> Result<(), PgTransactionError> {
        if self.xid.as_deref() != Some(expected_xid) {
            return Err(PgTransactionError::TransactionBoundaryLost);
        }
        if self.isolation != "read committed" {
            return Err(PgTransactionError::TransactionIsolationChanged);
        }
        if self.read_only != "off" {
            return Err(PgTransactionError::TransactionAccessChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
