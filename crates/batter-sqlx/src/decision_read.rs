//! One prepared decision command on a connection retired for every outcome.
mod column;
mod error;
mod phases;
mod prepared;

pub use column::try_get_unique;
pub use error::{PgDecisionError, PgDecisionStage};

use crate::{
    PgLease, PgNativeQuery, PgProfiledPool, SendFuture,
    native_query::Dispatch,
    pooled_query::{Execute, FetchAll, FetchOne, FetchOptional, NativeCall},
};
use batter_core::{
    ConfigurationError,
    operation::{Interruption, OperationContext, OperationError},
};
use prepared::{Completion, Prepared};
use sqlx::postgres::PgQueryResult;
use std::{fmt, sync::Mutex, time::Duration};

/// The canonical read for a last decision before an irreversible external
/// effect: exactly one prepared SQL command on a connection that is retired for
/// every outcome, with nothing awaited after its result.
///
/// [`Self::within`] takes a [`PgProfiledPool`] and derives one parent-clamped
/// budget that bounds acquisition and the statement together. Each fetch
/// method consumes the read and takes exactly one sealed [`PgNativeQuery`]
/// value (SQLx `Query`, `Map` or `QueryScalar`).
///
/// The read enforces:
///
/// - **One command.** Before acquiring, it takes the value's bind arguments. A
///   value whose arguments were already taken (through
///   `sqlx::Execute::take_arguments`) would run through SQLx's simple query
///   protocol, which executes every command in its text, so the read refuses it
///   with [`PgDecisionError::ArgumentsTaken`] and sends nothing. Otherwise the
///   value reaches the connection only through the read's own SQLx executor,
///   which hands SQLx the statement with those arguments; SQLx can then only use
///   the extended protocol, whose Parse admits one command (PostgreSQL refuses
///   more with SQLSTATE 42601 before running any). The executor accepts a result
///   only after PostgreSQL reported a completed command: a text with none, such
///   as an empty one or only a comment, gets EmptyQueryResponse instead, and the
///   read reports [`PgDecisionError::NoCommand`] rather than an empty result. It
///   requires an enabled SQLx statement cache on the acquired connection.
///   With a disabled cache the read returns [`PgDecisionError::StatementCacheDisabled`]
///   before sending the decision. It always prepares a named statement
///   and never reuses a value's prepared metadata: SQLx describes the statement
///   on the decision connection, so SQLx's own column metadata (names, types
///   and order, which access by column name uses) is that connection's, never
///   another connection's. A mapper that reads columns by position is the
///   caller's obligation below. This bound is about the decision statement;
///   SQLx's own preparation statements, below, are separate.
/// - **A known start state on a session-affine endpoint.** As [`PgProfiledPool`]
///   requires, the deployment must keep the SQLx connection on one PostgreSQL
///   backend across profile verification and the decision. On that endpoint
///   the read acquires only through the profiled pool,
///   whose library-owned SQLx hooks control every way a session reaches it (its
///   constructors replace any caller hooks). A new connection runs
///   `after_connect` (`ROLLBACK`, statement-cache clear, `DISCARD ALL`,
///   `SET ROLE`, the declared settings, one verification) before acquisition
///   returns it. An idle connection was admitted only after `after_release`
///   ran that same reset and verification on the returned checkout, or after
///   `after_connect` when SQLx opened it to keep `min_connections`; acquisition
///   then runs `before_acquire`, which verifies the profile again. A failed hook
///   discards the session. So a transaction that earlier work left open, raw
///   `BEGIN` included, was rolled back before the session became idle. A plain
///   [`sqlx::PgPool`] has no such owner (SQLx's release ping does not end a raw
///   transaction), so the read does not accept one.
/// - **Nothing of its own around the statement.** It adds no `BEGIN`,
///   savepoint or validation statement. Acquisition (the pool's reset and
///   profile checks, SQLx's idle-connection ping when enabled) and SQLx's own
///   preparation of the statement precede it. That preparation runs catalog
///   lookups of its own, as simple queries, for custom types missing from the
///   connection's SQLx caches (`after_connect` and `after_release` clear
///   SQLx's name-to-OID cache while keeping its OID-keyed caches):
///   - before Parse, by name, for the arguments' own types;
///   - between Parse and Bind, by OID, for the parameter and result types
///     PostgreSQL describes;
///   - between Parse and Bind, by name, for types nested in composite or array
///     arguments, which SQLx checks on every execution, a statement it has
///     prepared before included, and looks up only on a cache miss.
///
///   The lookups by name are built from the type metadata the arguments carry
///   (what that metadata may contain is the caller's obligation below). A
///   simple query between Parse and Bind would destroy an unnamed statement,
///   so the read always names its statement.
/// - **Retirement, with no await after the result.** In the poll that observes
///   the statement's result, the connection is detached from the pool and
///   dropped, and the result is returned. The connection never returns to the
///   pool and no normalization handshake runs; failure and interruption
///   retire it too.
/// - **Precedence.** Acquisition and statement execution each check the exact
///   clock and cancellation before every poll, including when acquisition
///   completes and the statement would start in the same poll. An interruption present when a
///   poll begins therefore wins over a result that poll has not read, even
///   within the timer's millisecond rounding, and the read reports
///   [`PgDecisionError::Interrupted`] with the stage reached. A result observed
///   by a poll that began in time is returned even if cancellation or the
///   deadline arrives during that poll, since no cleanup follows that could
///   replace it.
///
/// What rests on the caller, on PostgreSQL and on SQLx:
///
/// - **Positional mappers.** A query macro (`query!`, `query_as!`) reads each
///   field at its build-time ordinal, even after a fresh description. For a
///   known type, `try_get_unchecked` skips the runtime SQL type check and
///   still calls `Decode`. Incompatible bytes can yield an error or a wrong
///   value. List columns in the expected order and use explicit SQL casts
///   where needed to keep their types compatible. If the order can vary,
///   give decision fields distinct SQL aliases and use [`try_get_unique`]
///   to reject an absent or ambiguous name before decoding.
/// - **Static schema type metadata.** SQLx 0.9 builds its lookups by name as
///   simple-query SQL text (where PostgreSQL is not restricted to a single
///   command): before Parse for an argument's own type, and between Parse and
///   Bind for a type nested in a composite or array argument. A `PgTypeInfo`
///   from `Encode::produces` or `offline` deserialization can hold a runtime
///   string, and SQLx 0.9 formats declared array element names directly into
///   those `E'...'` literals without quoting or escaping, so delimiter
///   characters alter the lookup SQL text instead of being bound as data.
///   `PgArguments` keeps its type list private to `sqlx-postgres`, so the read
///   cannot validate it: argument type metadata must come only from fixed
///   application schema definitions, never external strings. The one-command
///   bound covers the decision statement; SQLx's lookups stay SQLx's own
///   preparation statements.
/// - **The command's own transaction semantics.** An ordinary query or DML
///   statement runs in its own implicit transaction, which closes at the
///   statement's `Sync` before the server waits for another message, so a
///   server `idle_in_transaction_session_timeout` has nothing to end. The
///   profile's `statement_timeout` and `transaction_timeout` bound it on the
///   server only when they are nonzero; the read's budget bounds only the local
///   wait.
///   `BEGIN` or `START TRANSACTION` leaves a transaction open at Sync.
///   `CALL` or `DO` can commit or roll back
///   transactions of its own. The read cannot observe either: SQLx 0.9 does
///   not expose the transaction status the server reports after the command,
///   and asking with another statement would await after the result. Passing
///   such a command is application misuse.
/// - **Row visibility.** Under READ COMMITTED, an ordinary nonlocking `SELECT`
///   reads table rows from its statement-start snapshot. Each query inside a
///   `VOLATILE` function can take a fresh snapshot. An `UPDATE`, `DELETE` or
///   locking read such as `SELECT … FOR UPDATE` can wait for a concurrent
///   writer, then recheck its predicate on the newer target row while other
///   rows still come from the original snapshot. A locking read can therefore
///   return row versions that were never committed together.
///   Use [`crate::PgReadOnlySnapshot`] for read-only inspection across queries.
/// - **What the command does.** SQL text is checked by PostgreSQL, not by the
///   read, and a write it performs commits with it.
/// - **SQLx 0.9.1's protocol and pool.** The adapter pins `sqlx-postgres` to
///   `=0.9.1`. Because the read runs outside an explicit transaction, SQLx
///   0.9.1 automatically invalidates the statement and reprepares/resends once
///   if the first backend response to the `Bind`/`Execute` batch is a
///   `Bind`-phase `ErrorResponse` with SQLSTATE `0A000` from
///   `RevalidateCachedQuery` or SQLSTATE `26000` (before `BindComplete`, so
///   before PostgreSQL starts `Execute`). A second consecutive stale-plan
///   `Bind` failure, or any `0A000`/`26000` error raised during `Execute`
///   after `BindComplete`, is returned without resending. Batter cannot
///   disable that upstream `Bind`-phase retry.
///   The one-command rule relies on SQLx
///   sending a value that carries arguments through Parse, Bind and Execute; the
///   start state on SQLx running the profiled pool's hooks on every path to
///   acquisition; an `Ok` that follows the server's acknowledgement on SQLx
///   ending the statement's response stream at ReadyForQuery, which the read
///   drains before it returns a row; the completed-command check on SQLx
///   yielding a query result only for CommandComplete; and retirement on
///   `PoolConnection::detach` releasing the connection at once and its drop
///   closing the socket without a message. The crate's wire-transcript and live
///   tests observe each on the locked SQLx version.
///
/// It does not give:
///
/// - a transaction beyond the command's implicit one. A write commits when the
///   statement completes; an observed `Ok` follows the server's
///   acknowledgement, and an interrupted write may still commit;
/// - a snapshot shared with any later statement, including another decision
///   read: each read is one statement on its own connection;
/// - a lock held after the statement ends: its row locks end with its implicit
///   transaction. A session-level lock belongs to the backend until released
///   or disconnected. A session pooler can retain that backend after retirement;
/// - any proof about what the caller awaits after it returns: the state it
///   read can change as soon as the statement ends;
/// - connection reuse: each call consumes one physical connection that the
///   pool must replace, so it is not for hot read paths ([`crate::PgQueryHandle`]
///   is).
///
/// Retirement releases local pool capacity only. It neither cancels a statement
/// the server is still running nor proves that it stopped, and no outcome
/// authorizes a retry.
///
/// [`PgLease::with_connection`] and [`crate::PgQueryHandle`] are not this read:
/// after their result they await a `BEGIN`/`ROLLBACK` pool-return handshake,
/// so another await, which can be interrupted or fail, sits between the
/// decision and the effect. [`PgLease::with_retiring_connection`] retires
/// without that await but runs a closure over a [`crate::PgSession`], so a
/// decision can span several statements or open a transaction that a server
/// `idle_in_transaction_session_timeout` ends.
///
/// The name states the purpose. The disposition is that of
/// [`PgLease::with_retiring_connection`] and the fetch vocabulary that of
/// [`crate::PgQueryHandle`].
///
/// Migration: Pass the intact query to this read, which performs the former
/// `PgNativeQuery::take_bound_arguments` step during execution. For explicit
/// argument extraction from a concrete native query, use
/// `sqlx::Execute::take_arguments(&mut query)`.
///
/// ```no_run
/// use batter_core::operation::OperationContext;
/// use batter_sqlx::{PgDecisionRead, PgProfiledPool};
/// use std::time::Duration;
/// # async fn send_request() {}
/// # async fn example(database: &PgProfiledPool, context: &OperationContext, id: i64)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// let decision =
///     PgDecisionRead::within(database, context, Duration::from_millis(500), "request.decide")?;
/// let pending: bool = decision
///     .fetch_one(
///         sqlx::query_scalar("SELECT state = 'pending' FROM requests WHERE id = $1").bind(id),
///     )
///     .await?;
/// if pending {
///     // Nothing was awaited between the observed result and this point.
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
/// The read takes a query value, never a closure over a session:
///
/// ```compile_fail,E0277
/// async fn closure(decision: batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision
///         .fetch_one(async |_: &mut batter_sqlx::PgSession<'_>| 1_i64)
///         .await;
/// }
/// ```
///
/// nor a session handle:
///
/// ```compile_fail,E0277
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
///     let _ = decision.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 1")).await;
///     let _ = decision.execute(sqlx::query("SELECT 2")).await;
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
    context: OperationContext,
    operation: &'static str,
}

impl<'pool> PgDecisionRead<'pool> {
    /// Select a profiled pool and a positive budget, clamped to the parent's
    /// deadline, for one decision.
    ///
    /// Acquisition and the statement share that absolute deadline and the
    /// parent's cancellation, as with [`crate::PgQueryHandle::within`]. A zero
    /// `maximum`, or one longer than a year, is a [`ConfigurationError`].
    /// Construction and an unpolled fetch acquire nothing; the budget starts
    /// now, so derive the read just before the decision it bounds.
    pub fn within(
        database: &'pool PgProfiledPool,
        parent: &OperationContext,
        maximum: Duration,
        operation: &'static str,
    ) -> Result<Self, ConfigurationError> {
        Ok(Self {
            database,
            context: parent.child(maximum)?.into_context(),
            operation,
        })
    }

    /// Return the first row after the full response succeeds. Zero rows yield
    /// [`PgDecisionError::Statement`] carrying SQLx's `RowNotFound`. Additional
    /// rows are discarded. Enforce uniqueness in SQL or the schema when the
    /// decision requires it, including for writes with `RETURNING`.
    ///
    /// Migration: For a final decision, replace `query.fetch_one_on(connection)` or
    /// `query.fetch_one_with(executor)` with `decision.fetch_one(query)`.
    pub async fn fetch_one<Q: PgNativeQuery>(self, query: Q) -> Result<Q::Output, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide(self, query, FetchOne));
        read.await
    }

    /// Return the first row after the full response succeeds, or `None` for zero
    /// rows. Additional rows are discarded.
    ///
    /// Migration: For a final decision, replace `query.fetch_optional_on(connection)` or
    /// `query.fetch_optional_with(executor)` with `decision.fetch_optional(query)`.
    pub async fn fetch_optional<Q: PgNativeQuery>(
        self,
        query: Q,
    ) -> Result<Option<Q::Output>, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide(self, query, FetchOptional));
        read.await
    }

    /// Buffer the raw rows through successful completion of the response, then
    /// decode or map them in order. A database or transport error drops the
    /// buffer before any mapper runs. Bound the result set in SQL to limit
    /// memory for the buffered rows and the output vector. This batch selects
    /// the first 100 pending IDs in ID order, or fewer if fewer match.
    ///
    /// Migration: For a final decision, replace `query.fetch_all_on(connection)` or
    /// `query.fetch_all_with(executor)` with `decision.fetch_all(query)`.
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
    ///         sqlx::query_scalar(
    ///             "SELECT id FROM requests WHERE batch = $1 AND state = 'pending' ORDER BY id LIMIT 100",
    ///         ).bind(batch),
    ///     )
    ///     .await?;
    /// # Ok(pending_batch) }
    /// ```
    pub async fn fetch_all<Q: PgNativeQuery>(
        self,
        query: Q,
    ) -> Result<Vec<Q::Output>, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide(self, query, FetchAll));
        read.await
    }

    /// Execute and return affected-row information, discarding rows and
    /// mappers as native `Executor::execute` does. A conditional write decided
    /// by its row count commits in its own implicit transaction; after an
    /// interruption at [`PgDecisionStage::Statement`] it may have committed.
    /// The example predicates on the target row alone. If PostgreSQL waits
    /// for another writer, it rechecks that row's state before updating it.
    ///
    /// Migration: For a final decision, replace `query.execute_on(connection)` or
    /// `query.execute_with(executor)` with `decision.execute(query)`.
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
    ///         sqlx::query("UPDATE requests SET state = 'sending' WHERE id = $1 AND state = 'pending'")
    ///             .bind(id),
    ///     )
    ///     .await?
    ///     .rows_affected()
    ///     == 1;
    /// # Ok(claimed) }
    /// ```
    pub async fn execute<Q: PgNativeQuery>(
        self,
        query: Q,
    ) -> Result<PgQueryResult, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide(self, query, Execute));
        read.await
    }
}

impl fmt::Debug for PgDecisionRead<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionRead")
    }
}

// The one acquisition, statement and retirement path behind every fetch shape.
async fn decide<Q: PgNativeQuery, C: NativeCall<Q>>(
    read: PgDecisionRead<'_>,
    mut query: Q,
    call: C,
) -> Result<C::Output, PgDecisionError> {
    let PgDecisionRead {
        database,
        context,
        operation,
    } = read;
    // The progress an interruption reports: Acquisition until SQLx receives
    // the statement, then Statement. No other transition exists.
    let reached = Mutex::new(PgDecisionStage::Acquisition);
    let progress = &reached;
    let boundary = context
        .run_resolved(
            operation,
            move |scope| async move {
                // Without bind arguments SQLx would take the simple query
                // protocol, which runs every command in the text.
                let arguments = match Q::Driver::take_arguments(&mut query) {
                    Ok(Some(arguments)) => arguments,
                    Ok(None) => return Err(Stop::Failed(Native::ArgumentsTaken)),
                    Err(error) => {
                        let error = sqlx::Error::Encode(error);
                        return Err(Stop::Failed(Native::Arguments(error)));
                    }
                };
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
                        let mut completion = Completion::AwaitingCommand;
                        let executor =
                            Prepared::new(lease.connection_mut(), arguments, &mut completion)
                                .ok_or(Native::StatementCacheDisabled)?;
                        *progress.lock().expect("private decision stage") =
                            PgDecisionStage::Statement;
                        let result = call.call(query, executor).await;
                        drop(lease);
                        result.map_err(|error| match completion {
                            Completion::NoCommand => Native::NoCommand,
                            Completion::AwaitingCommand | Completion::CommandComplete => {
                                Native::Statement(error)
                            }
                        })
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
        OperationError::Failed(Native::ArgumentsTaken) => PgDecisionError::ArgumentsTaken,
        OperationError::Failed(Native::Arguments(error)) => {
            PgDecisionError::Arguments(error.into())
        }
        OperationError::Failed(Native::StatementCacheDisabled) => {
            PgDecisionError::StatementCacheDisabled
        }
        OperationError::Failed(Native::NoCommand) => PgDecisionError::NoCommand,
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

// A native outcome without a result: refused or unencodable before acquiring,
// a response without a command, or a SQLx error.
enum Native {
    ArgumentsTaken,
    Arguments(sqlx::Error),
    Acquisition(sqlx::Error),
    NoCommand,
    StatementCacheDisabled,
    Statement(sqlx::Error),
}

// How the work stopped without a result. Interruptions the exact check finds
// join the boundary's own before telemetry records the operation.
enum Stop {
    Failed(Native),
    Interrupted(Interruption),
}
