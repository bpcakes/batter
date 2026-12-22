use crate::{
    PgAtomicError, PgAtomicScope, PgFailurePolicy, PgPolicyScope, PgScopeError, PgScopeRolledBack,
    PgScopedSql, PgSessionProfile,
    atomic_context::{retain, retain_with_fallback},
    atomic_policy::{RollbackSlot, fail_fast_profiled_pool, with_profiled_pool},
    atomic_runner::{atomic_profiled_pool, atomic_sql},
};
use batter_core::operation::{OperationContext, OperationError};
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::sync::Arc;

/// Pool enforcing an immutable `PgSessionProfile` across connect, idle-release, and acquire
/// hooks. Requires direct connections or session pooling (not transaction/statement pooling).
/// Atomic runners return only confirmed commits to these hooks. Failed cleanup closes the session.
#[derive(Clone)]
pub struct PgProfiledPool {
    pool: PgPool,
    profile: Arc<PgSessionProfile>,
}

impl std::fmt::Debug for PgProfiledPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PgProfiledPool")
    }
}

impl PgProfiledPool {
    pub(crate) async fn connect(
        options: PgConnectOptions,
        profile: PgSessionProfile,
        max_connections: u32,
    ) -> Result<Self, sqlx::Error> {
        validate_capacity(max_connections)?;
        let mut probe = options.connect().await?;
        profile.reset_and_apply_discarding(&mut probe).await?;
        drop(probe);
        let database = Self::connect_lazy(
            options,
            profile,
            PgPoolOptions::new().max_connections(max_connections),
        )?;
        drop(database.pool.acquire().await?);
        Ok(database)
    }

    pub(crate) fn connect_lazy(
        options: PgConnectOptions,
        profile: PgSessionProfile,
        pool_options: PgPoolOptions,
    ) -> Result<Self, sqlx::Error> {
        validate_capacity(pool_options.get_max_connections())?;
        let profile = Arc::new(profile);
        let on_connect = Arc::clone(&profile);
        let on_acquire = Arc::clone(&profile);
        let on_release = Arc::clone(&profile);
        let pool = pool_options
            // before_acquire runs verify_idle on every idle checkout, proving
            // backend liveness without a separate pre-acquire Sync ping.
            .test_before_acquire(false)
            .after_connect(move |connection, _| {
                let profile = Arc::clone(&on_connect);
                Box::pin(async move { profile.reset_and_apply_for_connect(connection).await })
            })
            .before_acquire(move |connection, _| {
                let profile = Arc::clone(&on_acquire);
                // Idle sessions were reset and verified at connection or release
                // but role/schema/parameter grants can change while idle. Check
                // current authority and session policy before handing it out.
                Box::pin(async move { profile.verify_idle(connection).await.map(|()| true) })
            })
            .after_release(move |connection, _| {
                let profile = Arc::clone(&on_release);
                // Fast native acquisitions skip before_acquire. Normalize before
                // publishing idle sessions; SQLx closes the connection on Err.
                Box::pin(async move { profile.reset_and_apply(connection).await.map(|()| true) })
            })
            .connect_lazy_with(options);
        Ok(Self { pool, profile })
    }

    /// Run an atomic workflow preserving this pool's [`PgSessionProfile`] without repeating
    /// fresh-connection resets; prefer [`Self::run_atomic_in`] for cooperative budgets.
    /// Outputs release only after `COMMIT`; dropping or panicking retires the connection.
    pub async fn run_atomic<T, E>(
        &self,
        work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
    ) -> Result<T, PgAtomicError<T, E>> {
        Box::pin(atomic_profiled_pool(self, work)).await
    }

    /// Run an atomic workflow under `context` preserving this pool's [`PgSessionProfile`]
    /// without repeating fresh-connection resets; retains acknowledged outcomes on interruption.
    ///
    /// ```no_run
    /// # async fn example(database: &batter_sqlx::PgProfiledPool,
    /// # context: &batter_core::operation::OperationContext) {
    /// let _ = database.run_atomic_in(context, "audit.append", async |scope| {
    ///     scope.application(async |sql| {
    ///         sqlx::query("SELECT 1").execute(sql.executor()).await
    ///     }).await
    /// }).await;
    /// # }
    /// ```
    pub async fn run_atomic_in<T, E>(
        &self,
        context: &OperationContext,
        operation: &'static str,
        work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
    ) -> Result<T, OperationError<PgAtomicError<T, E>>> {
        Box::pin(retain(context, operation, || {
            atomic_profiled_pool(self, work)
        }))
        .await
    }

    /// Run one SQL scope as a whole atomic workflow under `context`, matching [`Self::run_atomic_in`]
    /// once the callback starts. Combines idle check, `BEGIN`, and scope opening into one message on
    /// `min_connections == 0` pools (saving two round trips; `min_connections > 0` saves one via `acquire()`).
    ///
    /// # Errors
    ///
    /// Pre-callback opening failures return [`PgAtomicError::Begin`]; replaceable idle failures log
    /// under `batter_sqlx::pool` and retry once within `acquire_timeout` (losing queue position and
    /// omitting SQLx's `before_acquire` / slow-acquire logs on the idle fast path).
    ///
    /// ```no_run
    /// # async fn example(database: &batter_sqlx::PgProfiledPool,
    /// # context: &batter_core::operation::OperationContext) {
    /// let _ = database.run_atomic_sql_in(context, "audit.append", async |sql| {
    ///     sqlx::query("SELECT 1").execute(sql.executor()).await
    /// }).await;
    /// # }
    /// ```
    pub async fn run_atomic_sql_in<T, E>(
        &self,
        context: &OperationContext,
        operation: &'static str,
        work: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> Result<T, E>,
    ) -> Result<T, OperationError<PgAtomicError<T, PgScopeError<E>>>> {
        Box::pin(retain(context, operation, || atomic_sql(self, work))).await
    }

    /// Policy-bound counterpart of [`Self::run_atomic`] mapping outcomes through
    /// [`PgFailurePolicy`]; prefer [`Self::run_atomic_with_in`] for cooperative budgets.
    pub async fn run_atomic_with<T, P: PgFailurePolicy<T>>(
        &self,
        policy: &P,
        work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
    ) -> Result<T, P::Error> {
        Box::pin(with_profiled_pool(self, policy, work)).await
    }

    /// Policy-bound counterpart of [`Self::run_atomic_in`] within `context`'s budget,
    /// preserving this pool's [`PgSessionProfile`] and mapping outcomes via [`PgFailurePolicy`].
    pub async fn run_atomic_with_in<T, P: PgFailurePolicy<T>>(
        &self,
        context: &OperationContext,
        operation: &'static str,
        policy: &P,
        work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
    ) -> Result<T, OperationError<P::Error>> {
        Box::pin(retain(context, operation, || {
            with_profiled_pool(self, policy, work)
        }))
        .await
    }

    /// Fail-fast counterpart of [`Self::run_atomic_with`], rolling back the transaction on
    /// scope rejection; prefer [`Self::run_atomic_fail_fast_with_in`] for cooperative budgets.
    pub async fn run_atomic_fail_fast_with<T, P: PgFailurePolicy<T>>(
        &self,
        policy: &P,
        work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
    ) -> Result<T, P::Error>
    where
        P::Error: From<PgScopeRolledBack>,
    {
        Box::pin(fail_fast_profiled_pool(
            self,
            policy,
            work,
            RollbackSlot::default(),
        ))
        .await
    }

    /// Fail-fast counterpart of [`Self::run_atomic_with_in`] within `context`'s budget;
    /// preserves acknowledged rollback on rejection, while interruption never proves rollback.
    pub async fn run_atomic_fail_fast_with_in<T, P: PgFailurePolicy<T>>(
        &self,
        context: &OperationContext,
        operation: &'static str,
        policy: &P,
        work: impl AsyncFnOnce(PgPolicyScope<'_, T, P>) -> Result<T, P::Error>,
    ) -> Result<T, OperationError<P::Error>>
    where
        P::Error: From<PgScopeRolledBack>,
    {
        let rollback = RollbackSlot::default();
        let retained = rollback.clone();
        Box::pin(retain_with_fallback(
            context,
            operation,
            || fail_fast_profiled_pool(self, policy, work, retained),
            || rollback.get().map(|confirmed| Err(confirmed.into())),
        ))
        .await
    }

    /// Native access under the declared profile; raw SQL can mutate the current session until
    /// acquisition/idle normalization. Unprofiled `&PgPool` runners (`run_atomic*`, [`crate::PgReadOnlySnapshot::inspect`],
    /// [`crate::low_level::PgAtomicTransaction::begin`]) reset the session and strip the profile; prefer this type's `run_atomic*` methods or `inspect_profiled`.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Immutable declared policy, shared with profiled owned scopes.
    pub fn profile(&self) -> &PgSessionProfile {
        &self.profile
    }

    pub(crate) fn profile_arc(&self) -> Arc<PgSessionProfile> {
        Arc::clone(&self.profile)
    }
}

fn validate_capacity(capacity: u32) -> Result<(), sqlx::Error> {
    if capacity == 0 {
        return Err(sqlx::Error::Protocol(
            "profiled pool capacity must be positive".into(),
        ));
    }
    Ok(())
}
