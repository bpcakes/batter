//! One autocommitted decision statement on a connection retired for every outcome.
use crate::{
    PgLease, PgNativeQuery, PgProfiledPool, SendFuture, SqlxFailure,
    pooled_query::{Execute, FetchAll, FetchOne, FetchOptional, NativeCall},
};
use batter_core::{
    ConfigurationError,
    operation::{Interruption, OperationContext, OperationError},
};
use sqlx::postgres::PgQueryResult;
use std::{error::Error, fmt, sync::Mutex, time::Duration};

/// The canonical read for a last decision before an irreversible external
/// effect: one autocommitted statement on a connection that is retired for
/// every outcome, with nothing awaited after its result.
///
/// [`Self::within`] takes a [`PgProfiledPool`] and derives one parent-clamped
/// budget that bounds acquisition and the statement together. Each fetch
/// method consumes the read and takes exactly one sealed [`PgNativeQuery`]
/// value (SQLx `Query`, `Map` or `QueryScalar`), which SQLx always sends through
/// the extended query protocol: one SQL command per statement. The read adds no
/// `BEGIN`, savepoint or validation statement around it. In the poll that
/// observes the statement's result, the connection is detached from the pool
/// and dropped, and the result is returned: the connection never returns to
/// the pool, no normalization handshake runs and nothing is awaited after the
/// result. Acquisition (the pool's reset and profile checks, and SQLx's
/// idle-connection ping when enabled) and SQLx's own statement preparation,
/// including catalog lookups for custom types it has not cached, precede the
/// statement; nothing follows it.
///
/// The statement starts in a session with no open transaction, under the
/// pool's verified [`crate::PgSessionProfile`]. The read acquires only through
/// a profiled pool, whose three library-owned SQLx hooks own every way a
/// session reaches it (its constructors replace any caller hooks):
///
/// - a new connection runs `after_connect` before acquisition returns it:
///   `ROLLBACK`, statement-cache clear, `DISCARD ALL`, `SET ROLE`, the declared
///   settings and one verification;
/// - an idle connection was admitted to the idle queue only after
///   `after_release` ran that same reset and verification on the returned
///   checkout, or after `after_connect` when SQLx opened it to keep
///   `min_connections`; acquisition then runs `before_acquire`, which
///   verifies the profile again.
///
/// A transaction that earlier work left open on the pool, raw `BEGIN`
/// included, was therefore rolled back before its session became idle, and a
/// failed hook discards the session instead. A plain [`sqlx::PgPool`] has no
/// such owner: SQLx's release ping does not end a raw transaction, so a
/// statement there could run inside it, and a write that `Ok` reported could
/// roll back at retirement. The read does not accept one.
///
/// Precedence: a result observed by the poll that completes the statement is
/// returned even when cancellation or the deadline arrives during that poll,
/// since no cleanup follows that could replace it. Cancellation or a deadline
/// already present when a poll begins wins over a result that poll has not
/// read, in the order [`OperationContext::run`] documents; the read then
/// reports [`PgDecisionError::Interrupted`] at [`PgDecisionStage::Statement`].
///
/// [`PgLease::with_connection`] and [`crate::PgQueryHandle`] are not this read:
/// after their result they await a `BEGIN`/`ROLLBACK` pool-return handshake,
/// so another await, which can be interrupted or fail, sits between the
/// decision and the effect. [`PgLease::with_retiring_connection`] retires
/// without that await but runs a closure over a [`crate::PgSession`], so a
/// decision can span statements with separate READ COMMITTED snapshots, or
/// open a transaction that a server `idle_in_transaction_session_timeout` ends.
///
/// It does not give:
///
/// - a transaction: the statement runs in its own implicit transaction, which
///   ends with it. A write commits then; an observed `Ok` follows the server's
///   acknowledgement, and an interrupted write may still commit;
/// - a snapshot shared with any later statement, including another decision
///   read: each read is one statement on its own connection;
/// - a lock held after the statement ends: its row locks end with its implicit
///   transaction, and a session-level lock ends with the retired session;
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
/// The implicit transaction closes at the statement's own `Sync`, before the
/// server waits for another message, so a server
/// `idle_in_transaction_session_timeout` has no idle transaction to end; the
/// profile's `statement_timeout` and `transaction_timeout` still bound it.
///
/// The name states the purpose. The disposition is that of
/// [`PgLease::with_retiring_connection`] and the fetch vocabulary that of
/// [`crate::PgQueryHandle`].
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

    /// Fetch exactly one row; absence is a [`PgDecisionError::Statement`]
    /// carrying SQLx's `RowNotFound`.
    pub async fn fetch_one<Q: PgNativeQuery>(self, query: Q) -> Result<Q::Output, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide(self, query, FetchOne));
        read.await
    }

    /// Fetch at most one row.
    pub async fn fetch_optional<Q: PgNativeQuery>(
        self,
        query: Q,
    ) -> Result<Option<Q::Output>, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide(self, query, FetchOptional));
        read.await
    }

    /// Fetch every row the statement returns into SQLx's ordinary in-memory vector.
    ///
    /// ```no_run
    /// # async fn example(database: &batter_sqlx::PgProfiledPool,
    /// #     context: &batter_core::operation::OperationContext, batch: i64)
    /// # -> Result<Vec<i64>, Box<dyn std::error::Error>> {
    /// let decision = batter_sqlx::PgDecisionRead::within(
    ///     database, context, std::time::Duration::from_millis(500), "batch.decide",
    /// )?;
    /// let pending: Vec<i64> = decision
    ///     .fetch_all(
    ///         sqlx::query_scalar("SELECT id FROM requests WHERE batch = $1 AND state = 'pending'")
    ///             .bind(batch),
    ///     )
    ///     .await?;
    /// # Ok(pending) }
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
    query: Q,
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
        .run(operation, move |_| async move {
            // The profiled pool's hooks own the session state acquisition hands out.
            let connection = crate::acquire(database.pool())
                .await
                .map_err(Native::Acquisition)?;
            let mut lease = PgLease {
                connection: Some(connection),
            };
            // Nothing yields between this transition and the statement's first poll.
            *progress.lock().expect("private decision stage") = PgDecisionStage::Statement;
            let outcome = call.call(query, lease.connection_mut()).await;
            // Retire in the poll that observed the outcome: detach and drop the
            // connection without awaiting anything, then return the outcome.
            drop(lease);
            outcome.map_err(Native::Statement)
        })
        .await;
    boundary.map_err(|error| match error {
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

// A native failure and the stage it happened in; interruption is the boundary's.
enum Native {
    Acquisition(sqlx::Error),
    Statement(sqlx::Error),
}

/// How far an interrupted decision read got.
///
/// Only [`Self::Acquisition`] shows that the statement was never sent:
///
/// ```
/// use batter_core::operation::Interruption;
/// use batter_sqlx::{PgDecisionError, PgDecisionStage};
///
/// fn never_sent(error: &PgDecisionError) -> bool {
///     matches!(
///         error,
///         PgDecisionError::Acquisition(_)
///             | PgDecisionError::Interrupted { stage: PgDecisionStage::Acquisition, .. }
///     )
/// }
/// let error = PgDecisionError::Interrupted {
///     reason: Interruption::DeadlineExceeded,
///     stage: PgDecisionStage::Statement,
/// };
/// assert!(!never_sent(&error));
/// assert_eq!(
///     error.to_string(),
///     "PostgreSQL decision read exceeded its deadline after its statement may have been sent",
/// );
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgDecisionStage {
    /// Stopped before a connection was acquired, including before the read
    /// started. SQLx never received the statement, so the server cannot have
    /// run it.
    Acquisition,
    /// Stopped after SQLx received the statement on the acquired connection
    /// and before its result was observed. The server may have received it,
    /// may have run it or may still be running it; an autocommitted write may
    /// commit after the interruption.
    Statement,
}

/// Why a decision read returned no result, as one exhaustive state.
///
/// Debug and Display are fixed and omit native contents. The [`SqlxFailure`]
/// payloads and [`Error::source`] keep the native cause for explicit, trusted
/// inspection. No variant authorizes a retry.
///
/// ```no_run
/// use batter_sqlx::{PgDecisionError, PgDecisionRead, PgDecisionStage};
/// # async fn example(decision: PgDecisionRead<'_>) {
/// match decision.fetch_optional(sqlx::query_scalar::<_, i64>("SELECT 1")).await {
///     Ok(row) => {
///         // Act on the observed result.
///         let _ = row;
///     }
///     Err(PgDecisionError::Acquisition(_))
///     | Err(PgDecisionError::Interrupted { stage: PgDecisionStage::Acquisition, .. }) => {
///         // The statement was never sent.
///     }
///     Err(PgDecisionError::Interrupted { stage: PgDecisionStage::Statement, .. }) => {
///         // It may have run, and a write may have committed: there is no decision.
///     }
///     Err(PgDecisionError::Statement(failure)) => {
///         // Trusted code may inspect failure.native(); class() never authorizes replay.
///         let _ = failure.class();
///     }
/// }
/// # }
/// ```
pub enum PgDecisionError {
    /// The pool supplied no connection, so the statement was never sent: SQLx's
    /// acquisition error, such as a closed pool, a refused login, or its own
    /// acquire timeout, which is also what a profiled pool's repeatedly failing
    /// session setup produces.
    Acquisition(SqlxFailure),
    /// Cancellation or the deadline stopped the read before it observed a result.
    Interrupted {
        /// Which of the two stopped it.
        reason: Interruption,
        /// Whether SQLx could have sent the statement.
        stage: PgDecisionStage,
    },
    /// The statement's native SQLx future returned an error: a database error,
    /// `RowNotFound` from `fetch_one`, a bind or decode error, or a transport
    /// failure, which leaves a write's outcome unknown.
    Statement(SqlxFailure),
}

impl fmt::Debug for PgDecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for PgDecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Acquisition(_) => f.write_str("PostgreSQL decision read acquired no connection"),
            Self::Interrupted { reason, stage } => {
                let reason = match reason {
                    Interruption::Cancelled => "cancelled",
                    Interruption::DeadlineExceeded => "exceeded its deadline",
                };
                let stage = match stage {
                    PgDecisionStage::Acquisition => "before its statement was sent",
                    PgDecisionStage::Statement => "after its statement may have been sent",
                };
                write!(f, "PostgreSQL decision read {reason} {stage}")
            }
            Self::Statement(_) => f.write_str("PostgreSQL decision statement failed"),
        }
    }
}

impl Error for PgDecisionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Acquisition(failure) | Self::Statement(failure) => Some(failure),
            Self::Interrupted { .. } => None,
        }
    }
}
