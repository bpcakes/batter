//! The one library-owned rerun of a workflow that never submitted `COMMIT`.
use crate::{
    PgAtomicError, PgAtomicScope, PgCommitNotSubmitted, PgProfiledPool, PgScopeError,
    atomic_context::retain, atomic_runner::atomic,
};
use batter_core::operation::{OperationContext, OperationError};
use std::{fmt, future::Future};

/// The outcome type of every attempt: exactly [`crate::run_atomic_profiled_in`]'s.
///
/// ```
/// use batter_core::operation::OperationError;
/// use batter_sqlx::{PgAtomicError, PgAttemptResult, PgRerunOutcome};
/// fn committed(outcome: PgRerunOutcome<i64, sqlx::Error>) -> Option<i64> {
///     let last: PgAttemptResult<i64, sqlx::Error> = outcome.into_result();
///     match last {
///         Ok(id) => Some(id),
///         Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(_))) => None,
///         Err(_) => None,
///     }
/// }
/// # let _ = committed;
/// ```
pub type PgAttemptResult<T, E> = Result<T, OperationError<PgAtomicError<T, PgScopeError<E>>>>;

/// The caller's explicit assertion that authorizes
/// [`run_atomic_profiled_rerun_in`] to run its body a second time.
///
/// Construct it with [`Self::transaction_scoped_body`], where the body is
/// written. There is no `Default`, `Clone` or `Copy`, and each call consumes
/// its value; the type cannot stop code from minting a fresh assertion for
/// every call, so each value is the caller's statement about that call's
/// body. The library cannot check the assertion: SQL text and captured state
/// are the application's. A false assertion can repeat effects the first
/// attempt already made outside its transaction.
///
/// ```
/// // State the assertion where the body is written.
/// let authorization = batter_sqlx::PgRerunAuthorization::transaction_scoped_body();
/// # let _ = authorization;
/// ```
/// No default value and no construction outside the named constructor:
/// ```compile_fail,E0599
/// let _ = batter_sqlx::PgRerunAuthorization::default();
/// ```
/// ```compile_fail,E0451
/// let _ = batter_sqlx::PgRerunAuthorization { assertion: () };
/// ```
/// No duplicate of one assertion, by `Clone` or by `Copy`:
/// ```compile_fail,E0599
/// let authorization = batter_sqlx::PgRerunAuthorization::transaction_scoped_body();
/// let _ = authorization.clone();
/// ```
/// ```compile_fail,E0382
/// let authorization = batter_sqlx::PgRerunAuthorization::transaction_scoped_body();
/// let first = authorization;
/// let second = authorization;
/// # let _ = (first, second);
/// ```
#[derive(Debug)]
pub struct PgRerunAuthorization {
    assertion: (),
}

impl PgRerunAuthorization {
    /// Assert that the body may run twice because nothing it does outlives a
    /// transaction that never commits. The caller asserts all of these:
    ///
    /// - the body's only effects are SQL that the surrounding transaction
    ///   controls, through the scope it receives;
    /// - it issues no transaction control: no `COMMIT`, `END`, `ROLLBACK`,
    ///   `ABORT`, `PREPARE TRANSACTION` or `SET TRANSACTION`, and nothing that
    ///   runs them on its behalf (savepoints it creates and ends itself are
    ///   allowed);
    /// - it has no external effects: no other connection, no network, file or
    ///   process side effect, no message that leaves the transaction;
    /// - first-attempt outputs are discarded: nothing uses a value the first
    ///   attempt produced, whether exported through captured state or read
    ///   from [`PgRerunOutcome::Rerun`]'s retained evidence.
    ///
    /// Nontransactional database effects, such as sequence increments, are
    /// repeated by a rerun.
    #[must_use = "pass the assertion to run_atomic_profiled_rerun_in"]
    pub const fn transaction_scoped_body() -> Self {
        Self { assertion: () }
    }
}

/// The final outcome of [`run_atomic_profiled_rerun_in`], with the evidence
/// of a first attempt that a rerun superseded. Formatting is redacted.
///
/// ```
/// use batter_core::operation::OperationError;
/// use batter_sqlx::{PgAtomicError, PgRerunOutcome};
/// fn describe(outcome: PgRerunOutcome<i64, sqlx::Error>) -> &'static str {
///     match outcome {
///         PgRerunOutcome::Single(Ok(_)) | PgRerunOutcome::Rerun { outcome: Ok(_), .. } => {
///             "committed"
///         }
///         PgRerunOutcome::Rerun {
///             outcome: Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(_))),
///             ..
///         } => "never submitted twice; there is no third attempt",
///         PgRerunOutcome::Single(Err(_)) | PgRerunOutcome::Rerun { .. } => {
///             "final: match the PgAtomicError or interruption it holds"
///         }
///     }
/// }
/// # let _ = describe;
/// ```
#[must_use]
pub enum PgRerunOutcome<T, E> {
    /// One attempt ran and its outcome is final: it committed, rejected,
    /// failed its setup before the body ran (`BEGIN` may already have run),
    /// was interrupted or ended uncertain; or it ended
    /// [`PgAtomicError::CommitNotSubmitted`] with the body's rejection
    /// (`Err(PgScopeError::Application(..))`), or with the operation context
    /// cancelled or expired.
    Single(PgAttemptResult<T, E>),
    /// The first attempt ended [`PgAtomicError::CommitNotSubmitted`] without a
    /// returned rejection while the context was live, so exactly one second
    /// attempt was made under the same context. Its outcome says how far it
    /// got: [`PgAtomicError::Begin`] means the body did not run again, and an
    /// interruption can end the attempt before a session is acquired, before
    /// the body is invoked or while it runs. That outcome is final: there is
    /// no third attempt.
    Rerun {
        /// The first attempt's evidence. The runner never committed its result,
        /// which must not be used; it is retained for diagnostics.
        first: PgCommitNotSubmitted<T, PgScopeError<E>>,
        /// The second attempt's final outcome.
        outcome: PgAttemptResult<T, E>,
    },
}

impl<T, E> PgRerunOutcome<T, E> {
    /// The final outcome, explicitly discarding any first-attempt evidence.
    ///
    /// ```
    /// use batter_sqlx::{PgAttemptResult, PgRerunOutcome};
    /// fn last(outcome: PgRerunOutcome<i64, sqlx::Error>) -> PgAttemptResult<i64, sqlx::Error> {
    ///     // Only `Ok` proves an acknowledged COMMIT, of the last attempt.
    ///     outcome.into_result()
    /// }
    /// # let _ = last;
    /// ```
    pub fn into_result(self) -> PgAttemptResult<T, E> {
        match self {
            Self::Single(outcome) | Self::Rerun { outcome, .. } => outcome,
        }
    }

    /// The first attempt's evidence when a rerun superseded it.
    ///
    /// ```
    /// use batter_sqlx::{PgRerunOutcome, PgScopeLoss};
    /// fn rerun_after_abandonment(outcome: &PgRerunOutcome<i64, sqlx::Error>) -> bool {
    ///     // For diagnostics only: the first result was never committed.
    ///     outcome
    ///         .first_attempt()
    ///         .is_some_and(|first| matches!(first.cause(), PgScopeLoss::OperationAbandoned))
    /// }
    /// # let _ = rerun_after_abandonment;
    /// ```
    pub fn first_attempt(&self) -> Option<&PgCommitNotSubmitted<T, PgScopeError<E>>> {
        match self {
            Self::Single(_) => None,
            Self::Rerun { first, .. } => Some(first),
        }
    }
}

impl<T, E> fmt::Debug for PgRerunOutcome<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Single(_) => "PgRerunOutcome::Single",
            Self::Rerun { .. } => "PgRerunOutcome::Rerun",
        })
    }
}

/// Profiled atomic work within one operation budget, rerun at most once when
/// its first attempt provably never submitted `COMMIT`.
///
/// Each attempt is exactly [`crate::run_atomic_profiled_in`]: it acquires a
/// fresh session, establishes the pool's profile and retains its observed
/// outcome before deadline and cancellation resolution, as its own operation
/// boundary under `operation`. The rerun runs only when all of these hold:
///
/// - the first attempt ended [`PgAtomicError::CommitNotSubmitted`]: the runner
///   retired its session without submitting `COMMIT` and observed no change to
///   the transaction;
/// - the body did not return a rejection: its retained result is `Ok` or
///   `Err(PgScopeError::Terminal(..))`. Only `Err(PgScopeError::Application(..))`
///   is a rejection, and it is final;
/// - the operation context is neither cancelled nor expired.
///
/// A `Terminal` can carry an operation's own error. When an operation closure
/// returns `Err` and its savepoint recovery then fails,
/// [`crate::PgScopeFailure::Recovery`] holds that error as `application`. The
/// library cannot tell a business rejection from a statement failure caused by
/// the same lost session, so a body that propagates it is rerun. Under the
/// caller's assertion the first run cannot have committed anything; it can
/// only have decided against provisional reads that never became durable, and
/// the rerun decides again on a fresh session. To keep such a rejection final,
/// return it as `Err(PgScopeError::Application(..))`, as the second example
/// shows.
///
/// It never reruns after success, [`PgAtomicError::Rejected`],
/// [`PgAtomicError::Begin`], an interruption, or any
/// [`PgAtomicError::Uncertain`] outcome, including an unconfirmed commit and
/// observed transaction control. The rerun shares the original deadline; it
/// gets no fresh budget, and its outcome is final. It can wait for locks the
/// retired first session still holds until the server ends that session.
/// Without the caller's
/// [`PgRerunAuthorization`] there is no rerun form: the other runners never
/// rerun. With a false assertion, a first attempt that issued transaction
/// control or external effects can repeat them.
///
/// ```no_run
/// use batter_sqlx::{PgRerunAuthorization, PgRerunOutcome, run_atomic_profiled_rerun_in};
/// # async fn example(database: &batter_sqlx::PgProfiledPool,
/// # context: &batter_core::operation::OperationContext, event_id: i64) {
/// let outcome = run_atomic_profiled_rerun_in(
///     database,
///     context,
///     "audit.append",
///     // The body only inserts through its scope, with a caller-chosen key into
///     // a table whose `id` is a plain bigint without a sequence default: no
///     // transaction control, no nontransactional or external effect, and no
///     // use of a first attempt's output.
///     PgRerunAuthorization::transaction_scoped_body(),
///     async |scope| {
///         scope.fetch_one(
///             sqlx::query_scalar::<_, i64>("INSERT INTO audit_events (id) VALUES ($1) RETURNING id")
///                 .bind(event_id),
///         ).await
///     },
/// ).await;
/// if let PgRerunOutcome::Rerun { first, .. } = &outcome {
///     let _diagnostic = first.cause();
/// }
/// // Only Ok(id) proves an acknowledged COMMIT.
/// let _ = outcome.into_result();
/// # }
/// ```
///
/// An operation's business rejection stays final even when its recovery is
/// lost, because the body returns it as `Application`:
/// ```no_run
/// use batter_sqlx::{PgRerunAuthorization, PgScopeError, PgScopeFailure};
/// enum Failure {
///     LimitReached,
///     Sql(sqlx::Error),
/// }
/// impl From<sqlx::Error> for Failure {
///     fn from(error: sqlx::Error) -> Self { Self::Sql(error) }
/// }
/// # async fn example(database: &batter_sqlx::PgProfiledPool,
/// # context: &batter_core::operation::OperationContext, account: i64) {
/// let outcome = batter_sqlx::run_atomic_profiled_rerun_in(
///     database,
///     context,
///     "quota.charge",
///     PgRerunAuthorization::transaction_scoped_body(),
///     async |scope| {
///         let charged = scope.application(async |sql| {
///             // One conditional statement: concurrent charges wait for each
///             // other's row lock and recheck the limit, so none passes it.
///             let used: Option<i64> = sqlx::query_scalar(
///                 "UPDATE quota_usage SET used = used + 1 \
///                  WHERE account_id = $1 AND used < quota RETURNING used",
///             )
///             .bind(account)
///             .fetch_optional(sql.executor()).await?;
///             used.ok_or(Failure::LimitReached)
///         }).await;
///         match charged {
///             Err(PgScopeError::Terminal(PgScopeFailure::Recovery {
///                 application: Failure::LimitReached, ..
///             })) => Err(PgScopeError::Application(Failure::LimitReached)),
///             other => other,
///         }
///     },
/// ).await;
/// # let _ = outcome;
/// # }
/// ```
///
/// The body must be callable twice:
/// ```compile_fail,E0507
/// # async fn example(database: &batter_sqlx::PgProfiledPool,
/// # context: &batter_core::operation::OperationContext) {
/// let owned = String::from("moved into the first call");
/// let _ = batter_sqlx::run_atomic_profiled_rerun_in(
///     database, context, "audit.append",
///     batter_sqlx::PgRerunAuthorization::transaction_scoped_body(),
///     async move |_scope| {
///         drop(owned);
///         Ok::<_, batter_sqlx::PgScopeError<sqlx::Error>>(())
///     },
/// ).await;
/// # }
/// ```
pub async fn run_atomic_profiled_rerun_in<T, E>(
    database: &PgProfiledPool,
    context: &OperationContext,
    operation: &'static str,
    authorization: PgRerunAuthorization,
    work: impl AsyncFn(&mut PgAtomicScope) -> Result<T, PgScopeError<E>>,
) -> PgRerunOutcome<T, E> {
    let PgRerunAuthorization { assertion: () } = authorization;
    let (pool, profile, work) = (database.pool(), database.profile(), &work);
    // Each call constructs one complete attempt inside its operation boundary.
    Box::pin(rerun_once(context, move || {
        retain(context, operation, move || {
            atomic(pool, Some(profile), async move |scope| work(scope).await)
        })
    }))
    .await
}

/// What a first attempt that never submitted `COMMIT` permits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rerun {
    /// The body returned no rejection and the budget remains: run once more.
    Authorized,
    /// The body returned a rejection (`Application`); it is final.
    BodyRejected,
    /// The operation context is cancelled or expired.
    BudgetEnded,
}

fn rerun_decision<T, E>(
    first: &PgCommitNotSubmitted<T, PgScopeError<E>>,
    context: &OperationContext,
) -> Rerun {
    match first.result() {
        Err(PgScopeError::Application(_)) => Rerun::BodyRejected,
        Ok(_) | Err(PgScopeError::Terminal(_)) => match context.check() {
            Ok(()) => Rerun::Authorized,
            Err(_) => Rerun::BudgetEnded,
        },
    }
}

// Unboxed orchestration over one attempt constructor: the first attempt, then
// at most one more. There is no loop, so no third attempt exists.
async fn rerun_once<T, E, Attempt: Future<Output = PgAttemptResult<T, E>>>(
    context: &OperationContext,
    mut attempt: impl FnMut() -> Attempt,
) -> PgRerunOutcome<T, E> {
    let first = match attempt().await {
        Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(first))) => first,
        outcome => return PgRerunOutcome::Single(outcome),
    };
    match rerun_decision(&first, context) {
        Rerun::Authorized => PgRerunOutcome::Rerun {
            first,
            outcome: attempt().await,
        },
        Rerun::BodyRejected | Rerun::BudgetEnded => PgRerunOutcome::Single(Err(
            OperationError::Failed(PgAtomicError::CommitNotSubmitted(first)),
        )),
    }
}

#[cfg(test)]
mod tests;
