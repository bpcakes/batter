use crate::{
    PgScopeError, PgScopeFailure, PgScopeLoss, PgScopedSql, PgTransactionError,
    atomic::PgAtomicTransaction,
};
use sqlx::PgPool;
use std::{error::Error, fmt};

/// Run an atomic workflow, releasing output only after `COMMIT` or returning rejections after
/// `ROLLBACK`. Dropping or panicking retires the connection without proving rollback.
/// This resets the session before `BEGIN`. Use [`crate::PgProfiledPool::run_atomic`] to keep the pool's profile.
///
/// ```no_run
/// # async fn example(pool: &sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
/// let id = batter_sqlx::run_atomic(pool, async |scope| {
///     scope.application(async |sql| {
///         sqlx::query_scalar::<_, i64>("INSERT INTO audit_events DEFAULT VALUES RETURNING id")
///             .fetch_one(sql.executor()).await
///     }).await
/// }).await?;
/// // Only an acknowledged commit reaches here.
/// # let _ = id;
/// # Ok(()) }
/// ```
///
/// ```compile_fail
/// # async fn example(pool: &sqlx::PgPool) {
/// let scope = batter_sqlx::run_atomic(pool, async |scope| Ok::<_, ()>(scope)).await;
/// # }
/// ```
///
/// ```compile_fail,E0599
/// async fn rollback(scope: &mut batter_sqlx::PgAtomicScope) {
///     scope.rollback().await;
/// }
/// ```
pub async fn run_atomic<T, E>(
    pool: &PgPool,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    Box::pin(atomic(pool, None, work)).await
}

/// Execute with declared role/path/settings restored and verified after reset,
/// before BEGIN and before invoking the body. Setup failure never runs the body.
pub async fn run_atomic_profiled<T, E>(
    pool: &PgPool,
    profile: &crate::PgSessionProfile,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    Box::pin(atomic(pool, Some(profile), work)).await
}

/// Execute against a [`crate::PgProfiledPool`] without repeating the pool's
/// fresh-connection reset; session verification still runs before BEGIN.
pub async fn run_atomic_profiled_pool<T, E>(
    database: &crate::PgProfiledPool,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    Box::pin(atomic_profiled_pool(database, work)).await
}

pub(crate) async fn atomic<T, E>(
    pool: &PgPool,
    profile: Option<&crate::PgSessionProfile>,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    let owner = PgAtomicTransaction::begin_with_profile(pool, profile)
        .await
        .map_err(PgAtomicError::Begin)?;
    run_scope(owner, work).await
}

pub(crate) async fn atomic_profiled_pool<T, E>(
    database: &crate::PgProfiledPool,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    let owner = PgAtomicTransaction::begin_profiled_pool(database)
        .await
        .map_err(PgAtomicError::Begin)?;
    run_scope(owner, work).await
}

pub(crate) async fn atomic_sql<T, E>(
    database: &crate::PgProfiledPool,
    work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, PgScopeError<E>>> {
    let (owner, savepoint) = PgAtomicTransaction::begin_with_scope(database)
        .await
        .map_err(PgAtomicError::Begin)?;
    let mut scope = PgAtomicScope {
        state: ScopeState::InFlight,
    };
    let result = scope.settle(owner.run_opened(savepoint, work).await);
    scope.finish(result).await
}

async fn run_scope<T, E>(
    owner: PgAtomicTransaction,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    let mut scope = PgAtomicScope::new(owner);
    let result = work(&mut scope).await;
    scope.finish(result).await
}

/// Opaque SQL scope restricted to [`run_atomic`]; cancelling a polled operation permanently
/// invalidates the scope.
pub struct PgAtomicScope {
    state: ScopeState,
}

enum ScopeState {
    Live(PgAtomicTransaction),
    InFlight,
    Poisoned(PgScopeLoss),
}

impl PgAtomicScope {
    pub(crate) fn new(owner: PgAtomicTransaction) -> Self {
        Self {
            state: ScopeState::Live(owner),
        }
    }

    pub(crate) async fn finish<T, E>(self, result: Result<T, E>) -> Result<T, PgAtomicError<T, E>> {
        let owner = match self.state {
            ScopeState::Live(owner) => owner,
            ScopeState::InFlight => {
                return Err(PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
                    result,
                    cause: PgScopeLoss::OperationAbandoned,
                }));
            }
            ScopeState::Poisoned(cause) => {
                return Err(PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
                    result,
                    cause,
                }));
            }
        };
        match result {
            Ok(output) => match owner.commit().await {
                Ok(_) => Ok(output),
                Err(cause) => Err(PgAtomicError::Uncertain(
                    PgAtomicUncertainty::CommitUnconfirmed {
                        output,
                        cause: cause.into_cause(),
                    },
                )),
            },
            Err(rejection) => match owner.rollback().await {
                Ok(_) => Err(PgAtomicError::Rejected(rejection)),
                Err(cause) => Err(PgAtomicError::Uncertain(
                    PgAtomicUncertainty::RollbackUnconfirmed { rejection, cause },
                )),
            },
        }
    }

    pub(crate) fn take_owner(&mut self) -> Result<PgAtomicTransaction, PgScopeLoss> {
        match std::mem::replace(&mut self.state, ScopeState::InFlight) {
            ScopeState::Live(owner) => Ok(owner),
            state => {
                let cause = match state {
                    ScopeState::InFlight => PgScopeLoss::OperationAbandoned,
                    ScopeState::Poisoned(cause) => cause,
                    ScopeState::Live(_) => unreachable!(),
                };
                self.poison(cause.clone());
                Err(cause)
            }
        }
    }

    pub(crate) fn restore(&mut self, owner: PgAtomicTransaction) {
        self.state = ScopeState::Live(owner);
    }

    pub(crate) fn poison(&mut self, cause: PgScopeLoss) {
        self.state = ScopeState::Poisoned(cause);
    }

    /// Run application SQL inside a private savepoint; errors roll back only this operation
    /// unless cleanup fails. Outputs remain provisional until commit.
    pub async fn application<T, E>(
        &mut self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<T, PgScopeError<E>> {
        let owner = self
            .take_owner()
            .map_err(|cause| PgScopeError::Terminal(cause.into()))?;
        let outcome = owner.operation(work).await;
        self.settle(outcome)
    }

    fn settle<T, E>(
        &mut self,
        outcome: Result<(PgAtomicTransaction, Result<T, E>), PgScopeFailure<E>>,
    ) -> Result<T, PgScopeError<E>> {
        match outcome {
            Ok((owner, result)) => {
                self.restore(owner);
                result.map_err(PgScopeError::Application)
            }
            Err(failure) => {
                self.poison(failure.loss());
                Err(PgScopeError::Terminal(failure))
            }
        }
    }
}

/// Exhaustive disposition of a whole atomic workflow. Formatting is redacted;
/// domain outputs and original causes are retained for explicit reconciliation.
pub enum PgAtomicError<T, E> {
    /// Acquisition or setup failed before the callback was invoked.
    Begin(PgTransactionError),
    /// Domain rejection after acknowledged rollback of the original transaction.
    Rejected(E),
    /// Disposition was not acknowledged; retains provisional output/rejection
    /// and its original failure or explicit abandonment reason.
    Uncertain(PgAtomicUncertainty<T, E>),
}

/// Only unacknowledged dispositions. Known begin failures and acknowledged
/// rejections cannot be constructed as members of this type.
/// ```compile_fail,E0308
/// use batter_sqlx::{PgAtomicError, PgAtomicUncertainty};
/// let uncertain: PgAtomicUncertainty<(), ()> = PgAtomicError::Rejected(());
/// ```
pub enum PgAtomicUncertainty<T, E> {
    /// The body succeeded, but commit was not acknowledged. No automatic replay.
    CommitUnconfirmed {
        /// Provisional body output; not evidence of durable effects.
        output: T,
        /// Original completion failure.
        cause: PgTransactionError,
    },
    /// The body rejected, but rollback was not acknowledged.
    RollbackUnconfirmed {
        /// Original domain rejection.
        rejection: E,
        /// Original completion failure.
        cause: PgTransactionError,
    },
    /// An operation lost its owner through cancellation or a terminal failure.
    /// The callback result is retained, but no disposition can be confirmed.
    ScopeLost {
        /// Provisional result, including any returned operation/cleanup causes.
        result: Result<T, E>,
        /// First terminal cause, or explicit abandonment when no error returned.
        cause: PgScopeLoss,
    },
}

impl<T, E> fmt::Debug for PgAtomicError<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl<T, E> fmt::Display for PgAtomicError<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Begin(_) => "PostgreSQL atomic workflow setup failed",
            Self::Rejected(_) => "PostgreSQL atomic workflow rejected and rolled back",
            Self::Uncertain(_) => "PostgreSQL atomic workflow disposition unconfirmed",
        })
    }
}
impl<T, E: Error + 'static> Error for PgAtomicError<T, E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Begin(cause) => Some(cause),
            Self::Rejected(error) => Some(error),
            Self::Uncertain(error) => error.source(),
        }
    }
}

impl<T, E> fmt::Debug for PgAtomicUncertainty<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<T, E> fmt::Display for PgAtomicUncertainty<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CommitUnconfirmed { .. } => "PostgreSQL atomic workflow commit unconfirmed",
            Self::RollbackUnconfirmed { .. } => "PostgreSQL atomic workflow rollback unconfirmed",
            Self::ScopeLost { .. } => "PostgreSQL atomic workflow scope lost",
        })
    }
}

impl<T, E: Error + 'static> Error for PgAtomicUncertainty<T, E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::CommitUnconfirmed { cause, .. } | Self::RollbackUnconfirmed { cause, .. } => {
                cause
            }
            Self::ScopeLost { cause, .. } => cause,
        })
    }
}
