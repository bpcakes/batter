use sqlx::{
    Encode, Executor, Postgres, Type,
    postgres::{PgArguments, PgRow},
};

use crate::statements::Statement;

#[cfg(doc)]
use super::BoundedTransaction;

#[must_use = "a bound statement runs only when executed"]
pub(crate) struct Bound<'q>(
    #[expect(
        clippy::disallowed_types,
        reason = "the one place a sqlx query value is held"
    )]
    pub(super) sqlx::query::Query<'q, Postgres, PgArguments>,
);

impl Bound<'_> {
    pub(crate) fn bind<'t, T: Encode<'t, Postgres> + Type<Postgres>>(self, value: T) -> Self {
        Self(self.0.bind(value))
    }
}

impl Statement {
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place SQL text reaches sqlx"
    )]
    pub(crate) fn query<'q>(self) -> Bound<'q> {
        Bound(sqlx::query(self.sql()))
    }
}

pub(crate) async fn fetch_optional_on_caller_pinned<'e, 'c: 'e, 'q: 'e, E>(
    query: Bound<'q>,
    executor: E,
) -> Result<Option<PgRow>, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    query.0.fetch_optional(executor).await
}

pub(crate) async fn fetch_all_on_caller_pinned<'e, 'c: 'e, 'q: 'e, E>(
    query: Bound<'q>,
    executor: E,
) -> Result<Vec<PgRow>, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    query.0.fetch_all(executor).await
}
