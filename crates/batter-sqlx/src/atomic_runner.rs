mod outcome;

pub use outcome::{PgAtomicError, PgAtomicUncertainty, PgCommitNotSubmitted};

use crate::{
    PgScopeError, PgScopeLoss, PgScopedSql,
    atomic::{PgAtomicTransaction, Poison},
};
use sqlx::PgPool;

/// Execute one atomic workflow, releasing its output only after COMMIT is
/// acknowledged. A rejection is returned only after acknowledged ROLLBACK.
/// When the runner lost its owner before completion, or failed the validation
/// before `COMMIT`, without seeing a change to the transaction, the workflow
/// returns [`PgAtomicError::CommitNotSubmitted`] whatever the body returned;
/// an observed or unexcluded change is [`PgAtomicUncertainty::ScopeLost`].
/// Uncertainty retains the body's result without presenting it as committed.
///
/// Within the guarantees, transaction control the body issues (such as
/// `COMMIT` or `ROLLBACK`, with or without `AND CHAIN`) and application
/// savepoints inside a scope are detected, including a rollback to an earlier
/// application savepoint that removes the runner's own. The runner's savepoint
/// names are generated and never given to the body: a body that obtains one
/// and releases, rolls back to or recreates that savepoint, or that forges
/// other runner-owned session state such as the runner's prepared statements,
/// is outside the guarantees, as a body that breaks the rerun assertion is.
/// The runner detects a removed savepoint only when one of its own statements
/// touches it.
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
    // The first loss with the change evidence that classifies it at completion.
    Poisoned(Poison),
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
                return Err(PgAtomicError::scope_lost(result, Poison::abandoned()));
            }
            ScopeState::Poisoned(poison) => return Err(PgAtomicError::scope_lost(result, poison)),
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
                let poison = match state {
                    ScopeState::InFlight => Poison::abandoned(),
                    ScopeState::Poisoned(poison) => poison,
                    ScopeState::Live(_) => unreachable!(),
                };
                let cause = poison.cause().clone();
                self.poison(poison);
                Err(cause)
            }
        }
    }

    pub(crate) fn restore(&mut self, owner: PgAtomicTransaction) {
        self.state = ScopeState::Live(owner);
    }

    pub(crate) fn poison(&mut self, poison: Poison) {
        self.state = ScopeState::Poisoned(poison);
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
        match owner.scoped(work).await {
            Ok((owner, result)) => {
                self.restore(owner);
                result.map_err(PgScopeError::Application)
            }
            Err(lost) => {
                self.poison(lost.poison());
                Err(PgScopeError::Terminal(lost.failure))
            }
        }
    }
}
