//! Sealed dispatch over native SQLx PostgreSQL query types.
mod scope;

use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArguments, PgQueryResult, PgRow};
use sqlx::query::{Map, Query, QueryScalar};
use sqlx::{Executor, IntoArguments, PgConnection, Postgres};

// SQLx also returns boxed executor futures. Keep Send explicit through lending
// scope callbacks; opaque futures hit the Rust limitation reported as #100013.
pub(crate) type QueryFuture<'e, T> = crate::SendFuture<'e, Result<T, sqlx::Error>>;
mod sealed {
    pub trait Sealed {}
    impl<A> Sealed for sqlx::query::Query<'_, sqlx::Postgres, A> {}
    impl<F, A> Sealed for sqlx::query::Map<'_, sqlx::Postgres, F, A> {}
    impl<O, A> Sealed for sqlx::query::QueryScalar<'_, sqlx::Postgres, O, A> {}
}
/// A native SQLx 0.9 PostgreSQL query accepted by scope and pooled helpers.
///
/// Implemented only for `Query`, `Map` and `QueryScalar`: the types returned by
/// SQLx's `query!`, `query_as!` and `query_scalar!` macros. Native row mapping,
/// decoding and bind behavior are preserved. The runtime `sqlx::query` and
/// `sqlx::query_scalar` constructors return the same types and also work; the
/// runtime `sqlx::query_as` returns `QueryAs`, which is not accepted. Only SQLx
/// macros provide compile-time SQL checks.
/// Consumers cannot implement this trait or use it to extract a library owner.
/// Prefer the methods on [`crate::PgPolicyScope`] or [`crate::PgQueryHandle`].
///
/// Sealing does not choose SQLx's wire protocol: a value whose arguments were
/// taken through `sqlx::Execute::take_arguments` runs as a simple query, which
/// can carry several commands. Only [`crate::PgDecisionRead`] refuses such a value.
///
/// ```compile_fail,E0603
/// struct Forged;
/// impl batter_sqlx::native_query::sealed::Sealed for Forged {}
/// ```
pub trait PgNativeQuery: sealed::Sealed + Send + Sized {
    /// Native row, mapped output or scalar selected by the SQLx query.
    type Output: Send + Unpin;
    #[doc(hidden)]
    fn take_bound_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError>;
    #[doc(hidden)]
    fn fetch_one_with<'e, X>(self, executor: X) -> QueryFuture<'e, Self::Output>
    where
        Self: 'e,
        Self::Output: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
    #[doc(hidden)]
    fn fetch_optional_with<'e, X>(self, executor: X) -> QueryFuture<'e, Option<Self::Output>>
    where
        Self: 'e,
        Self::Output: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
    #[doc(hidden)]
    fn fetch_all_with<'e, X>(self, executor: X) -> QueryFuture<'e, Vec<Self::Output>>
    where
        Self: 'e,
        Self::Output: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
    #[doc(hidden)]
    fn execute_with<'e, X>(self, executor: X) -> QueryFuture<'e, PgQueryResult>
    where
        Self: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
    #[doc(hidden)]
    fn fetch_one_on<'e>(self, executor: &'e mut PgConnection) -> QueryFuture<'e, Self::Output>
    where
        Self: 'e,
        Self::Output: 'e,
    {
        self.fetch_one_with(executor)
    }
    #[doc(hidden)]
    fn fetch_optional_on<'e>(
        self,
        executor: &'e mut PgConnection,
    ) -> QueryFuture<'e, Option<Self::Output>>
    where
        Self: 'e,
        Self::Output: 'e,
    {
        self.fetch_optional_with(executor)
    }
    #[doc(hidden)]
    fn fetch_all_on<'e>(self, executor: &'e mut PgConnection) -> QueryFuture<'e, Vec<Self::Output>>
    where
        Self: 'e,
        Self::Output: 'e,
    {
        self.fetch_all_with(executor)
    }
    #[doc(hidden)]
    fn execute_on<'e>(self, executor: &'e mut PgConnection) -> QueryFuture<'e, PgQueryResult>
    where
        Self: 'e,
    {
        self.execute_with(executor)
    }
}

// The same native helpers for every sealed type: each type's own SQLx methods
// keep its row mapping, so `Map` keeps its mapper and `QueryScalar` its decoding.
macro_rules! native_helpers {
    () => {
        fn take_bound_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError> {
            sqlx::Execute::take_arguments(self)
        }
        fn fetch_one_with<'e, X>(self, executor: X) -> QueryFuture<'e, Self::Output>
        where
            Self: 'e,
            Self::Output: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(self.fetch_one(executor))
        }
        fn fetch_optional_with<'e, X>(self, executor: X) -> QueryFuture<'e, Option<Self::Output>>
        where
            Self: 'e,
            Self::Output: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(self.fetch_optional(executor))
        }
        fn fetch_all_with<'e, X>(self, executor: X) -> QueryFuture<'e, Vec<Self::Output>>
        where
            Self: 'e,
            Self::Output: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(self.fetch_all(executor))
        }
        fn execute_with<'e, X>(self, executor: X) -> QueryFuture<'e, PgQueryResult>
        where
            Self: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(executor.execute(self))
        }
    };
}

impl<'q, A> PgNativeQuery for Query<'q, Postgres, A>
where
    A: 'q + Send + IntoArguments<Postgres>,
{
    type Output = PgRow;
    native_helpers!();
}
impl<'q, F, O, A> PgNativeQuery for Map<'q, Postgres, F, A>
where
    F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
    O: Send + Unpin,
    A: 'q + Send + IntoArguments<Postgres>,
{
    type Output = O;
    native_helpers!();
}
impl<'q, O, A> PgNativeQuery for QueryScalar<'q, Postgres, O, A>
where
    O: Send + Unpin,
    A: 'q + Send + IntoArguments<Postgres>,
    (O,): for<'r> sqlx::FromRow<'r, PgRow>,
{
    type Output = O;
    native_helpers!();
}
