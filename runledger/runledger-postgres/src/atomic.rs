mod intent;
mod policy;
mod reconciliation;
use crate::{
    Error, RunledgerDatabase,
    jobs::{JobEnqueue, JobEnqueueIntent, JobEnqueueIntentOutcome, JobEnqueueOutcome},
};
use batter_sqlx::PgAtomicScope;
pub use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgFailurePolicy, PgScopeError, PgScopeFailure, PgScopeLoss,
    PgScopeRolledBack, PgScopedSql, PgTransactionError,
};
pub use intent::{AcceptedIntentOutcome, AcceptedIntentState, IntentConflict, RequiredIntentError};
pub use policy::{
    PgPolicyIntentScope, PgPolicyQueueScope, run_atomic_fail_fast_with, run_atomic_with,
};
pub use reconciliation::{
    CorrelatedDefinition, CorrelatedJob, IntentCorrelationState, IntentReconciliation,
    RetainedIntent,
};

/// Run application writes and Runledger operations in one owned transaction.
/// Outputs leave this runner only after acknowledged commit; rejections only
/// after acknowledged rollback. Uncertainty retains the provisional result.
/// Cancellation retires the connection and returns no result, not rollback proof.
///
/// Record intents in the initial phase, then consume it with [`PgIntentScope::queue`]
/// before enqueueing. Direct SQL against Runledger tables is a low-level escape
/// hatch: named operations enforce lock ordering, arbitrary SQL text cannot.
///
/// ```no_run
/// # async fn example(pool: &runledger_postgres::RunledgerDatabase, intent: &runledger_postgres::jobs::JobEnqueueIntent<'_>) -> Result<(), Box<dyn std::error::Error>> {
/// let outcome = runledger_postgres::run_atomic(pool, async |mut scope| {
///     scope.record_required_job_enqueue_intent(intent).await
/// }).await?;
/// // The intent is committed; no separately paired completion token is needed.
/// # let _ = outcome;
/// # Ok(()) }
/// ```
pub async fn run_atomic<T, E>(
    database: &RunledgerDatabase,
    work: impl AsyncFnOnce(PgIntentScope<'_>) -> Result<T, E>,
) -> Result<T, PgAtomicError<T, E>> {
    batter_sqlx::run_atomic_profiled_pool(database.profiled(), async |inner| {
        work(PgIntentScope { inner }).await
    })
    .await
}

/// Records intents before the one-way transition to [`PgQueueScope`].
/// Use [`Self::reconcile_job_enqueue_intent`] inside [`run_atomic`] in place of the removed pool readers.
///
/// ```no_run
/// # async fn example(db: &runledger_postgres::RunledgerDatabase, id: sqlx::types::Uuid) -> Result<(), Box<dyn std::error::Error>> {
/// use runledger_postgres::{run_atomic, IntentReconciliation};
/// use runledger_postgres::jobs::JobScope;
/// let evidence = run_atomic(db, async |mut scope| {
///     scope.reconcile_job_enqueue_intent(JobScope::Global, id).await
/// }).await?;
/// match evidence {
///     IntentReconciliation::NotFound => { /* retain uncertainty */ }
///     IntentReconciliation::Retained(intent) => { let _ = intent.state(); }
/// }
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0432
/// use runledger_postgres::jobs::get_job_enqueue_intent_by_id;
/// ```
/// ```compile_fail,E0432
/// use runledger_postgres::jobs::get_job_enqueue_intent_by_id_with_scope;
/// ```
///
/// ```compile_fail,E0451
/// fn forge(inner: &mut batter_sqlx::PgAtomicScope) {
///     let _ = runledger_postgres::PgIntentScope { inner };
/// }
/// ```
/// ```compile_fail,E0382
/// # async fn example(pool: &runledger_postgres::RunledgerDatabase, intent: &runledger_postgres::jobs::JobEnqueueIntent<'_>) {
/// runledger_postgres::run_atomic(pool, async |mut scope| {
///     let queue = scope.queue();
///     scope.record_required_job_enqueue_intent(intent).await
/// }).await;
/// # }
/// ```
pub struct PgIntentScope<'a> {
    inner: &'a mut PgAtomicScope,
}

macro_rules! atomic_scope_methods {
    () => {
        /// Reads a provisional, payload-free snapshot in an exact, caller-authorized job scope.
        /// Column grants alone do not isolate tenants. A missing row never proves rollback or authorizes replay.
        /// See [`PgIntentScope`] for migration from the pool readers.
        #[allow(
            clippy::result_large_err,
            reason = "retain concrete query and cleanup errors like the other scoped operations"
        )]
        pub async fn reconcile_job_enqueue_intent(
            &mut self,
            scope: crate::jobs::JobScope,
            intent_id: sqlx::types::Uuid,
        ) -> Result<IntentReconciliation, PgScopeError<Error>> {
            self.inner
                .application(async |sql| reconciliation::read(sql, scope, intent_id).await)
                .await
        }

        /// Run application SQL inside a protected savepoint. Returned values remain
        /// provisional inside the runner. Raw SQL must not bypass queue ordering.
        pub async fn application<T, E>(
            &mut self,
            work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
        ) -> Result<T, PgScopeError<E>> {
            self.inner.application(work).await
        }
    };
}

impl<'a> PgIntentScope<'a> {
    atomic_scope_methods!();

    #[allow(
        clippy::result_large_err,
        reason = "retain the existing concrete operation and cleanup errors at this API boundary"
    )]
    pub async fn record_required_job_enqueue_intent(
        &mut self,
        intent: &JobEnqueueIntent<'_>,
    ) -> Result<AcceptedIntentOutcome, PgScopeError<RequiredIntentError>> {
        self.inner
            .application(async |sql| AcceptedIntentOutcome::record(sql, intent).await)
            .await
    }

    #[allow(
        clippy::result_large_err,
        reason = "retain the existing concrete operation and cleanup errors at this API boundary"
    )]
    pub async fn observe_job_enqueue_intent(
        &mut self,
        intent: &JobEnqueueIntent<'_>,
    ) -> Result<JobEnqueueIntentOutcome, PgScopeError<Error>> {
        self.inner
            .application(async |sql| {
                crate::jobs::record_job_enqueue_intent_in_transaction(sql, intent).await
            })
            .await
    }

    /// Irreversibly end intent recording for this transaction.
    pub fn queue(self) -> PgQueueScope<'a> {
        PgQueueScope { inner: self.inner }
    }
}

/// Queue phase: enqueue and application SQL, but no further intent recording.
///
/// Enqueue-then-record cannot be expressed through named operations:
/// ```compile_fail,E0599
/// # async fn example(pool: &runledger_postgres::RunledgerDatabase, request: &runledger_postgres::jobs::JobEnqueue<'_>, intent: &runledger_postgres::jobs::JobEnqueueIntent<'_>) {
/// runledger_postgres::run_atomic(pool, async |scope| {
///     let mut queue = scope.queue();
///     queue.enqueue_job(request).await?;
///     queue.record_required_job_enqueue_intent(intent).await
/// }).await;
/// # }
/// ```
/// A scope cannot escape the runner or be committed independently:
/// ```compile_fail
/// # async fn example(pool: &runledger_postgres::RunledgerDatabase) {
/// runledger_postgres::run_atomic(pool, async |scope| Ok::<_, ()>(scope.queue())).await;
/// # }
/// ```
pub struct PgQueueScope<'a> {
    inner: &'a mut PgAtomicScope,
}

impl PgQueueScope<'_> {
    atomic_scope_methods!();

    #[allow(
        clippy::result_large_err,
        reason = "retain the existing concrete operation and cleanup errors at this API boundary"
    )]
    pub async fn enqueue_job(
        &mut self,
        request: &JobEnqueue<'_>,
    ) -> Result<JobEnqueueOutcome, PgScopeError<Error>> {
        self.inner
            .application(async |sql| {
                crate::jobs::enqueue_job_with_outcome_in_transaction(sql, request).await
            })
            .await
    }

    #[allow(
        clippy::result_large_err,
        reason = "retain the existing concrete operation and cleanup errors at this API boundary"
    )]
    pub async fn enqueue_job_with_execution_resource(
        &mut self,
        request: &JobEnqueue<'_>,
        resource: &str,
    ) -> Result<JobEnqueueOutcome, PgScopeError<Error>> {
        self.inner
            .application(async |sql| {
                crate::jobs::enqueue_job_with_execution_resource_in_transaction(
                    sql, request, resource,
                )
                .await
            })
            .await
    }
}
