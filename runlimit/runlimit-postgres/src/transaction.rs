use std::{future::Future, marker::PhantomData};

use sqlx::{
    Acquire, PgPool, Postgres, Transaction,
    pool::PoolConnection,
    postgres::{PgQueryResult, PgRow},
};
use tokio::time::{Instant, timeout, timeout_at};

use crate::{
    CheckError, CheckPhase, CleanupPhase, MaintenanceError, PostgresConfig, PostgresSchema,
    SchemaPolicyError,
    maintenance::Maintenance,
    protocol::{is_server_timeout, remaining_server_timeout_settings},
    statements::session::{OPEN_TRANSACTION_SQL, SET_LOCAL_TIMEOUTS_SQL},
};

mod bound;
mod schema_check;

pub(crate) use bound::{Bound, fetch_all_on_caller_pinned, fetch_optional_on_caller_pinned};
pub(crate) use schema_check::{SchemaCheck, pin_session};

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

pub(crate) trait Family {
    type Phase: Copy;
    type Error;

    const ACQUIRING_CONNECTION: Self::Phase;
    const BEGINNING_TRANSACTION: Self::Phase;
    const PREPARING_COMMIT: Self::Phase;
    const STARTING_COMMIT: Self::Phase;

    fn refreshing_timeouts(statement: Self::Phase) -> Self::Phase;
    fn timed_out_before_commit(phase: Self::Phase) -> Self::Error;
    fn failed_before_commit(error: sqlx::Error) -> Self::Error;
    fn commit_timed_out() -> Self::Error;
    fn commit_outcome_unknown(error: sqlx::Error) -> Self::Error;
    fn invalid_schema(error: SchemaPolicyError) -> Self::Error;
    fn schema_not_pinned() -> Self::Error;
}

pub(crate) enum Check {}

impl Family for Check {
    type Phase = CheckPhase;
    type Error = CheckError;

    const ACQUIRING_CONNECTION: CheckPhase = CheckPhase::AcquiringConnection;
    const BEGINNING_TRANSACTION: CheckPhase = CheckPhase::BeginningTransaction;
    const PREPARING_COMMIT: CheckPhase = CheckPhase::PreparingCommit;
    const STARTING_COMMIT: CheckPhase = CheckPhase::StartingCommit;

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

pub(crate) type CheckTransaction<'c> = BoundedTransaction<'c, Check>;

enum OnDrop {
    Close,
    ReturnToPool,
}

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

pub(crate) struct BoundedConnection<F> {
    guard: ConnectionCancellationGuard,
    deadline: Instant,
    schema: PostgresSchema,
    family: PhantomData<fn() -> F>,
}

impl<F: Family> BoundedConnection<F> {
    pub(crate) async fn acquire(
        pool: &PgPool,
        config: PostgresConfig,
        schema: PostgresSchema,
    ) -> Result<Self, F::Error> {
        let connection = timeout(config.pool_acquire_timeout(), pool.acquire())
            .await
            .map_err(|_| F::timed_out_before_commit(F::ACQUIRING_CONNECTION))?
            .map_err(F::failed_before_commit)?;
        Ok(Self {
            guard: ConnectionCancellationGuard::new(connection),
            deadline: Instant::now() + config.operation_timeout(),
            schema,
            family: PhantomData,
        })
    }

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
                .0
                .fetch_one(&mut *inner),
        )
        .await?;
        match SchemaCheck::read(&opened, &self.schema)
            .map_err(|error| ConnectionOutcome::Reusable(F::failed_before_commit(error)))?
        {
            SchemaCheck::Pinned => Ok(BoundedTransaction {
                inner,
                deadline,
                refresh_commit: true,
                family: PhantomData,
            }),
            SchemaCheck::Refused(error) => {
                Err(ConnectionOutcome::Reusable(F::invalid_schema(error)))
            }
            SchemaCheck::NotPinned => Err(ConnectionOutcome::Reusable(F::schema_not_pinned())),
        }
    }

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

// Multi-statement operations refresh per-statement and per-lock timeouts
// before each phase. The client deadline always covers the entire transaction.
pub(crate) struct BoundedTransaction<'c, F> {
    inner: Transaction<'c, Postgres>,
    deadline: Instant,
    refresh_commit: bool,
    family: PhantomData<fn() -> F>,
}

impl<F: Family> BoundedTransaction<'_, F> {
    async fn refresh_timeouts(
        &mut self,
        phase: F::Phase,
    ) -> Result<(), ConnectionOutcome<F::Error>> {
        let (statement_timeout, lock_timeout) = remaining_server_timeout_settings(self.deadline)
            .ok_or_else(|| ConnectionOutcome::Reusable(F::timed_out_before_commit(phase)))?;
        before_commit::<F, _>(
            self.deadline,
            phase,
            SET_LOCAL_TIMEOUTS_SQL
                .query()
                .bind(statement_timeout)
                .bind(lock_timeout)
                .0
                .execute(&mut *self.inner),
        )
        .await
        .map(|_| ())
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

    pub(crate) async fn commit(mut self) -> Result<(), ConnectionOutcome<F::Error>> {
        if self.refresh_commit {
            self.refresh_timeouts(F::PREPARING_COMMIT).await?;
        }
        // `Transaction::commit` does nothing until polled, and dropping it
        // unpolled rolls the transaction back like dropping the transaction.
        attempt_commit::<F>(self.deadline, self.inner.commit()).await
    }
}

// Never poll `commit` past deadline (definite pre-commit timeout); once polled,
// any deadline or error must report an uncertain outcome.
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
    // The opening check bounds both the single admission call and COMMIT.
    // attempt_commit still refuses to submit after the absolute deadline.
    pub(crate) async fn gcra_admission(
        &mut self,
        query: Bound<'_>,
    ) -> Result<Vec<PgRow>, ConnectionOutcome<CheckError>> {
        self.refresh_commit = false;
        before_commit::<Check, _>(
            self.deadline,
            CheckPhase::PreflightingCounters,
            query.0.fetch_all(&mut *self.inner),
        )
        .await
    }

    pub(crate) async fn deny<D>(self, decision: D) -> ConnectionOutcome<D> {
        finish_denied_transaction(self.deadline, decision, self.inner.rollback()).await
    }
}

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

// Bounds one pre-commit step. A client deadline leaves the session busy, so
// the connection must close; a server-side timeout or error leaves it idle.
async fn before_commit<F, T>(
    deadline: Instant,
    phase: F::Phase,
    step: impl Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, ConnectionOutcome<F::Error>>
where
    F: Family,
{
    // Tokio polls a ready future before checking its timer. Do not send
    // a cached statement if the task resumed with an expired budget.
    if Instant::now() >= deadline {
        return Err(ConnectionOutcome::MustClose(F::timed_out_before_commit(
            phase,
        )));
    }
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
