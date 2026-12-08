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

/// Caller assertion authorizing [`run_atomic_profiled_rerun_in`] to run its
/// body a second time. Non-`Default`, non-`Clone`, non-`Copy`, and unverified
/// by the library; a false assertion can repeat external effects.
///
/// ```
/// let authorization = batter_sqlx::PgRerunAuthorization::transaction_scoped_body();
/// # let _ = authorization;
/// ```
/// ```compile_fail,E0599
/// let _ = batter_sqlx::PgRerunAuthorization::default();
/// ```
/// ```compile_fail,E0451
/// let _ = batter_sqlx::PgRerunAuthorization { assertion: () };
/// ```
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
    /// Assert that the body only runs transaction-scoped SQL (no transaction
    /// control, no external side effects, no reuse of first-attempt outputs).
    /// Nontransactional DB effects such as sequences still repeat on rerun.
    #[must_use = "pass the assertion to run_atomic_profiled_rerun_in"]
    pub const fn transaction_scoped_body() -> Self {
        Self { assertion: () }
    }
}

/// Final outcome of [`run_atomic_profiled_rerun_in`], with redacted formatting.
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
    /// One attempt ran and its outcome is final (including body rejections and
    /// exhausted budgets after `CommitNotSubmitted`).
    Single(PgAttemptResult<T, E>),
    /// First attempt ended `CommitNotSubmitted` without a body rejection under
    /// a live context, so one second attempt ran and is final.
    Rerun {
        /// Diagnostic evidence from the uncommitted first attempt; do not use
        /// its provisional value.
        first: PgCommitNotSubmitted<T, PgScopeError<E>>,
        /// Final outcome of the second attempt.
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

/// Profiled atomic work within one operation budget, rerun at most once on a
/// fresh session when the first attempt ends [`PgAtomicError::CommitNotSubmitted`]
/// without a body rejection (`PgScopeError::Application`) and `context` is live.
///
/// ```no_run
/// use batter_sqlx::{PgRerunAuthorization, PgRerunOutcome, run_atomic_profiled_rerun_in};
/// # async fn example(database: &batter_sqlx::PgProfiledPool,
/// # context: &batter_core::operation::OperationContext, event_id: i64) {
/// let outcome = run_atomic_profiled_rerun_in(
///     database,
///     context,
///     "audit.append",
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
/// let _ = outcome.into_result();
/// # }
/// ```
///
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
    Box::pin(rerun_once(context, move || {
        retain(context, operation, move || {
            atomic(pool, Some(profile), async move |scope| work(scope).await)
        })
    }))
    .await
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rerun {
    Authorized,
    BodyRejected,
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
