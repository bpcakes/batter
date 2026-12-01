use super::PgTransactionError;
use crate::profile::{ProfileGate, ProfileReading};
use sqlx::{Connection, Executor, PgConnection, Postgres, Row};

/// Native SQL execution confined to a library-owned scope.
///
/// No connection reference, completion method or native transaction escapes.
/// Arbitrary SQL can have irreversible effects (including an explicit COMMIT).
/// The owner detects broken transaction boundaries before returning usable state;
/// this capability is not a sandbox against deliberate manipulation of the
/// library's internal savepoints or database administration. The library's
/// savepoint names are generated and never given to this capability: SQL that
/// obtains one and releases, rolls back to or recreates that savepoint, or that
/// forges other library-owned session state, is outside the runners'
/// guarantees, and the owner detects a removed savepoint only when one of its
/// own statements touches it.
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
/// The native helper dispatch remains crate-private:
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

// Reset inherited session resources before establishing any transaction evidence.
// Clear the driver's cache first: DISCARD ALL also deallocates server statements.
// Any failure leaves the owning lease armed for retirement.
pub(crate) async fn normalize(connection: &mut PgConnection) -> Result<(), PgTransactionError> {
    command(connection, "ROLLBACK").await?;
    connection.clear_cached_statements().await?;
    command(connection, "DISCARD ALL").await
}

// Identifier comes solely from a locally generated UUID. Never interpolate
// application input. A fresh name prevents collisions with ordinary SQL and
// releasing this parent also removes every application-created child savepoint.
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

    // Roll back to this savepoint and keep it, which leaves an aborted block
    // able to answer queries again. PostgreSQL resolves the name within the
    // current transaction, so success identifies nothing by itself: a
    // replacement block can hold a savepoint of the same name.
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

/// Revalidate the same transaction after arbitrary scoped SQL.
///
/// The profiled statement does not even evaluate the profile when continuity
/// differs; see [`Continuity::check_profiled`] for how its answer is decided.
pub(crate) async fn validate_transaction(
    connection: &mut PgConnection,
    expected_xid: &str,
    profile: Option<&crate::PgSessionProfile>,
) -> Result<(), PgTransactionError> {
    match profile {
        None => Continuity::read(connection).await?.check(expected_xid),
        Some(profile) => {
            let observed = profile
                .observe(connection, ProfileGate::Continuity(expected_xid))
                .await?;
            Continuity {
                xid: observed.xid,
                isolation: observed.isolation,
                read_only: observed.read_only,
            }
            .check_profiled(expected_xid, observed.profile)
        }
    }
}

// The continuity reading; see `Continuity::read` for why it is written so.
pub(super) const OBSERVE_CONTINUITY: &str = "SELECT pg_catalog.pg_current_xact_id_if_assigned()::pg_catalog.text, \
     pg_catalog.current_setting('transaction_isolation'), \
     pg_catalog.current_setting('transaction_read_only')";

/// The transaction a session answers from: what continuity validation compares.
pub(crate) struct Continuity {
    xid: Option<String>,
    isolation: String,
    read_only: String,
}

impl Continuity {
    /// Read the session's current transaction, without any profile check.
    ///
    /// Body SQL controls the session this reads, so the reading must not
    /// depend on session state the body can change. The simple-query protocol
    /// parses this text afresh on every call: no prepared statement, which the
    /// body could deallocate and re-create under the same name, answers for
    /// it. Every function and type is `pg_catalog`-qualified, so neither
    /// `search_path` nor `pg_temp` can redirect it to body-defined code.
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

    /// Compare with the transaction an owner began. Every mismatch is one of
    /// the three change variants, never a native failure.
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

    /// Decide one profiled observation from this reading and its profile
    /// part. A changed transaction outranks whatever that part holds: a
    /// replaced transaction may have committed work, so it is never reported
    /// as the native failure drift produces. In the original transaction the
    /// gate was open, so the facts must be there, and their verdict, drift
    /// included, is a native failure.
    pub(crate) fn check_profiled(
        &self,
        expected_xid: &str,
        profile: ProfileReading,
    ) -> Result<(), PgTransactionError> {
        match (self.check(expected_xid), profile) {
            (Err(change), _) => Err(change),
            (Ok(()), ProfileReading::Evaluated(verdict)) => Ok(verdict?),
            (Ok(()), ProfileReading::Withheld) => Err(sqlx::Error::Protocol(
                "profile observation withheld the facts of the original transaction".into(),
            )
            .into()),
        }
    }
}

#[cfg(test)]
mod tests;
