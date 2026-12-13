mod scope;
mod sealed;
pub(crate) use sealed::Dispatch;

use sqlx::postgres::PgRow;
use sqlx::query::{Map, Query, QueryScalar};
use sqlx::{IntoArguments, Postgres};

// SQLx also returns boxed executor futures. Keep Send explicit through lending
// scope callbacks; opaque futures hit the Rust limitation reported as #100013.
pub(crate) type QueryFuture<'e, T> = crate::SendFuture<'e, Result<T, sqlx::Error>>;

/// Sealed trait for SQLx 0.9 `Query`, `Map`, and `QueryScalar` (`query!`/`query_as!`/
/// `query_scalar!` and runtime `sqlx::query`/`query_scalar`; excludes `QueryAs`). Use
/// [`crate::PgDecisionQuery`] on [`crate::PgDecisionRead`] for final decision reads.
///
/// ```compile_fail,E0603
/// use batter_sqlx::native_query::sealed::Sealed;
/// ```
///
/// ```compile_fail,E0603
/// use batter_sqlx::native_query::sealed::Dispatch;
/// ```
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl batter_sqlx::PgNativeQuery for Forged {
///     type Output = ();
/// }
/// ```
///
/// ```no_run
/// async fn first<Q: batter_sqlx::PgNativeQuery, E>(
///     queries: &batter_sqlx::PgQueryHandle<'_, impl Fn(batter_core::operation::OperationError<sqlx::Error>) -> E>,
///     query: Q,
/// ) -> Result<Q::Output, E> {
///     queries.fetch_one(query).await
/// }
/// ```
///
/// ```compile_fail,E0599
/// async fn bypass<Q: batter_sqlx::PgNativeQuery>(query: Q, pool: &sqlx::PgPool) {
///     query.execute_with(pool).await;
/// }
/// ```
///
/// ```compile_fail,E0599
/// use batter_sqlx::*;
/// async fn bypass<Q: PgNativeQuery>(query: Q, pool: &sqlx::PgPool) {
///     Q::Driver::execute(query, pool).await;
/// }
/// ```
pub trait PgNativeQuery: sealed::Sealed<Self::Output> + Send + Sized {
    /// Native row, mapped output or scalar selected by the SQLx query.
    type Output: Send + Unpin;
}

impl<'q, A> PgNativeQuery for Query<'q, Postgres, A>
where
    A: 'q + Send + IntoArguments<Postgres>,
{
    type Output = PgRow;
}
impl<'q, F, O, A> PgNativeQuery for Map<'q, Postgres, F, A>
where
    F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
    O: Send + Unpin,
    A: 'q + Send + IntoArguments<Postgres>,
{
    type Output = O;
}
impl<'q, O, A> PgNativeQuery for QueryScalar<'q, Postgres, O, A>
where
    O: Send + Unpin,
    A: 'q + Send + IntoArguments<Postgres>,
    (O,): for<'r> sqlx::FromRow<'r, PgRow>,
{
    type Output = O;
}
