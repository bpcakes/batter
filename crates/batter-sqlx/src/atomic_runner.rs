mod outcome;

pub use outcome::{PgAtomicError, PgAtomicUncertainty, PgCommitNotSubmitted};

use crate::{PgScopeError, PgScopeLoss, PgScopedSql, atomic::PgAtomicTransaction};
use sqlx::PgPool;

/// Execute one atomic workflow, releasing its output only after COMMIT is
/// acknowledged. A rejection is returned only after acknowledged ROLLBACK.
/// A workflow that ends before `COMMIT` is submitted returns
/// [`PgAtomicError::CommitNotSubmitted`]; uncertainty retains the body's result
/// without presenting it as committed.
///
/// Bound this entire future with an OperationContext when needed. Cancellation
/// or panic retires the session and returns no output; neither proves rollback.
/// There is no await after completion acknowledgement. Deliberate external side
/// effects or exporting values through captured state are not sandboxed.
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
/// The scope cannot escape or be completed separately from its result:
/// ```compile_fail
/// # async fn example(pool: &sqlx::PgPool) {
/// let scope = batter_sqlx::run_atomic(pool, async |scope| Ok::<_, ()>(scope)).await;
/// # }
/// ```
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

// The one unboxed workflow behind every atomic runner. Each public runner
// heap-allocates its complete workflow exactly once, on first poll, so the
// consumer's future holds a pointer rather than this state and its type depth.
// Stable Rust cannot bound an `AsyncFnOnce` future by `Send`, so that erasure
// keeps the concrete type; `Send` is still inferred from the callback.
pub(crate) async fn atomic<T, E>(
    pool: &PgPool,
    profile: Option<&crate::PgSessionProfile>,
    work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    let owner = PgAtomicTransaction::begin_with_profile(pool, profile)
        .await
        .map_err(PgAtomicError::Begin)?;
    let mut scope = PgAtomicScope::new(owner);
    let result = work(&mut scope).await;
    scope.finish(result).await
}

/// SQL operations available only inside [`run_atomic`]. No completion or owner
/// extraction is exposed. Cancelling a polled operation permanently consumes
/// the usable state, even if the callback catches the cancellation and returns.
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
            // The dropped operation future dropped the owner and retired the
            // session; nothing of this runner can submit COMMIT any more.
            ScopeState::InFlight => {
                return Err(PgAtomicError::scope_lost(
                    result,
                    PgScopeLoss::OperationAbandoned,
                ));
            }
            ScopeState::Poisoned(cause) => return Err(PgAtomicError::scope_lost(result, cause)),
        };
        match result {
            Ok(output) => match owner.commit().await {
                Ok(_) => Ok(output),
                Err(error) => Err(PgAtomicError::commit_failed(output, error)),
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

    /// Execute inside a private savepoint. A normal application error rolls back
    /// that operation; a cleanup failure retains both causes and poisons the scope.
    /// Values are provisional inside the callback, not durable results yet.
    pub async fn application<T, E>(
        &mut self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<T, PgScopeError<E>> {
        let owner = self
            .take_owner()
            .map_err(|cause| PgScopeError::Terminal(cause.into()))?;
        match owner.operation(work).await {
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
