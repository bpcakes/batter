use sqlx::{Executor, PgConnection, Postgres};

/// Opaque SQL execution, not evidence of transaction identity or disposition.
/// Native query executors cannot expose or replace the retained connection.
pub trait PgExecutor: Send {
    /// Borrow this capability for one native SQLx operation.
    fn executor(&mut self) -> impl Executor<'_, Database = Postgres>;
}

/// Borrow-scoped raw SQL access on the connection owned by a [`crate::PgLease`].
/// Not a transaction API: prefer [`crate::run_atomic`] or [`crate::PgReadOnlySnapshot`].
///
/// ```compile_fail,E0614
/// fn cannot_extract_connection(session: &mut batter_sqlx::PgSession<'_>) -> &mut sqlx::PgConnection {
///     &mut **session
/// }
/// ```
///
/// ```compile_fail,E0599
/// async fn cannot_begin(session: &mut batter_sqlx::PgSession<'_>) {
///     session.begin().await;
/// }
/// ```
///
/// ```compile_fail,E0432
/// use batter_sqlx::PgTransaction;
/// ```
#[must_use = "the session is the lease's only SQL execution capability"]
pub struct PgSession<'connection> {
    connection: &'connection mut PgConnection,
}

pub(crate) struct PoolReturnReady(());

impl<'connection> PgSession<'connection> {
    pub(crate) fn new(connection: &'connection mut PgConnection) -> Self {
        Self { connection }
    }

    /// Execute low-level SQL; this does not acknowledge any transaction outcome.
    pub fn executor(&mut self) -> impl Executor<'_, Database = Postgres> {
        &mut *self.connection
    }

    pub(crate) fn native_connection(&mut self) -> &mut PgConnection {
        self.connection
    }

    pub(crate) async fn prepare_pool_return(&mut self) -> Option<PoolReturnReady> {
        // One round trip settles idle and open-transaction sessions with no
        // outside-transaction warning; only an aborted transaction (25P02)
        // rejects BEGIN and needs a standalone ROLLBACK.
        match sqlx::raw_sql("BEGIN; ROLLBACK")
            .execute(&mut *self.connection)
            .await
        {
            Ok(_) => Some(PoolReturnReady(())),
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("25P02") => {
                sqlx::raw_sql("ROLLBACK")
                    .execute(&mut *self.connection)
                    .await
                    .ok()?;
                Some(PoolReturnReady(()))
            }
            Err(_) => None,
        }
    }
}

impl PgExecutor for PgSession<'_> {
    fn executor(&mut self) -> impl Executor<'_, Database = Postgres> {
        self.executor()
    }
}

impl std::fmt::Debug for PgSession<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PgSession")
    }
}
