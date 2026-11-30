//! The one library-owned rerun of a workflow that never submitted `COMMIT`.
use crate::{
    PgAtomicError, PgAtomicScope, PgCommitNotSubmitted, PgProfiledPool, PgScopeError,
    atomic_context::retain, atomic_runner::atomic,
};
use batter_core::operation::{OperationContext, OperationError};
use std::{fmt, future::Future};

/// The outcome type of every attempt: exactly [`crate::run_atomic_profiled_in`]'s.
pub type PgAttemptResult<T, E> = Result<T, OperationError<PgAtomicError<T, PgScopeError<E>>>>;

/// The caller's explicit assertion that authorizes
/// [`run_atomic_profiled_rerun_in`] to run its body a second time.
///
/// Construct it at the call site with [`Self::transaction_scoped_body`]; there
/// is no `Default`, `Clone` or `Copy`, so one assertion covers one call. The
/// library cannot check the assertion: SQL text and captured state are the
/// application's. A false assertion can repeat effects the first attempt
/// already made outside its transaction.
///
/// ```
/// // State the assertion where the body is written, once per call.
/// let authorization = batter_sqlx::PgRerunAuthorization::transaction_scoped_body();
/// # let _ = authorization;
/// ```
/// ```compile_fail,E0599
/// let _ = batter_sqlx::PgRerunAuthorization::default();
/// ```
/// ```compile_fail,E0423
/// let _ = batter_sqlx::PgRerunAuthorization(());
/// ```
/// ```compile_fail,E0451
/// let _ = batter_sqlx::PgRerunAuthorization { assertion: () };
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
    /// One attempt ran and its outcome is final: it committed, rejected, began
    /// no transaction, was interrupted or ended uncertain; or it ended
    /// [`PgAtomicError::CommitNotSubmitted`] after the body rejected, or with
    /// the operation context already cancelled or expired.
    Single(PgAttemptResult<T, E>),
    /// The first attempt ended [`PgAtomicError::CommitNotSubmitted`] without a
    /// rejection while the context was live, so the workflow ran exactly once
    /// more, on a freshly acquired session under the same context. The rerun's
    /// outcome is final: there is no third attempt.
    Rerun {
        /// The first attempt's evidence. Its result never committed and must
        /// not be used; it is retained for diagnostics.
        first: PgCommitNotSubmitted<T, PgScopeError<E>>,
        /// The rerun's final outcome.
        outcome: PgAttemptResult<T, E>,
    },
}

impl<T, E> PgRerunOutcome<T, E> {
    /// The final outcome, explicitly discarding any first-attempt evidence.
    pub fn into_result(self) -> PgAttemptResult<T, E> {
        match self {
            Self::Single(outcome) | Self::Rerun { outcome, .. } => outcome,
        }
    }

    /// The first attempt's evidence when a rerun superseded it.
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
/// - the body did not reject: its retained result is `Ok`, or the
///   [`PgScopeError::Terminal`] a scope operation returned when the
///   transaction was lost. An `Err(PgScopeError::Application(..))` is a
///   rejection and is final;
/// - the operation context is neither cancelled nor expired.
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
/// # context: &batter_core::operation::OperationContext) {
/// let outcome = run_atomic_profiled_rerun_in(
///     database,
///     context,
///     "audit.append",
///     // The body only inserts through its scope: no transaction control,
///     // no external effect, and no use of a first attempt's output.
///     PgRerunAuthorization::transaction_scoped_body(),
///     async |scope| {
///         scope.fetch_one(sqlx::query_scalar::<_, i64>(
///             "INSERT INTO audit_events DEFAULT VALUES RETURNING id",
///         )).await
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
/// The body must be callable twice:
/// ```compile_fail,E0525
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
    /// The body did not reject and the budget remains: run once more.
    Authorized,
    /// The body rejected; its decision is final.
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
