use super::Dispatch;
use crate::{PgAtomicScope, PgFailurePolicy, PgNativeQuery, PgPolicyScope, PgScopeError};
use sqlx::postgres::PgQueryResult;

impl<T, P: PgFailurePolicy<T>> PgPolicyScope<'_, T, P> {
    /// Fetch one native SQLx row (`sqlx::Error::RowNotFound` if absent); values remain
    /// provisional until the atomic runner commits.
    ///
    /// ```no_run
    /// async fn read<P: batter_sqlx::PgFailurePolicy<i64>>(
    ///     scope: &mut batter_sqlx::PgPolicyScope<'_, i64, P>,
    /// ) -> Result<i64, P::Error> where P::Error: From<sqlx::Error> {
    ///     scope.execute(sqlx::query("SELECT 1")).await?;
    ///     let _optional = scope.fetch_optional(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await?;
    ///     let _all = scope.fetch_all(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await?;
    ///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
    /// }
    /// ```
    pub async fn fetch_one<Q: PgNativeQuery>(&mut self, query: Q) -> Result<Q::Output, P::Error>
    where
        P::Error: From<sqlx::Error>,
    {
        self.sql(async move |sql| {
            Q::Driver::fetch_one(query, sql.native_connection())
                .await
                .map_err(Into::into)
        })
        .await
    }

    /// Fetch an optional native SQLx row; values remain provisional until the atomic runner
    /// commits.
    pub async fn fetch_optional<Q: PgNativeQuery>(
        &mut self,
        query: Q,
    ) -> Result<Option<Q::Output>, P::Error>
    where
        P::Error: From<sqlx::Error>,
    {
        self.sql(async move |sql| {
            Q::Driver::fetch_optional(query, sql.native_connection())
                .await
                .map_err(Into::into)
        })
        .await
    }

    /// Fetch all native SQLx rows into a `Vec`; values remain provisional until the atomic
    /// runner commits.
    pub async fn fetch_all<Q: PgNativeQuery>(
        &mut self,
        query: Q,
    ) -> Result<Vec<Q::Output>, P::Error>
    where
        P::Error: From<sqlx::Error>,
    {
        self.sql(async move |sql| {
            Q::Driver::fetch_all(query, sql.native_connection())
                .await
                .map_err(Into::into)
        })
        .await
    }

    /// Execute a native SQLx query and return affected-row counts; effects remain provisional
    /// until the atomic runner commits.
    pub async fn execute<Q: PgNativeQuery>(&mut self, query: Q) -> Result<PgQueryResult, P::Error>
    where
        P::Error: From<sqlx::Error>,
    {
        self.sql(async move |sql| {
            Q::Driver::execute(query, sql.native_connection())
                .await
                .map_err(Into::into)
        })
        .await
    }
}

impl PgAtomicScope {
    /// Fetch one native SQLx row (`sqlx::Error::RowNotFound` if absent) with `Self::application`
    /// savepoint recovery; values remain provisional until the atomic runner commits.
    ///
    /// ```no_run
    /// # async fn example(pool: &sqlx::PgPool) -> Result<i64, Box<dyn std::error::Error>> {
    /// let value = batter_sqlx::run_atomic(pool, async |scope| {
    ///     scope.fetch_one(sqlx::query_scalar::<_, i64>("SELECT 42::bigint")).await
    /// }).await?;
    /// # Ok(value)
    /// # }
    /// ```
    pub async fn fetch_one<Q: PgNativeQuery>(
        &mut self,
        query: Q,
    ) -> Result<Q::Output, PgScopeError<sqlx::Error>> {
        self.application(async move |sql| {
            Q::Driver::fetch_one(query, sql.native_connection()).await
        })
        .await
    }

    /// Fetch an optional native SQLx row with `Self::application` savepoint recovery; values
    /// remain provisional until the atomic runner commits.
    pub async fn fetch_optional<Q: PgNativeQuery>(
        &mut self,
        query: Q,
    ) -> Result<Option<Q::Output>, PgScopeError<sqlx::Error>> {
        self.application(async move |sql| {
            Q::Driver::fetch_optional(query, sql.native_connection()).await
        })
        .await
    }

    /// Fetch all native SQLx rows into a `Vec` with `Self::application` savepoint recovery;
    /// values remain provisional until the atomic runner commits.
    pub async fn fetch_all<Q: PgNativeQuery>(
        &mut self,
        query: Q,
    ) -> Result<Vec<Q::Output>, PgScopeError<sqlx::Error>> {
        self.application(async move |sql| {
            Q::Driver::fetch_all(query, sql.native_connection()).await
        })
        .await
    }

    /// Execute a native SQLx query and return affected-row counts with `Self::application`
    /// savepoint recovery; effects remain provisional until the atomic runner commits.
    pub async fn execute<Q: PgNativeQuery>(
        &mut self,
        query: Q,
    ) -> Result<PgQueryResult, PgScopeError<sqlx::Error>> {
        self.application(async move |sql| Q::Driver::execute(query, sql.native_connection()).await)
            .await
    }
}
