//! The bound statement, the only sqlx query value the crate holds, and the
//! two functions that run one on a caller-pinned executor.

use sqlx::{
    Encode, Executor, Postgres, Type,
    postgres::{PgArguments, PgRow},
};

use crate::statements::Statement;

#[cfg(doc)]
use super::BoundedTransaction;

/// A declared statement with its arguments bound, constructed only by
/// [`Statement::query`]: every query this crate runs.
///
/// Its query is private to the `transaction` module, so it runs only inside
/// a [`BoundedTransaction`], whose `search_path` is pinned to the limiter's
/// schema, or through [`fetch_optional_on_caller_pinned`] and
/// [`fetch_all_on_caller_pinned`] for the low-level attempt seam, whose
/// caller pins it. sqlx's query types are disallowed everywhere else.
#[must_use = "a bound statement runs only when executed"]
pub(crate) struct Bound<'q>(
    #[expect(
        clippy::disallowed_types,
        reason = "the one place a sqlx query value is held"
    )]
    pub(super) sqlx::query::Query<'q, Postgres, PgArguments>,
);

impl Bound<'_> {
    /// Binds the next parameter.
    pub(crate) fn bind<'t, T: Encode<'t, Postgres> + Type<Postgres>>(self, value: T) -> Self {
        Self(self.0.bind(value))
    }
}

impl Statement {
    /// The statement ready for binding.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place SQL text reaches sqlx"
    )]
    pub(crate) fn query<'q>(self) -> Bound<'q> {
        Bound(sqlx::query(self.sql()))
    }
}

/// Runs `query` on an executor of the caller's own transaction and returns
/// its row, if any. Only `attempts::low_level` calls this: its caller owns
/// the transaction and must already have pinned its `search_path` to the
/// limiter's schema, as Batter's profiled sessions do.
pub(crate) async fn fetch_optional_on_caller_pinned<'e, 'c: 'e, 'q: 'e, E>(
    query: Bound<'q>,
    executor: E,
) -> Result<Option<PgRow>, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    query.0.fetch_optional(executor).await
}

/// Runs `query` on an executor of the caller's own transaction and returns
/// every row. The same obligation as [`fetch_optional_on_caller_pinned`]
/// applies.
pub(crate) async fn fetch_all_on_caller_pinned<'e, 'c: 'e, 'q: 'e, E>(
    query: Bound<'q>,
    executor: E,
) -> Result<Vec<PgRow>, sqlx::Error>
where
    E: Executor<'c, Database = Postgres>,
{
    query.0.fetch_all(executor).await
}
