use crate::{
    PgAtomicError, PgAtomicScope, PgSessionProfile, run_atomic_profiled_in,
    run_atomic_profiled_pool,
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
        profile.reset_and_apply(&mut probe).await?;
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
            .after_connect(move |connection, _| {
                let profile = Arc::clone(&on_connect);
                Box::pin(async move { profile.reset_and_apply(connection).await })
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

    /// Run an atomic workflow preserving this pool's [`PgSessionProfile`].
    pub async fn run_atomic<T, E>(
        &self,
        work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
    ) -> Result<T, PgAtomicError<T, E>> {
        run_atomic_profiled_pool(self, work).await
    }

    /// Run an atomic workflow under `context` while preserving this pool's [`PgSessionProfile`].
    /// Prefer this over `run_atomic_in(database.pool(), ...)`, which resets the session to defaults.
    pub async fn run_atomic_in<T, E>(
        &self,
        context: &OperationContext,
        operation: &'static str,
        work: impl AsyncFnOnce(&mut PgAtomicScope) -> Result<T, E>,
    ) -> Result<T, OperationError<PgAtomicError<T, E>>> {
        run_atomic_profiled_in(self, context, operation, work).await
    }

    /// Native access under the declared profile. Passing this raw pool to [`crate::run_atomic`]
    /// or [`crate::run_atomic_in`] resets the session to defaults; prefer [`Self::run_atomic`]
    /// or [`Self::run_atomic_in`] to preserve the profile inside atomic callbacks.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Immutable declared policy, shared with profiled owned scopes.
    pub fn profile(&self) -> &PgSessionProfile {
        &self.profile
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
