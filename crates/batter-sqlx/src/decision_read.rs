mod bind;
mod column;
mod error;
mod phases;
mod prepared;
mod query;

pub use bind::PgDecisionBind;
pub use column::try_get_unique;
pub use error::{PgDecisionError, PgDecisionStage};
pub use query::{
    PgDecisionColumn, PgDecisionDecode, PgDecisionMap, PgDecisionQuery, PgDecisionScalar,
};

use crate::{PgLease, PgProfiledPool, SendFuture};
use batter_core::{
    ConfigurationError,
    operation::{Interruption, OperationContext, OperationError},
};
use prepared::{Execute, FetchAll, FetchOne, FetchOptional, Mode, Prepared, WireFailure};
use sqlx::postgres::PgQueryResult;
use std::{fmt, sync::Mutex, time::Duration};

/// Single-command, single-use decision read on a [`PgProfiledPool`] whose connection retires on
/// every outcome. Accepts an OID-bound [`PgDecisionQuery`], enforces single-row cardinality,
/// and fails closed on empty queries, multi-command SQL, or disabled statement caches.
/// Implicit transaction locks end at `Sync`; retirement drops the socket without server cancel.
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
/// ```compile_fail,E0308
/// fn plain(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext) {
///     let _ = batter_sqlx::PgDecisionRead::within(
///         pool, context, std::time::Duration::from_secs(1), "plain",
///     );
/// }
/// ```
///
/// ```compile_fail,E0308
/// async fn closure(decision: batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision
///         .fetch_one(async |_: &mut batter_sqlx::PgSession<'_>| 1_i64)
///         .await;
/// }
/// ```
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
/// ```compile_fail,E0599
/// fn executor(decision: &mut batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision.executor();
/// }
/// ```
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
    /// Bind a `PgProfiledPool` and validate a positive budget (`<= 1 year`) starting on the
    /// consuming future's first poll. Rejects invalid budgets with [`ConfigurationError`].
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

    /// Return the single decoded row. Yields [`PgDecisionError::Statement`] (`RowNotFound`) for
    /// zero rows and fails closed with [`PgDecisionError::MultipleRows`] for more than one.
    pub async fn fetch_one<D: PgDecisionDecode>(
        self,
        query: PgDecisionQuery<D>,
    ) -> Result<D::Output, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide::<D, FetchOne>(self, query));
        read.await
    }

    /// Return the single decoded row or `None` for zero rows; fails closed with
    /// [`PgDecisionError::MultipleRows`] when more than one row is returned.
    pub async fn fetch_optional<D: PgDecisionDecode>(
        self,
        query: PgDecisionQuery<D>,
    ) -> Result<Option<D::Output>, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide::<D, FetchOptional>(self, query));
        read.await
    }

    /// Buffer all raw rows until the statement completes, retire the connection, and decode them
    /// in order; bound the SQL result set, as errors discard the buffer before decoding.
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

    /// Execute an unmapped [`PgDecisionQuery::new`] statement and return affected-row counts.
    /// Interruption at [`PgDecisionStage::Statement`] may have committed an implicit write.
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
    pub async fn execute(self, query: PgDecisionQuery) -> Result<PgQueryResult, PgDecisionError> {
        let read: SendFuture<'_, _> = Box::pin(decide::<(), Execute>(self, query));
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
    D: PgDecisionDecode,
    M: Mode<D>,
{
    let PgDecisionRead {
        database,
        parent,
        maximum,
        operation,
    } = read;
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
