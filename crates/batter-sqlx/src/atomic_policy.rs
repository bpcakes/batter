mod context;
mod fast;
use crate::{
    PgAtomicError, PgAtomicScope, PgAtomicUncertainty, PgProfiledPool, PgScopeError,
    PgScopeFailure, PgScopeLoss, PgScopedSql, PgSessionProfile, PgTransactionError,
    atomic_runner::{atomic, atomic_profiled_pool},
};
pub use context::{
    run_atomic_fail_fast_with_in, run_atomic_profiled_fail_fast_with_in,
    run_atomic_profiled_with_in, run_atomic_with_in,
};
pub use fast::{
    PgScopeRolledBack, run_atomic_fail_fast_with, run_atomic_profiled_fail_fast_with,
    run_atomic_profiled_pool_fail_fast_with,
};
pub(crate) use fast::{RollbackSlot, run_profiled_pool as fail_fast_profiled_pool};
use sqlx::PgPool;
use std::marker::PhantomData;

/// Maps atomic transaction outcomes and uncertain commits (retaining provisional `T`) into
/// one consumer error type. Required uncertainty methods must not silently authorize replay.
///
/// ```compile_fail,E0046
/// struct Policy;
/// impl batter_sqlx::PgFailurePolicy<()> for Policy {
///     type Error = std::io::Error;
///     fn begin_failed(&self, _: batter_sqlx::PgTransactionError) -> Self::Error {
///         std::io::Error::other("begin failed")
///     }
///     fn scope_lost(&self, _: batter_sqlx::PgScopeFailure<Self::Error>) -> Self::Error {
///         std::io::Error::other("scope lost")
///     }
///     // Completion uncertainty and scope loss after the body have no defaults.
/// }
/// ```
pub trait PgFailurePolicy<T> {
    /// Error shared by the transaction body and every SQL scope.
    type Error;

    /// Acquisition/setup failed before the body ran.
    fn begin_failed(&self, cause: PgTransactionError) -> Self::Error;

    /// Called when a SQL scope becomes unusable; includes the first retained loss cause.
    fn scope_lost(&self, failure: PgScopeFailure<Self::Error>) -> Self::Error;

    /// Commit was not acknowledged; `output` remains provisional.
    fn commit_unconfirmed(&self, output: T, cause: PgTransactionError) -> Self::Error;

    /// Rollback was not acknowledged; preserve the rejection and native cause.
    fn rollback_unconfirmed(
        &self,
        rejection: Self::Error,
        cause: PgTransactionError,
    ) -> Self::Error;

    /// Called when the body ends after scope loss or abandonment, carrying the first cause.
    fn scope_lost_after_body(
        &self,
        result: Result<T, Self::Error>,
        cause: PgScopeLoss,
    ) -> Self::Error;
}

/// Run an atomic workflow like [`crate::run_atomic`] with consumer errors selected by
/// [`PgFailurePolicy`].
///
/// ```no_run
/// use batter_sqlx::PgFailurePolicy;
/// async fn append<P: PgFailurePolicy<i64>>(
///     pool: &sqlx::PgPool, policy: &P,
/// ) -> Result<i64, P::Error>
/// where P::Error: From<sqlx::Error> {
///     batter_sqlx::run_atomic_with(pool, policy, async |mut scope| {
///         let id = scope.sql(async |sql| {
///             let id = sqlx::query_scalar::<_, i64>(
///                 "INSERT INTO audit_events DEFAULT VALUES RETURNING id"
///             ).fetch_one(sql.executor()).await?;
///             Ok(id) // Error type comes from the policy, even with `?` above.
///         }).await?;
///         Ok(id)
///     }).await
/// }
/// ```
///
/// ```compile_fail
/// async fn escape<P: batter_sqlx::PgFailurePolicy<()>>(pool: &sqlx::PgPool, policy: &P) {
///     let mut escaped = None;
///     batter_sqlx::run_atomic_with(pool, policy, async |scope| {
///         escaped = Some(scope);
///         Ok(())
///     }).await;
/// }
/// ```
pub async fn run_atomic_with<T, P: PgFailurePolicy<T>>(
    pool: &PgPool,
    policy: &P,
    work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
) -> Result<T, P::Error> {
    Box::pin(with(pool, None, policy, work)).await
}

/// Profiled counterpart of [`run_atomic_with`]. Setup and revalidation use the
/// declared profile, with the same guarantees as [`crate::run_atomic_profiled`].
///
/// ```no_run
/// async fn append<P: batter_sqlx::PgFailurePolicy<i64>>(
///     pool: &sqlx::PgPool,
///     profile: &batter_sqlx::PgSessionProfile,
///     policy: &P,
/// ) -> Result<i64, P::Error>
/// where P::Error: From<sqlx::Error> {
///     batter_sqlx::run_atomic_profiled_with(pool, profile, policy, async |mut scope| {
///         scope.sql(async |sql| {
///             sqlx::query_scalar::<_, i64>(
///                 "INSERT INTO audit_events DEFAULT VALUES RETURNING id"
///             ).fetch_one(sql.executor()).await.map_err(Into::into)
///         }).await
///     }).await
/// }
/// ```
pub async fn run_atomic_profiled_with<T, P: PgFailurePolicy<T>>(
    pool: &PgPool,
    profile: &PgSessionProfile,
    policy: &P,
    work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
) -> Result<T, P::Error> {
    Box::pin(with(pool, Some(profile), policy, work)).await
}

/// Policy-bound counterpart of [`crate::run_atomic_profiled_pool`], using the
/// pool's immutable profile without repeating its fresh-connection reset.
pub async fn run_atomic_profiled_pool_with<T, P: PgFailurePolicy<T>>(
    database: &PgProfiledPool,
    policy: &P,
    work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
) -> Result<T, P::Error> {
    Box::pin(with_profiled_pool(database, policy, work)).await
}

async fn with<T, P: PgFailurePolicy<T>>(
    pool: &PgPool,
    profile: Option<&PgSessionProfile>,
    policy: &P,
    work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
) -> Result<T, P::Error> {
    resolve(
        policy,
        atomic(pool, profile, async |inner| {
            work(PgPolicyScope::new(inner, policy)).await
        })
        .await,
    )
}

pub(crate) async fn with_profiled_pool<T, P: PgFailurePolicy<T>>(
    database: &PgProfiledPool,
    policy: &P,
    work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
) -> Result<T, P::Error> {
    resolve(
        policy,
        atomic_profiled_pool(database, async |inner| {
            work(PgPolicyScope::new(inner, policy)).await
        })
        .await,
    )
}

/// A scope whose error type is fixed for the transaction. There is no public
/// constructor, owner extraction, or completion method. `T` is the final body
/// output, independent of the output of any individual SQL operation.
pub struct PgPolicyScope<'a, T, P: PgFailurePolicy<T>> {
    inner: ScopeKind<'a, P::Error>,
    policy: &'a P,
    output: PhantomData<fn() -> T>,
}

enum ScopeKind<'a, E> {
    Recoverable(&'a mut PgAtomicScope),
    FailFast {
        scope: &'a mut fast::FastScope,
        closed: fn(PgScopeRolledBack) -> E,
    },
}

impl<'a, T, P: PgFailurePolicy<T>> PgPolicyScope<'a, T, P> {
    fn new(inner: &'a mut PgAtomicScope, policy: &'a P) -> Self {
        Self {
            inner: ScopeKind::Recoverable(inner),
            policy,
            output: PhantomData,
        }
    }

    fn new_fast(inner: &'a mut fast::FastScope, policy: &'a P) -> Self
    where
        P::Error: From<PgScopeRolledBack>,
    {
        Self {
            inner: ScopeKind::FailFast {
                scope: inner,
                closed: P::Error::from,
            },
            policy,
            output: PhantomData,
        }
    }

    /// Run SQL under the runner's failure policy (savepoint recovery or fail-fast rollback).
    /// Outputs remain provisional until the runner succeeds.
    pub async fn sql<U>(
        &mut self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<U, P::Error>,
    ) -> Result<U, P::Error> {
        match &mut self.inner {
            ScopeKind::Recoverable(inner) => {
                inner.application(work).await.map_err(|error| match error {
                    PgScopeError::Application(error) => error,
                    PgScopeError::Terminal(failure) => self.policy.scope_lost(failure),
                })
            }
            ScopeKind::FailFast { scope, closed } => {
                scope.sql(work).await.map_err(|error| match error {
                    fast::FastError::Application(error) => error,
                    fast::FastError::Terminal(failure) => self.policy.scope_lost(failure),
                    fast::FastError::RolledBack(confirmed) => closed(confirmed),
                })
            }
        }
    }

    /// Run SQL inside a private savepoint even on a fail-fast runner, unless already rolled back.
    pub async fn recoverable_sql<U>(
        &mut self,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<U, P::Error>,
    ) -> Result<U, P::Error> {
        match &mut self.inner {
            ScopeKind::Recoverable(inner) => {
                inner.application(work).await.map_err(|error| match error {
                    PgScopeError::Application(error) => error,
                    PgScopeError::Terminal(failure) => self.policy.scope_lost(failure),
                })
            }
            ScopeKind::FailFast { scope, closed } => {
                scope.recoverable(work).await.map_err(|error| match error {
                    fast::FastError::Application(error) => error,
                    fast::FastError::Terminal(failure) => self.policy.scope_lost(failure),
                    fast::FastError::RolledBack(confirmed) => closed(confirmed),
                })
            }
        }
    }
}

fn resolve<T, P: PgFailurePolicy<T>>(
    policy: &P,
    result: Result<T, PgAtomicError<T, P::Error>>,
) -> Result<T, P::Error> {
    result.map_err(|error| match error {
        PgAtomicError::Begin(cause) => policy.begin_failed(cause),
        PgAtomicError::Rejected(rejection) => rejection,
        PgAtomicError::Uncertain(uncertainty) => match uncertainty {
            PgAtomicUncertainty::CommitUnconfirmed { output, cause } => {
                policy.commit_unconfirmed(output, cause)
            }
            PgAtomicUncertainty::RollbackUnconfirmed { rejection, cause } => {
                policy.rollback_unconfirmed(rejection, cause)
            }
            PgAtomicUncertainty::ScopeLost { result, cause } => {
                policy.scope_lost_after_body(result, cause)
            }
        },
    })
}
