//! One prepared decision command on a connection retired for every outcome.
mod bind;
mod checked;
mod column;
mod error;
mod macros;
mod phases;
mod prepared;
mod query;

pub use bind::PgDecisionBind;
#[doc(hidden)]
pub use checked::macro_support;
pub use checked::{PgCheckedExecute, PgCheckedRow, PgCheckedScalar, PgDecisionExecute};
pub use column::try_get_unique;
pub use error::{PgDecisionError, PgDecisionStage};
pub use query::{
    PgDecisionBindable, PgDecisionColumn, PgDecisionDecode, PgDecisionMap, PgDecisionQuery,
    PgDecisionScalar, PgDecisionTryMap,
};

use crate::{PgLease, PgProfiledPool, SendFuture};
use batter_core::{
    ConfigurationError,
    operation::{Interruption, OperationContext, OperationError},
};
use prepared::{Execute, FetchAll, FetchOne, FetchOptional, Mode, Prepared, WireFailure};
use sqlx::postgres::PgQueryResult;
use std::{fmt, sync::Mutex, time::Duration};

/// The canonical read for a last decision before an irreversible external
/// effect: exactly one prepared SQL command on a connection that is retired for
/// every outcome, with nothing awaited after its result.
///
/// [`Self::within`] validates a positive decision allowance on a
/// [`PgProfiledPool`] and starts that allowance on the first poll of the
/// consuming decision future, clamped to the parent's deadline. Each consuming
/// method accepts one [`PgDecisionQuery`], whose parameter bindings are sealed
/// to built-in PostgreSQL OID types ([`PgDecisionBind`]).
///
/// The read enforces:
///
/// - **One command.** [`PgDecisionQuery`] owns its SQL text and encoded
///   parameters privately without implementing [`sqlx::Execute`], so callers
///   cannot strip its bind arguments to select SQLx's multi-command simple
///   query protocol. The read hands the statement to `PgConnection` through the
///   extended protocol (`Parse`, `Bind`, `Execute`), whose `Parse` admits one
///   command (PostgreSQL refuses more with SQLSTATE `42601` before running any).
///   It accepts a result only after `CommandComplete` and `ReadyForQuery`: a
///   text with no command receives `EmptyQueryResponse` and fails closed with
///   [`PgDecisionError::NoCommand`]. With a disabled SQLx statement cache on
///   the acquired connection, the read fails closed with
///   [`PgDecisionError::StatementCacheDisabled`] before sending the decision.
///   It always prepares a named statement on the decision connection itself so
///   described column metadata always matches that physical session.
/// - **OID-bound parameters.** [`PgDecisionBind`] admits only built-in
///   PostgreSQL scalar and one-dimensional array types with static OIDs, so
///   parameter preparation never issues by-name `pg_type` catalog queries
///   before `Parse` or between `Parse` and `Bind`. If the SQL query's described
///   result or parameter OIDs reference custom schema types not yet cached on
///   the connection, SQLx resolves those OIDs between `Parse` and `Bind`; the
///   named statement survives that lookup.
/// - **Strict single-row cardinality.** [`Self::fetch_one`] and
///   [`Self::fetch_optional`] drain the complete response before decoding and
///   fail closed with [`PgDecisionError::MultipleRows`] (without invoking any
///   row decoder) when a completed command yields more than one row.
/// - **A known start state on a session-affine endpoint.** As [`PgProfiledPool`]
///   requires, the deployment must keep the SQLx connection on one PostgreSQL
///   backend across profile verification and the decision. Every checkout has
///   passed the profiled pool's reset and verification hooks; a plain
///   [`sqlx::PgPool`] is rejected at compile time.
/// - **First-poll budget and precedence.** [`Self::within`] validates `maximum`
///   eagerly, while the child deadline (`first_poll + maximum`, clamped to the
///   parent's deadline) starts when the consuming decision future is first
///   polled, so constructing the read ahead of transport setup does not burn
///   its allowance while unpolled. Acquisition and statement execution check
///   cancellation and the exact clock before every poll. An interruption
///   present when a poll begins wins over an unread reply and reports
///   [`PgDecisionError::Interrupted`] with its [`PgDecisionStage`]; a result
///   observed by a poll that began in time is returned with the connection
///   already retired in that same poll.
///
/// What rests on the caller, on PostgreSQL and on SQLx:
///
/// - **Row decoding in custom mappers.** [`PgDecisionQuery::scalar`] checks
///   single-column arity and SQL type compatibility (including `NULL`), and
///   [`PgDecisionQuery::column`] checks column-name uniqueness and SQL type
///   compatibility via [`try_get_unique`]. Inside custom [`PgDecisionQuery::try_map`]
///   or [`PgDecisionQuery::map`] closures, prefer [`try_get_unique`] over
///   positional indexing or `try_get_unchecked`.
/// - **The command's own transaction and visibility semantics.** An ordinary
///   query or DML statement runs in its own implicit transaction, which closes
///   at `Sync`. Passing `BEGIN`, `START TRANSACTION`, `CALL`, or `DO` that
///   alters transaction state is application misuse. Under `READ COMMITTED`,
///   `UPDATE`, `DELETE`, or `SELECT … FOR UPDATE` can wait for a concurrent
///   writer and recheck its target row while non-target rows come from the
///   statement snapshot; use [`crate::PgReadOnlySnapshot`] for multi-query
///   read-only inspection.
/// - **No lock or state freeze after `Sync`.** Row locks taken by the statement
///   (including `SELECT … FOR UPDATE`) end when its implicit transaction closes
///   at `Sync` (while session-level locks belong to the backend until released
///   or disconnected, which a session pooler can retain past local retirement).
///   Another transaction can modify the observed state as soon as the statement
///   ends, even when no `.await` sits between the decision read and the
///   outbound send. When exclusive claim ownership across the external call is
///   required, atomically transition state in the decision command itself (see
///   [`Self::execute`]) instead of treating a `SELECT` observation as a claim.
/// - **SQLx 0.9.1's protocol and local retirement.** `batter-sqlx` pins
///   `sqlx = "=0.9.1"`. Because the read runs outside an explicit transaction,
///   SQLx 0.9.1 automatically invalidates the statement and reprepares/resends
///   once if the first backend response to the `Bind`/`Execute` batch is a
///   `Bind`-phase `ErrorResponse` with SQLSTATE `0A000` from
///   `RevalidateCachedQuery` or SQLSTATE `26000` (before `BindComplete`, so
///   before PostgreSQL starts `Execute`). A second consecutive stale-plan
///   `Bind` failure, or any `0A000`/`26000` error raised during `Execute`
///   after `BindComplete`, is returned without resending. Batter cannot
///   disable that upstream `Bind`-phase retry.
///   Retirement detaches and drops the local socket without `Terminate`; it
///   neither cancels an in-flight server statement nor authorizes replay. For
///   reusable hot read paths, use [`crate::PgQueryHandle`].
///
/// Migration: Pass a [`PgDecisionQuery`] instead of a raw SQLx query;
/// `PgDecisionQuery` owns its encoded parameters directly (replacing the former
/// `PgNativeQuery::take_bound_arguments` step, while explicit argument
/// extraction from a concrete native query uses
/// `sqlx::Execute::take_arguments(&mut query)`). `within` now starts `maximum`
/// on first poll rather than at construction, and `fetch_one` / `fetch_optional`
/// return [`PgDecisionError::MultipleRows`] when more than one row is returned.
///
/// ```no_run
/// use batter_core::operation::OperationContext;
/// use batter_sqlx::{PgDecisionQuery, PgDecisionRead, PgProfiledPool};
/// use std::time::Duration;
/// # async fn send_request() {}
/// # async fn example(database: &PgProfiledPool, context: &OperationContext, id: i64)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// let decision =
///     PgDecisionRead::within(database, context, Duration::from_millis(500), "request.decide")?;
/// let pending: bool = decision
///     .fetch_one(
///         PgDecisionQuery::scalar("SELECT state = 'pending' FROM requests WHERE id = $1")
///             .bind(id),
///     )
///     .await?;
/// if pending {
///     // Nothing was awaited between the observed result and this point, though
///     // another writer can still change `requests` after Sync; use `execute`
///     // with a conditional `UPDATE` when the caller must claim exclusive ownership.
///     send_request().await;
/// }
/// # Ok(()) }
/// ```
///
/// A plain pool, whose returned sessions may still hold a transaction, is not
/// accepted:
///
/// ```compile_fail,E0308
/// fn plain(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext) {
///     let _ = batter_sqlx::PgDecisionRead::within(
///         pool, context, std::time::Duration::from_secs(1), "plain",
///     );
/// }
/// ```
///
/// The read takes a [`PgDecisionQuery`], never a closure over a session:
///
/// ```compile_fail,E0308
/// async fn closure(decision: batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision
///         .fetch_one(async |_: &mut batter_sqlx::PgSession<'_>| 1_i64)
///         .await;
/// }
/// ```
///
/// nor a session handle:
///
/// ```compile_fail,E0308
/// async fn session(
///     decision: batter_sqlx::PgDecisionRead<'_>,
///     session: &mut batter_sqlx::PgSession<'_>,
/// ) {
///     let _ = decision.fetch_one(session).await;
/// }
/// ```
///
/// and it offers no executor for further SQL:
///
/// ```compile_fail,E0599
/// fn executor(decision: &mut batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision.executor();
/// }
/// ```
///
/// Each fetch method consumes the read, so a second statement cannot follow:
///
/// ```compile_fail,E0382
/// async fn twice(decision: batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision
///         .fetch_one(batter_sqlx::PgDecisionQuery::scalar::<i64>("SELECT 1"))
///         .await;
///     let _ = decision
///         .execute(batter_sqlx::PgDecisionQuery::new("SELECT 2"))
///         .await;
/// }
/// ```
///
/// and the read cannot be copied to send one:
///
/// ```compile_fail,E0599
/// fn copy(decision: batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision.clone();
/// }
/// ```
#[must_use = "a decision read sends nothing until one consuming fetch method is awaited"]
pub struct PgDecisionRead<'pool> {
    database: &'pool PgProfiledPool,
    parent: OperationContext,
    maximum: Duration,
    operation: &'static str,
}

impl<'pool> PgDecisionRead<'pool> {
    /// Select a profiled pool and validate a positive budget for one decision.
    ///
    /// A zero `maximum`, or one longer than a year, is rejected immediately
    /// with [`ConfigurationError`]. Construction and an unpolled fetch acquire
    /// nothing; the child deadline (`first_poll + maximum`, clamped to
    /// `parent.deadline()`) begins when the consuming fetch or execute future
    /// is first polled and is then fixed across acquisition and statement
    /// execution.
    ///
    /// Migration: `maximum` now starts on the first poll of the consuming
    /// decision future rather than eagerly when `within` is called.
    pub fn within(
        database: &'pool PgProfiledPool,
        parent: &OperationContext,
        maximum: Duration,
        operation: &'static str,
    ) -> Result<Self, ConfigurationError> {
        let _ = parent.child(maximum)?;
        Ok(Self {
            database,
            parent: parent.clone(),
            maximum,
            operation,
        })
    }

    /// Return the single decoded row after the full response succeeds.
    ///
    /// Zero rows yield [`PgDecisionError::Statement`] carrying SQLx's
    /// `RowNotFound`. More than one row fails closed with
    /// [`PgDecisionError::MultipleRows`] without running the row decoder.
    ///
    /// Migration: For a final decision, replace `query.fetch_one_on(connection)`,
    /// `query.fetch_one_with(executor)`, or a `PgNativeQuery` argument with
    /// `decision.fetch_one(query)` taking a [`PgDecisionQuery`], and handle
    /// [`PgDecisionError::MultipleRows`] when a query is not unique.
    pub async fn fetch_one<D: PgDecisionDecode>(
        self,
        query: PgDecisionQuery<D>,
    ) -> Result<D::Output, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide::<D, FetchOne>(self, query));
        read.await
    }

    /// Return the single decoded row after the full response succeeds, or
    /// `None` for zero rows. More than one row fails closed with
    /// [`PgDecisionError::MultipleRows`] without running the row decoder.
    ///
    /// Migration: For a final decision, replace `query.fetch_optional_on(connection)`,
    /// `query.fetch_optional_with(executor)`, or a `PgNativeQuery` argument with
    /// `decision.fetch_optional(query)` taking a [`PgDecisionQuery`], and handle
    /// [`PgDecisionError::MultipleRows`] when a query can match >1 row.
    pub async fn fetch_optional<D: PgDecisionDecode>(
        self,
        query: PgDecisionQuery<D>,
    ) -> Result<Option<D::Output>, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide::<D, FetchOptional>(self, query));
        read.await
    }

    /// Buffer all raw rows through successful completion of the response,
    /// retire the connection, and decode them in order. A database or transport
    /// error drops the buffer before any decoder runs. Bound the result set in
    /// SQL to limit memory.
    ///
    /// Migration: For a final decision, replace `query.fetch_all_on(connection)`,
    /// `query.fetch_all_with(executor)`, or a `PgNativeQuery` argument with
    /// `decision.fetch_all(query)` taking a [`PgDecisionQuery`].
    ///
    /// ```no_run
    /// # async fn example(database: &batter_sqlx::PgProfiledPool,
    /// #     context: &batter_core::operation::OperationContext, batch: i64)
    /// # -> Result<Vec<i64>, Box<dyn std::error::Error>> {
    /// let decision = batter_sqlx::PgDecisionRead::within(
    ///     database, context, std::time::Duration::from_millis(500), "batch.decide",
    /// )?;
    /// let pending_batch: Vec<i64> = decision
    ///     .fetch_all(
    ///         batter_sqlx::PgDecisionQuery::scalar(
    ///             "SELECT id FROM requests WHERE batch = $1 AND state = 'pending' ORDER BY id LIMIT 100",
    ///         )
    ///         .bind(batch),
    ///     )
    ///     .await?;
    /// # Ok(pending_batch) }
    /// ```
    pub async fn fetch_all<D: PgDecisionDecode>(
        self,
        query: PgDecisionQuery<D>,
    ) -> Result<Vec<D::Output>, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide::<D, FetchAll>(self, query));
        read.await
    }

    /// Execute an unmapped statement and return affected-row information after
    /// `CommandComplete` and `ReadyForQuery`.
    ///
    /// Accepts runtime-built [`PgDecisionQuery::new`] (`D = ()`) and
    /// compile-time-checked [`crate::decision_query_execute!`]
    /// (`D = PgCheckedExecute`). A conditional write decided by its row count
    /// commits in its own implicit transaction; after an interruption at
    /// [`PgDecisionStage::Statement`] it may have committed. Queries carrying
    /// a row decoder (`scalar`, `column`, `map`, `try_map`,
    /// [`crate::decision_query_scalar!`], [`crate::decision_query_as!`]) are
    /// rejected at compile time instead of discarding their decoder.
    ///
    /// Migration: For a final decision, replace `query.execute_on(connection)`,
    /// `query.execute_with(executor)`, or a `PgNativeQuery` argument with
    /// `decision.execute(query)` taking [`crate::decision_query_execute!`] or
    /// an unmapped [`PgDecisionQuery::new`].
    ///
    /// ```no_run
    /// # async fn example(database: &batter_sqlx::PgProfiledPool,
    /// #     context: &batter_core::operation::OperationContext, id: i64)
    /// # -> Result<bool, Box<dyn std::error::Error>> {
    /// let decision = batter_sqlx::PgDecisionRead::within(
    ///     database, context, std::time::Duration::from_millis(500), "request.claim",
    /// )?;
    /// let claimed = decision
    ///     .execute(
    ///         batter_sqlx::PgDecisionQuery::new(
    ///             "UPDATE requests SET state = 'sending' WHERE id = $1 AND state = 'pending'",
    ///         )
    ///         .bind(id),
    ///     )
    ///     .await?
    ///     .rows_affected()
    ///     == 1;
    /// # Ok(claimed) }
    /// ```
    pub async fn execute<D: PgDecisionExecute>(
        self,
        query: PgDecisionQuery<D>,
    ) -> Result<PgQueryResult, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide::<D, Execute>(self, query));
        read.await
    }
}

impl fmt::Debug for PgDecisionRead<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionRead")
    }
}

async fn decide<D, M>(
    read: PgDecisionRead<'_>,
    query: PgDecisionQuery<D>,
) -> Result<M::Output, PgDecisionError>
where
    D: Send,
    M: Mode<D>,
{
    let PgDecisionRead {
        database,
        parent,
        maximum,
        operation,
    } = read;
    // Start the validated child allowance on first poll, clamped to parent.
    let context = parent
        .child(maximum)
        .unwrap_or_else(|_| parent.child_until(parent.deadline()))
        .into_context();
    let (sql, arguments, decode) = query.into_parts();
    let reached = Mutex::new(PgDecisionStage::Acquisition);
    let progress = &reached;
    let boundary = context
        .run_resolved(
            operation,
            move |scope| async move {
                let arguments = arguments.map_err(|e| Stop::Failed(Native::Arguments(e)))?;
                phases::run(
                    &scope,
                    async {
                        let connection = crate::acquire(database.pool())
                            .await
                            .map_err(Native::Acquisition)?;
                        Ok(PgLease {
                            connection: Some(connection),
                        })
                    },
                    async move |mut lease: PgLease| {
                        let prepared = Prepared::new(lease.connection_mut())
                            .ok_or(Native::StatementCacheDisabled)?;
                        *progress.lock().expect("private decision stage") =
                            PgDecisionStage::Statement;
                        let wire = M::run(prepared, sql, arguments).await;
                        drop(lease);
                        let wire = wire.map_err(|failure| match failure {
                            WireFailure::NoCommand => Native::NoCommand,
                            WireFailure::MultipleRows => Native::MultipleRows,
                            WireFailure::Sqlx(error) => Native::Statement(error),
                        })?;
                        M::decode(decode, wire).map_err(Native::Statement)
                    },
                )
                .await
            },
            |boundary| match boundary {
                Ok(output) => Ok(output),
                Err(OperationError::Failed(Stop::Failed(native))) => {
                    Err(OperationError::Failed(native))
                }
                Err(
                    OperationError::Failed(Stop::Interrupted(reason))
                    | OperationError::Interrupted(reason),
                ) => Err(OperationError::Interrupted(reason)),
            },
        )
        .await;
    boundary.map_err(|error| match error {
        OperationError::Failed(Native::Arguments(error)) => {
            PgDecisionError::Arguments(error.into())
        }
        OperationError::Failed(Native::StatementCacheDisabled) => {
            PgDecisionError::StatementCacheDisabled
        }
        OperationError::Failed(Native::NoCommand) => PgDecisionError::NoCommand,
        OperationError::Failed(Native::MultipleRows) => PgDecisionError::MultipleRows,
        OperationError::Failed(Native::Acquisition(error)) => {
            PgDecisionError::Acquisition(error.into())
        }
        OperationError::Failed(Native::Statement(error)) => {
            PgDecisionError::Statement(error.into())
        }
        OperationError::Interrupted(reason) => PgDecisionError::Interrupted {
            reason,
            stage: *reached.lock().expect("private decision stage"),
        },
    })
}

enum Native {
    Arguments(sqlx::Error),
    Acquisition(sqlx::Error),
    NoCommand,
    MultipleRows,
    StatementCacheDisabled,
    Statement(sqlx::Error),
}

enum Stop {
    Failed(Native),
    Interrupted(Interruption),
}
