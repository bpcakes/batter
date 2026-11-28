//! The one deadline-bounded connection and transaction behind every limiter
//! operation.
//!
//! Quota checks and expired-row cleanup differ only in how they name their
//! phases and classify their failures. A [`Family`] carries that difference,
//! so acquisition, timeout refresh, statement execution, commit and connection
//! disposition exist once.

use std::{future::Future, marker::PhantomData};

use sqlx::{
    Acquire, Encode, Executor, PgConnection, PgPool, Postgres, Row, Transaction, Type,
    pool::PoolConnection,
    postgres::{PgArguments, PgQueryResult, PgRow, types::Oid},
};
use tokio::time::{Instant, timeout, timeout_at};

use crate::{
    CheckError, CheckPhase, CleanupPhase, MaintenanceError, PostgresConfig, PostgresSchema,
    SchemaPolicyError,
    protocol::{is_server_timeout, remaining_server_timeout_settings},
    statements::{
        Statement,
        session::{
            CHECK_PIN_SQL, DISCARD_TEMP_SQL, OPEN_TRANSACTION_SQL, PIN_SQL, SET_LOCAL_TIMEOUTS_SQL,
            UNLOCK_ALL_SQL,
        },
    },
};

/// A declared statement with its arguments bound, constructed only by
/// [`Statement::query`]: every query this crate runs.
///
/// Its query is private to this module, so it runs only inside a
/// [`BoundedTransaction`], whose `search_path` is pinned to the limiter's
/// schema, or through [`fetch_optional_on_caller_pinned`] and
/// [`fetch_all_on_caller_pinned`] for the low-level attempt seam, whose
/// caller pins it. sqlx's query types are disallowed everywhere else.
#[must_use = "a bound statement runs only when executed"]
pub(crate) struct Bound<'q>(
    #[expect(
        clippy::disallowed_types,
        reason = "the one place a sqlx query value is held"
    )]
    sqlx::query::Query<'q, Postgres, PgArguments>,
);

impl Bound<'_> {
    /// Binds the next parameter.
    pub(crate) fn bind<'t, T: Encode<'t, Postgres> + Type<Postgres>>(self, value: T) -> Self {
        Self(self.0.bind(value))
    }
}

impl Statement {
    /// The statement ready for binding.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place SQL text reaches sqlx"
    )]
    pub(crate) fn query<'q>(self) -> Bound<'q> {
        Bound(sqlx::query(self.sql()))
    }
}

/// Runs `query` on an executor of the caller's own transaction and returns
/// its row, if any. Only `attempts::low_level` calls this: its caller owns
/// the transaction and must already have pinned its `search_path` to the
/// limiter's schema, as Batter's profiled sessions do.
pub(crate) async fn fetch_optional_on_caller_pinned<'e, 'c: 'e, 'q: 'e, E>(
    query: Bound<'q>,
    executor: E,
) -> Result<Option<PgRow>, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    query.0.fetch_optional(executor).await
}

/// Runs `query` on an executor of the caller's own transaction and returns
/// every row. The same obligation as [`fetch_optional_on_caller_pinned`]
/// applies.
pub(crate) async fn fetch_all_on_caller_pinned<'e, 'c: 'e, 'q: 'e, E>(
    query: Bound<'q>,
    executor: E,
) -> Result<Vec<PgRow>, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    query.0.fetch_all(executor).await
}

/// How long a pin from [`pin`] lasts.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PinScope {
    /// For the session: a migration runs several transactions on it.
    Session,
    /// For the caller's current transaction.
    Transaction,
}

/// Checks the limiter's schema and the session's temporary relations named
/// like `relations` on `executor`, and when they pass sets `search_path` to
/// `path` for `scope`.
pub(crate) async fn pin<'e, 'c: 'e, E>(
    executor: E,
    schema: &'e PostgresSchema,
    path: &'e str,
    relations: &'static [&'static str],
    scope: PinScope,
) -> Result<Pinning, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    let row = PIN_SQL
        .query()
        .bind(path)
        .bind(schema.quoted())
        .bind(relations)
        .bind(matches!(scope, PinScope::Transaction))
        .0
        .fetch_one(executor)
        .await?;
    Ok(match SchemaCheck::read(&row, path)? {
        SchemaCheck::Pinned => Pinning::Pinned(PinnedPath {
            schema: schema.clone(),
            schema_oid: row.try_get("schema_oid")?,
            path: path.to_owned(),
            relations,
        }),
        SchemaCheck::Refused(error, _) => Pinning::Refused(error),
        SchemaCheck::NotPinned => Pinning::NotPinned,
    })
}

/// What [`pin`] found.
pub(crate) enum Pinning {
    /// Every check passed and the path is set.
    Pinned(PinnedPath),
    /// A check failed, so the path was left as it was.
    Refused(SchemaPolicyError),
    /// Every check passed, yet the pin reported another value.
    NotPinned,
}

/// What a pin established: the checked schema, by identity, and the path
/// set, which [`confirm`] compares later.
#[derive(Clone, Debug)]
pub(crate) struct PinnedPath {
    schema: PostgresSchema,
    schema_oid: Oid,
    path: String,
    relations: &'static [&'static str],
}

/// What [`confirm`] found.
pub(crate) enum Confirmation {
    /// The same schema still passes and the path is the one pinned.
    Confirmed,
    /// A check now fails.
    Refused(SchemaPolicyError),
    /// The schema under that name is another one, or the path changed.
    Drifted,
}

/// Confirms on `executor`, after a wait or after SQL the limiter does not
/// control, that `pinned` still holds: the schema of that name is the one
/// checked, still passes, and the path is still the one set. Changes nothing.
pub(crate) async fn confirm<'e, 'c: 'e, E>(
    executor: E,
    pinned: &'e PinnedPath,
) -> Result<Confirmation, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    let row = CHECK_PIN_SQL
        .query()
        .bind(pinned.schema.quoted())
        .bind(pinned.relations)
        .0
        .fetch_one(executor)
        .await?;
    let missing: bool = row.try_get("schema_missing")?;
    let has_usage: bool = row.try_get("has_usage")?;
    let public_can_create: bool = row.try_get("public_can_create")?;
    let temporary_look_alike: bool = row.try_get("temporary_look_alike")?;
    let schema_oid: Option<Oid> = row.try_get("schema_oid")?;
    let current_path: String = row.try_get("current_path")?;
    Ok(
        if missing || schema_oid != Some(pinned.schema_oid) || current_path != pinned.path {
            Confirmation::Drifted
        } else if !has_usage {
            Confirmation::Refused(SchemaPolicyError::UsageDenied)
        } else if public_can_create {
            Confirmation::Refused(SchemaPolicyError::PublicCreateAllowed)
        } else if temporary_look_alike {
            Confirmation::Refused(SchemaPolicyError::TemporaryLookAlike)
        } else {
            Confirmation::Confirmed
        },
    )
}

/// Drops every temporary object of a migration's session.
pub(crate) async fn discard_temp(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    DISCARD_TEMP_SQL
        .query()
        .0
        .execute(connection)
        .await
        .map(drop)
}

/// Releases every session-level advisory lock of a migration's session.
pub(crate) async fn unlock_all(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    UNLOCK_ALL_SQL.query().0.execute(connection).await.map(drop)
}

/// What the statement that opens a transaction or a migration found.
pub(crate) enum SchemaCheck {
    /// Every check passed and `search_path` now names only the schema.
    Pinned,
    /// A check failed, so `search_path` was left as it was. The error is the
    /// first failing check; the session's look-alike state is read whichever
    /// check failed.
    Refused(SchemaPolicyError, Session),
    /// Every check passed, yet the pin reported another value.
    NotPinned,
}

/// Whether a refused check's session holds a temporary look-alike of a
/// limiter table, which survives the transaction's rollback.
#[derive(Clone, Copy)]
pub(crate) enum Session {
    Clean,
    HoldsLookAlike,
}

impl SchemaCheck {
    /// Reads the row of `OPEN_TRANSACTION_SQL` or `PIN_SQL`, which pinned
    /// `path` when its checks passed.
    pub(crate) fn read(row: &PgRow, path: &str) -> Result<Self, sqlx::Error> {
        let missing: bool = row.try_get("schema_missing")?;
        let has_usage: bool = row.try_get("has_usage")?;
        let public_can_create: bool = row.try_get("public_can_create")?;
        let temporary_look_alike: bool = row.try_get("temporary_look_alike")?;
        let pinned_path: Option<String> = row.try_get("pinned_path")?;
        let session = if temporary_look_alike {
            Session::HoldsLookAlike
        } else {
            Session::Clean
        };
        Ok(if missing {
            Self::Refused(SchemaPolicyError::Missing, session)
        } else if !has_usage {
            Self::Refused(SchemaPolicyError::UsageDenied, session)
        } else if public_can_create {
            Self::Refused(SchemaPolicyError::PublicCreateAllowed, session)
        } else if temporary_look_alike {
            Self::Refused(SchemaPolicyError::TemporaryLookAlike, session)
        } else if pinned_path.as_deref() == Some(path) {
            Self::Pinned
        } else {
            Self::NotPinned
        })
    }
}

/// Whether the connection that produced a value may return to its pool.
#[derive(Debug)]
pub(crate) enum ConnectionOutcome<T> {
    Reusable(T),
    MustClose(T),
}

impl<T> ConnectionOutcome<T> {
    pub(crate) fn map<U>(self, map: impl FnOnce(T) -> U) -> ConnectionOutcome<U> {
        match self {
            Self::Reusable(value) => ConnectionOutcome::Reusable(map(value)),
            Self::MustClose(value) => ConnectionOutcome::MustClose(map(value)),
        }
    }
}

/// How one family of bounded operations names its phases and classifies its
/// failures.
pub(crate) trait Family {
    type Phase: Copy;
    type Error;

    const ACQUIRING_CONNECTION: Self::Phase;
    const BEGINNING_TRANSACTION: Self::Phase;
    const PREPARING_COMMIT: Self::Phase;
    const STARTING_COMMIT: Self::Phase;

    /// The phase reported when refreshing the server timeouts ahead of a
    /// statement in `statement` fails.
    fn refreshing_timeouts(statement: Self::Phase) -> Self::Phase;
    fn timed_out_before_commit(phase: Self::Phase) -> Self::Error;
    fn failed_before_commit(error: sqlx::Error) -> Self::Error;
    fn commit_timed_out() -> Self::Error;
    fn commit_outcome_unknown(error: sqlx::Error) -> Self::Error;
    /// The limiter's schema failed its check when the transaction opened.
    fn invalid_schema(error: SchemaPolicyError) -> Self::Error;
    /// The schema passed its check, yet `search_path` was not pinned to it.
    fn schema_not_pinned() -> Self::Error;
}

/// Quota and attempt admission: failures say whether quota was consumed.
pub(crate) enum Check {}

impl Family for Check {
    type Phase = CheckPhase;
    type Error = CheckError;

    const ACQUIRING_CONNECTION: CheckPhase = CheckPhase::AcquiringConnection;
    const BEGINNING_TRANSACTION: CheckPhase = CheckPhase::BeginningTransaction;
    const PREPARING_COMMIT: CheckPhase = CheckPhase::PreparingCommit;
    const STARTING_COMMIT: CheckPhase = CheckPhase::StartingCommit;

    // A check has no separate configuration phase: a refresh that fails is
    // reported as the statement it was preparing.
    fn refreshing_timeouts(statement: CheckPhase) -> CheckPhase {
        statement
    }

    fn timed_out_before_commit(phase: CheckPhase) -> CheckError {
        CheckError::TimedOutBeforeCommit { phase }
    }

    fn failed_before_commit(error: sqlx::Error) -> CheckError {
        CheckError::DefinitelyNotConsumed(error)
    }

    fn commit_timed_out() -> CheckError {
        CheckError::CommitTimedOut
    }

    fn commit_outcome_unknown(error: sqlx::Error) -> CheckError {
        CheckError::CommitOutcomeUnknown(error)
    }

    fn invalid_schema(error: SchemaPolicyError) -> CheckError {
        CheckError::InvalidSchema(error)
    }

    fn schema_not_pinned() -> CheckError {
        CheckError::storage_invariant("pin the limiter schema's search_path")
    }
}

/// Expired-row cleanup: failures say whether rows may have been removed.
pub(crate) enum Maintenance {}

impl Family for Maintenance {
    type Phase = CleanupPhase;
    type Error = MaintenanceError;

    const ACQUIRING_CONNECTION: CleanupPhase = CleanupPhase::AcquiringConnection;
    const BEGINNING_TRANSACTION: CleanupPhase = CleanupPhase::BeginningTransaction;
    const PREPARING_COMMIT: CleanupPhase = CleanupPhase::PreparingCommit;
    const STARTING_COMMIT: CleanupPhase = CleanupPhase::StartingCommit;

    fn refreshing_timeouts(_statement: CleanupPhase) -> CleanupPhase {
        CleanupPhase::ConfiguringTimeouts
    }

    fn timed_out_before_commit(phase: CleanupPhase) -> MaintenanceError {
        MaintenanceError::TimedOutBeforeCommit { phase }
    }

    fn failed_before_commit(error: sqlx::Error) -> MaintenanceError {
        MaintenanceError::Database(error)
    }

    fn commit_timed_out() -> MaintenanceError {
        MaintenanceError::CommitTimedOut
    }

    fn commit_outcome_unknown(error: sqlx::Error) -> MaintenanceError {
        MaintenanceError::CommitOutcomeUnknown(error)
    }

    fn invalid_schema(error: SchemaPolicyError) -> MaintenanceError {
        MaintenanceError::InvalidSchema(error)
    }

    fn schema_not_pinned() -> MaintenanceError {
        MaintenanceError::Database(sqlx::Error::Protocol(
            "pinning the limiter schema's search_path returned another value".into(),
        ))
    }
}

/// The transaction of a quota or attempt admission.
pub(crate) type CheckTransaction<'c> = BoundedTransaction<'c, Check>;

/// What dropping a guarded connection does with it.
enum OnDrop {
    /// Close the socket: the session may be busy, locked or mid-transaction.
    Close,
    /// Return the idle session to its pool.
    ReturnToPool,
}

/// Retires a pooled connection unless its operation says it is reusable.
pub(crate) struct ConnectionCancellationGuard {
    connection: PoolConnection<Postgres>,
    on_drop: OnDrop,
}

impl ConnectionCancellationGuard {
    pub(crate) const fn new(connection: PoolConnection<Postgres>) -> Self {
        Self {
            connection,
            on_drop: OnDrop::Close,
        }
    }

    pub(crate) const fn connection(&mut self) -> &mut PoolConnection<Postgres> {
        &mut self.connection
    }

    /// Ends the guarded operation, returning the connection to its pool only
    /// when `outcome` says it is reusable.
    pub(crate) fn release<T>(mut self, outcome: ConnectionOutcome<T>) -> T {
        match outcome {
            ConnectionOutcome::Reusable(value) => {
                self.on_drop = OnDrop::ReturnToPool;
                value
            }
            ConnectionOutcome::MustClose(value) => value,
        }
    }
}

impl Drop for ConnectionCancellationGuard {
    fn drop(&mut self) {
        match self.on_drop {
            // Dropping an SQLx query future does not send a PostgreSQL cancel
            // request. Close the socket instead of returning a potentially
            // busy connection to the pool when either Runlimit's deadline or
            // cancellation of the outer limiter future wins the race.
            OnDrop::Close => self.connection.close_on_drop(),
            OnDrop::ReturnToPool => {}
        }
    }
}

/// A guarded pooled connection and the deadline of the one operation it
/// serves.
pub(crate) struct BoundedConnection<F> {
    guard: ConnectionCancellationGuard,
    deadline: Instant,
    schema: PostgresSchema,
    tables: &'static [&'static str],
    family: PhantomData<fn() -> F>,
}

impl<F: Family> BoundedConnection<F> {
    /// Waits for a pooled connection within the acquisition budget.
    ///
    /// Pool contention does not consume the database-work budget. A survivor
    /// receives a fresh deadline for begin, statements, locks, rollback, and
    /// commit.
    pub(crate) async fn acquire(
        pool: &PgPool,
        config: PostgresConfig,
        schema: PostgresSchema,
        tables: &'static [&'static str],
    ) -> Result<Self, F::Error> {
        let connection = timeout(config.pool_acquire_timeout(), pool.acquire())
            .await
            .map_err(|_| F::timed_out_before_commit(F::ACQUIRING_CONNECTION))?
            .map_err(F::failed_before_commit)?;
        Ok(Self {
            guard: ConnectionCancellationGuard::new(connection),
            deadline: Instant::now() + config.operation_timeout(),
            schema,
            tables,
            family: PhantomData,
        })
    }

    /// Begins the transaction, then sets its server timeouts, checks the
    /// limiter's schema and that the session holds no temporary look-alike of
    /// its tables, and pins `search_path` to it, in one statement. A
    /// [`BoundedTransaction`] therefore exists only once its path is pinned,
    /// and a limiter table name resolves only in the schema.
    ///
    /// A failed check leaves the path unchanged and drops the transaction,
    /// which `SQLx` rolls back before the connection's next use.
    pub(crate) async fn begin(
        &mut self,
    ) -> Result<BoundedTransaction<'_, F>, ConnectionOutcome<F::Error>> {
        let deadline = self.deadline;
        let mut inner = before_commit::<F, _>(
            deadline,
            F::BEGINNING_TRANSACTION,
            self.guard.connection().begin(),
        )
        .await?;
        let (statement_timeout, lock_timeout) = remaining_server_timeout_settings(deadline)
            .ok_or_else(|| {
                ConnectionOutcome::Reusable(F::timed_out_before_commit(F::BEGINNING_TRANSACTION))
            })?;
        let opened = before_commit::<F, _>(
            deadline,
            F::BEGINNING_TRANSACTION,
            OPEN_TRANSACTION_SQL
                .query()
                .bind(statement_timeout)
                .bind(lock_timeout)
                .bind(self.schema.search_path())
                .bind(self.schema.quoted())
                .bind(self.tables)
                .0
                .fetch_one(&mut *inner),
        )
        .await?;
        match SchemaCheck::read(&opened, self.schema.search_path())
            .map_err(|error| ConnectionOutcome::Reusable(F::failed_before_commit(error)))?
        {
            SchemaCheck::Pinned => Ok(BoundedTransaction {
                inner,
                deadline,
                schema: self.schema.clone(),
                tables: self.tables,
                family: PhantomData,
            }),
            // A look-alike that was there before this transaction survives
            // its rollback, so the session would refuse every later
            // operation: retire it instead, whichever check is reported.
            SchemaCheck::Refused(error, Session::HoldsLookAlike) => {
                Err(ConnectionOutcome::MustClose(F::invalid_schema(error)))
            }
            SchemaCheck::Refused(error, Session::Clean) => {
                Err(ConnectionOutcome::Reusable(F::invalid_schema(error)))
            }
            SchemaCheck::NotPinned => Err(ConnectionOutcome::Reusable(F::schema_not_pinned())),
        }
    }

    /// Ends the operation and disposes of the connection as its result says.
    pub(crate) fn finish<T>(
        self,
        result: Result<ConnectionOutcome<T>, ConnectionOutcome<F::Error>>,
    ) -> Result<T, F::Error> {
        match result {
            Ok(outcome) => Ok(self.guard.release(outcome)),
            Err(outcome) => Err(self.guard.release(outcome)),
        }
    }
}

/// Keeps every SQL phase on the same remaining operation budget. `PostgreSQL`
/// timeouts are per statement/lock, so a value set once at BEGIN is stale after
/// an earlier phase waits. Every statement and the commit therefore refresh
/// them first, and no method exposes the underlying transaction.
///
/// The budget is confirmed when each refresh is computed and once more before
/// a commit is attempted. It is not confirmed again between a refresh and the
/// statement that follows it: a statement whose refresh used up the budget is
/// still attempted, and it either completes or times out (`batter-pp9j`).
pub(crate) struct BoundedTransaction<'c, F> {
    inner: Transaction<'c, Postgres>,
    deadline: Instant,
    /// The schema whose path `begin` pinned, which every refresh confirms.
    schema: PostgresSchema,
    /// The limiter's tables, whose temporary look-alikes every refresh
    /// refuses.
    tables: &'static [&'static str],
    family: PhantomData<fn() -> F>,
}

impl<F: Family> BoundedTransaction<'_, F> {
    async fn refresh_timeouts(
        &mut self,
        phase: F::Phase,
    ) -> Result<(), ConnectionOutcome<F::Error>> {
        let (statement_timeout, lock_timeout) = remaining_server_timeout_settings(self.deadline)
            .ok_or_else(|| ConnectionOutcome::Reusable(F::timed_out_before_commit(phase)))?;
        let refreshed = before_commit::<F, _>(
            self.deadline,
            phase,
            SET_LOCAL_TIMEOUTS_SQL
                .query()
                .bind(statement_timeout)
                .bind(lock_timeout)
                .bind(self.tables)
                .0
                .fetch_one(&mut *self.inner),
        )
        .await?;
        // The previous statement could have fired a trigger that changed the
        // path or created a temporary look-alike; confirm the pin before the
        // next native statement or the commit.
        let decoded = |error| ConnectionOutcome::Reusable(F::failed_before_commit(error));
        let current_path: String = refreshed.try_get("current_path").map_err(decoded)?;
        let temporary_look_alike: bool =
            refreshed.try_get("temporary_look_alike").map_err(decoded)?;
        if current_path != self.schema.search_path() {
            Err(ConnectionOutcome::Reusable(F::schema_not_pinned()))
        } else if temporary_look_alike {
            Err(ConnectionOutcome::Reusable(F::invalid_schema(
                SchemaPolicyError::TemporaryLookAlike,
            )))
        } else {
            Ok(())
        }
    }

    pub(crate) async fn execute(
        &mut self,
        phase: F::Phase,
        query: Bound<'_>,
    ) -> Result<PgQueryResult, ConnectionOutcome<F::Error>> {
        self.refresh_timeouts(F::refreshing_timeouts(phase)).await?;
        before_commit::<F, _>(self.deadline, phase, query.0.execute(&mut *self.inner)).await
    }

    pub(crate) async fn fetch_all(
        &mut self,
        phase: F::Phase,
        query: Bound<'_>,
    ) -> Result<Vec<PgRow>, ConnectionOutcome<F::Error>> {
        self.refresh_timeouts(F::refreshing_timeouts(phase)).await?;
        before_commit::<F, _>(self.deadline, phase, query.0.fetch_all(&mut *self.inner)).await
    }

    pub(crate) async fn fetch_one(
        &mut self,
        phase: F::Phase,
        query: Bound<'_>,
    ) -> Result<PgRow, ConnectionOutcome<F::Error>> {
        self.refresh_timeouts(F::refreshing_timeouts(phase)).await?;
        before_commit::<F, _>(self.deadline, phase, query.0.fetch_one(&mut *self.inner)).await
    }

    /// Commits within the remaining budget: refreshes the server timeouts,
    /// then hands the commit to [`attempt_commit`], which confirms that budget
    /// remains before it polls the commit at all.
    pub(crate) async fn commit(mut self) -> Result<(), ConnectionOutcome<F::Error>> {
        self.refresh_timeouts(F::PREPARING_COMMIT).await?;
        // `Transaction::commit` does nothing until polled, and dropping it
        // unpolled rolls the transaction back like dropping the transaction.
        attempt_commit::<F>(self.deadline, self.inner.commit()).await
    }
}

/// Attempts `commit` only when budget remains at this instant.
///
/// With the deadline already passed, `commit` is dropped without being polled
/// and the failure is a definite pre-commit timeout. From the first poll on, a
/// deadline or an error is reported as an uncertain outcome, whether or not
/// `COMMIT` reached the server: the client cannot tell the two apart.
async fn attempt_commit<F>(
    deadline: Instant,
    commit: impl Future<Output = Result<(), sqlx::Error>>,
) -> Result<(), ConnectionOutcome<F::Error>>
where
    F: Family,
{
    if Instant::now() >= deadline {
        return Err(ConnectionOutcome::Reusable(F::timed_out_before_commit(
            F::STARTING_COMMIT,
        )));
    }
    timeout_at(deadline, commit)
        .await
        .map_err(|_| ConnectionOutcome::MustClose(F::commit_timed_out()))?
        .map_err(|error| ConnectionOutcome::Reusable(F::commit_outcome_unknown(error)))
}

impl BoundedTransaction<'_, Check> {
    /// Rolls back a transaction whose denial is already a valid decision.
    pub(crate) async fn deny<D>(self, decision: D) -> ConnectionOutcome<D> {
        finish_denied_transaction(self.deadline, decision, self.inner.rollback()).await
    }
}

/// Rolls back a denied transaction and reports whether the connection can be
/// reused.
///
/// The denial is already a valid decision, so a rollback failure or deadline
/// never replaces it; the connection is discarded instead so closing it rolls
/// the non-mutating transaction back.
pub(crate) async fn finish_denied_transaction<D, R>(
    deadline: Instant,
    decision: D,
    rollback: R,
) -> ConnectionOutcome<D>
where
    R: Future<Output = Result<(), sqlx::Error>>,
{
    match timeout_at(deadline, rollback).await {
        Ok(Ok(())) => ConnectionOutcome::Reusable(decision),
        Ok(Err(_)) | Err(_) => ConnectionOutcome::MustClose(decision),
    }
}

/// Bounds one pre-commit step. A client deadline leaves the session busy, so
/// the connection must close; a server-side timeout or error leaves it idle.
async fn before_commit<F, T>(
    deadline: Instant,
    phase: F::Phase,
    step: impl Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, ConnectionOutcome<F::Error>>
where
    F: Family,
{
    timeout_at(deadline, step)
        .await
        .map_err(|_| ConnectionOutcome::MustClose(F::timed_out_before_commit(phase)))?
        .map_err(|error| {
            ConnectionOutcome::Reusable(if is_server_timeout(&error) {
                F::timed_out_before_commit(phase)
            } else {
                F::failed_before_commit(error)
            })
        })
}

#[cfg(test)]
mod tests;
