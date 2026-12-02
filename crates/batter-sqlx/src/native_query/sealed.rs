//! Only the adapter can import the dispatch trait and invoke a query's driver.
use super::QueryFuture;
use sqlx::{
    Executor, IntoArguments, Postgres,
    error::BoxDynError,
    postgres::{PgArguments, PgQueryResult, PgRow},
    query::{Map, Query, QueryScalar},
};

// A method on a private supertrait would still resolve on a generic public
// bound. Associate the driver without giving the query any dispatch methods.
pub trait Sealed<O>: Sized {
    type Driver: Dispatch<Self, O>;
}

pub struct Sqlx;

impl<Q, O> Sealed<O> for Q
where
    Sqlx: Dispatch<Q, O>,
{
    type Driver = Sqlx;
}

pub trait Dispatch<Q, O> {
    fn take_arguments(query: &mut Q) -> Result<Option<PgArguments>, BoxDynError>;
    fn fetch_one<'e, X>(query: Q, executor: X) -> QueryFuture<'e, O>
    where
        Q: 'e,
        O: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
    fn fetch_optional<'e, X>(query: Q, executor: X) -> QueryFuture<'e, Option<O>>
    where
        Q: 'e,
        O: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
    fn fetch_all<'e, X>(query: Q, executor: X) -> QueryFuture<'e, Vec<O>>
    where
        Q: 'e,
        O: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
    fn execute<'e, X>(query: Q, executor: X) -> QueryFuture<'e, PgQueryResult>
    where
        Q: 'e,
        X: 'e + Executor<'e, Database = Postgres>;
}

// The same native helpers for every sealed type: each type's own SQLx methods
// keep its row mapping, so `Map` keeps its mapper and `QueryScalar` its decoding.
macro_rules! native_helpers {
    ($query:ty, $output:ty) => {
        fn take_arguments(query: &mut $query) -> Result<Option<PgArguments>, BoxDynError> {
            sqlx::Execute::take_arguments(query)
        }
        fn fetch_one<'e, X>(query: $query, executor: X) -> QueryFuture<'e, $output>
        where
            $query: 'e,
            $output: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(query.fetch_one(executor))
        }
        fn fetch_optional<'e, X>(query: $query, executor: X) -> QueryFuture<'e, Option<$output>>
        where
            $query: 'e,
            $output: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(query.fetch_optional(executor))
        }
        fn fetch_all<'e, X>(query: $query, executor: X) -> QueryFuture<'e, Vec<$output>>
        where
            $query: 'e,
            $output: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(query.fetch_all(executor))
        }
        fn execute<'e, X>(query: $query, executor: X) -> QueryFuture<'e, PgQueryResult>
        where
            $query: 'e,
            X: 'e + Executor<'e, Database = Postgres>,
        {
            Box::pin(executor.execute(query))
        }
    };
}

impl<'q, A> Dispatch<Query<'q, Postgres, A>, PgRow> for Sqlx
where
    A: 'q + Send + IntoArguments<Postgres>,
{
    native_helpers!(Query<'q, Postgres, A>, PgRow);
}
impl<'q, F, O, A> Dispatch<Map<'q, Postgres, F, A>, O> for Sqlx
where
    F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
    O: Send + Unpin,
    A: 'q + Send + IntoArguments<Postgres>,
{
    native_helpers!(Map<'q, Postgres, F, A>, O);
}
impl<'q, O, A> Dispatch<QueryScalar<'q, Postgres, O, A>, O> for Sqlx
where
    O: Send + Unpin,
    A: 'q + Send + IntoArguments<Postgres>,
    (O,): for<'r> sqlx::FromRow<'r, PgRow>,
{
    native_helpers!(QueryScalar<'q, Postgres, O, A>, O);
}
