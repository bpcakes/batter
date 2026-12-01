//! Consumer error policy over the single owned atomic runner.
mod context;
mod fast;
use crate::{
    PgAtomicError, PgAtomicScope, PgAtomicUncertainty, PgCommitNotSubmitted, PgScopeError,
    PgScopeFailure, PgScopeLoss, PgScopedSql, PgSessionProfile, PgTransactionError, SqlxFailure,
    atomic_runner::atomic,
};
pub use context::{
    run_atomic_fail_fast_with_in, run_atomic_profiled_fail_fast_with_in,
    run_atomic_profiled_with_in, run_atomic_with_in,
};
pub use fast::{PgScopeRolledBack, run_atomic_fail_fast_with, run_atomic_profiled_fail_fast_with};
use sqlx::PgPool;
use std::marker::PhantomData;

/// Translate atomic outcomes into one concrete consumer error type.
///
/// Implement this once for each transaction output type `T` (a generic impl is
/// also possible). Output is part of the policy so an uncertain commit can
/// retain its concrete provisional value. Every failure method is required:
/// uncertainty must never silently become an ordinary rejection or authorize
/// replay. The policy decides how to retain/reconcile these values; Rust cannot
/// prove the meaning of an application error or prevent deliberate discarding.
/// Formatting and logging of the resulting error belong to the consumer.
///
/// Ordinary application errors pass through unchanged after recovery or whole
/// transaction rollback. Native `?` needs the consumer's usual `From<sqlx::Error>`
/// implementation; the policy does not erase native errors.
///
/// Every method returns `Self::Error`, which the runner returns as `Err`: no
/// policy can turn a lost, unsubmitted or unconfirmed workflow into success.
///
/// ```
/// use batter_sqlx::{
///     PgCommitNotSubmitted, PgFailurePolicy, PgScopeFailure, PgScopeLoss, PgTransactionError,
///     SqlxFailure,
/// };
/// enum Failure {
///     Sql(sqlx::Error),
///     Begin(PgTransactionError),
///     Scope(Box<PgScopeFailure<Failure>>),
///     // Unforgeable evidence that the runner never submitted COMMIT.
///     NotSubmitted(Box<PgCommitNotSubmitted<i64, Failure>>),
///     CommitUnconfirmed(i64, SqlxFailure),
///     RollbackUnconfirmed(Box<Failure>, PgTransactionError),
///     TransactionChanged(Result<i64, Box<Failure>>, PgScopeLoss),
/// }
/// impl From<sqlx::Error> for Failure {
///     fn from(error: sqlx::Error) -> Self { Self::Sql(error) }
/// }
/// struct Policy;
/// impl PgFailurePolicy<i64> for Policy {
///     type Error = Failure;
///     fn begin_failed(&self, cause: PgTransactionError) -> Failure { Failure::Begin(cause) }
///     fn scope_lost(&self, failure: PgScopeFailure<Failure>) -> Failure {
///         Failure::Scope(Box::new(failure))
///     }
///     fn commit_not_submitted(&self, evidence: PgCommitNotSubmitted<i64, Failure>) -> Failure {
///         Failure::NotSubmitted(Box::new(evidence))
///     }
///     fn commit_unconfirmed(&self, output: i64, cause: SqlxFailure) -> Failure {
///         Failure::CommitUnconfirmed(output, cause)
///     }
///     fn rollback_unconfirmed(&self, rejection: Failure, cause: PgTransactionError) -> Failure {
///         Failure::RollbackUnconfirmed(Box::new(rejection), cause)
///     }
///     fn scope_lost_after_body(&self, result: Result<i64, Failure>, cause: PgScopeLoss) -> Failure {
///         Failure::TransactionChanged(result.map_err(Box::new), cause)
///     }
/// }
/// # let _ = Policy;
/// ```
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
///     // Completion outcomes and scope loss after the body have no defaults.
/// }
/// ```
pub trait PgFailurePolicy<T> {
    /// Error shared by the transaction body and every SQL scope.
    type Error;

    /// Acquisition/setup failed before the body ran.
    fn begin_failed(&self, cause: PgTransactionError) -> Self::Error;

    /// A SQL scope became unusable. Recovery failures include the original
    /// application rejection as well as the native cleanup cause. The runner
    /// independently retains the first loss cause even if this error is caught.
    fn scope_lost(&self, failure: PgScopeFailure<Self::Error>) -> Self::Error;

    /// The runner retired its session without submitting `COMMIT` and never
    /// observed that the body changed the transaction: an abandoned operation,
    /// or a native failure in a scope operation or in the validation before
    /// `COMMIT`. A native failure after body SQL arrives here only when a
    /// continuity reading of the same session identified the original
    /// transaction, with a successful rollback to the savepoint the runner
    /// still held, or when the connection itself failed (an I/O error kind
    /// that ends it), including a failed `RELEASE` of the operation savepoint
    /// on such a connection. A successful rollback to the runner's savepoint
    /// identifies nothing by itself. The evidence retains the body's
    /// provisional result and the first loss cause, and cannot be constructed
    /// outside this package; read [`PgCommitNotSubmitted`] for what it proves.
    ///
    /// Migration: these outcomes reached `scope_lost_after_body` or, for a
    /// native failure of the validation before `COMMIT`, `commit_unconfirmed`.
    /// Every policy must implement this method; there is no default.
    fn commit_not_submitted(&self, evidence: PgCommitNotSubmitted<T, Self::Error>) -> Self::Error;

    /// `COMMIT` was submitted and its acknowledgement was not observed;
    /// `output` remains provisional and the transaction may have committed.
    ///
    /// Migration: `cause` was `PgTransactionError`; it is now the native
    /// [`SqlxFailure`] that `PgTransactionError::Query` held. A failed
    /// validation before `COMMIT` no longer reaches this method.
    fn commit_unconfirmed(&self, output: T, cause: SqlxFailure) -> Self::Error;

    /// Rollback was not acknowledged; preserve the rejection and native cause.
    fn rollback_unconfirmed(
        &self,
        rejection: Self::Error,
        cause: PgTransactionError,
    ) -> Self::Error;

    /// The runner observed, or could not exclude while the session could still
    /// answer, that SQL it did not issue changed its transaction. Observed: the
    /// transaction ended or was replaced, or its isolation or access mode
    /// changed, in a scope, in the continuity probe after a native failure
    /// that followed body SQL, or in the validation before `COMMIT`. Not
    /// excluded: after body SQL no continuity reading identified the original
    /// transaction although the connection could still answer, or the
    /// savepoint the runner still held was gone, as after a body that rolled
    /// back to an earlier application savepoint, or the runner's `RELEASE` of
    /// its operation savepoint failed without a failed connection. Neither the
    /// body's success nor its rejection proves disposition: a changed
    /// transaction may have committed. `cause` is the independently retained
    /// first cause, even when the body caught the mapped scope error; after a
    /// probe or a failed `RELEASE` it is the original native failure.
    /// Abandonment, native failures with no body SQL since a reading
    /// identified the original transaction, and native failures after which a
    /// reading identified it or the connection failed reach
    /// [`Self::commit_not_submitted`] instead.
    fn scope_lost_after_body(
        &self,
        result: Result<T, Self::Error>,
        cause: PgScopeLoss,
    ) -> Self::Error;
}

/// Run an atomic workflow with its consumer error type selected by `policy`.
///
/// Uses the same state machine and disposition guarantees as [`crate::run_atomic`].
/// The policy cannot restore a poisoned owner or release uncommitted output as
/// success. Scope closures infer `P::Error`, including with native SQLx `?`.
/// See [`PgFailurePolicy`] for required uncertainty handling.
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
/// A policy-bound scope cannot escape its transaction:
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

// Unboxed policy workflow; each public entry point erases it exactly once.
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

    /// Run SQL using the runner's selected failure behavior. The ordinary
    /// runner recovers a private savepoint; the fail-fast runner acknowledges
    /// whole-transaction rollback on rejection and permanently closes the scope.
    /// A lost scope maps through the required uncertainty policy. Results remain
    /// provisional until runner success.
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

    /// Explicitly recover this operation using a private savepoint, including
    /// when the runner selected fail-fast SQL. A prior fail-fast rejection still
    /// prevents invocation; this method cannot resurrect a rolled-back owner.
    /// Under fail-fast SQL, an application savepoint from an earlier fast call
    /// predates the private one: work that rolls back to it removes the private
    /// savepoint, and the scope is then lost uncertainly whatever the work
    /// returns.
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
        PgAtomicError::CommitNotSubmitted(evidence) => policy.commit_not_submitted(evidence),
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
