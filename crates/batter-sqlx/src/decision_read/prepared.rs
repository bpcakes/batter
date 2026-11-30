//! The only SQLx executor a decision statement reaches.
//!
//! The read takes the query value's bind arguments before it acquires a
//! connection. Every sealed query type then hands its inner value to this
//! executor (`Map` applies its mapper to the rows it returns), and the executor
//! passes the connection that value together with the taken arguments. SQLx
//! chooses the simple query protocol only for a value without arguments, so a
//! statement sent from here always uses Parse, Bind and Execute.

use futures_util::{future::BoxFuture, stream::BoxStream};
use sqlx::{
    Describe, Either, Execute, Executor, PgConnection, Postgres, SqlStr,
    error::BoxDynError,
    postgres::{PgArguments, PgQueryResult, PgRow, PgStatement, PgTypeInfo},
};
use std::fmt;

pub(super) struct Prepared<'c> {
    connection: &'c mut PgConnection,
    arguments: PgArguments,
}

impl<'c> Prepared<'c> {
    pub(super) fn new(connection: &'c mut PgConnection, arguments: PgArguments) -> Self {
        Self {
            connection,
            arguments,
        }
    }
}

impl fmt::Debug for Prepared<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Prepared")
    }
}

impl<'c> Executor<'c> for Prepared<'c> {
    type Database = Postgres;

    fn fetch_many<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxStream<'e, Result<Either<PgQueryResult, PgRow>, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + Execute<'q, Postgres>,
    {
        self.connection
            .fetch_many(Bound::new(query, self.arguments))
    }

    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxFuture<'e, Result<Option<PgRow>, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + Execute<'q, Postgres>,
    {
        self.connection
            .fetch_optional(Bound::new(query, self.arguments))
    }

    // The sealed query types never prepare or describe through their executor.
    // Refusing keeps every statement on the bound path above.
    fn prepare_with<'e>(
        self,
        _: SqlStr,
        _: &'e [PgTypeInfo],
    ) -> BoxFuture<'e, Result<PgStatement, sqlx::Error>>
    where
        'c: 'e,
    {
        Box::pin(std::future::ready(Err(unbound())))
    }

    fn describe<'e>(self, _: SqlStr) -> BoxFuture<'e, Result<Describe<Postgres>, sqlx::Error>>
    where
        'c: 'e,
    {
        Box::pin(std::future::ready(Err(unbound())))
    }
}

fn unbound() -> sqlx::Error {
    sqlx::Error::InvalidArgument("a decision read runs only its own bound statement".into())
}

/// The value SQLx receives: the query's own SQL, statement and persistence,
/// with the arguments the read took before acquisition.
struct Bound<E> {
    query: E,
    supply: Supply,
}

/// Whether the taken arguments have been handed to SQLx yet.
enum Supply {
    Pending(PgArguments),
    Supplied,
}

impl<E> Bound<E> {
    fn new(query: E, arguments: PgArguments) -> Self {
        Self {
            query,
            supply: Supply::Pending(arguments),
        }
    }
}

impl<'q, E: Execute<'q, Postgres>> Execute<'q, Postgres> for Bound<E> {
    fn sql(self) -> SqlStr {
        self.query.sql()
    }

    fn statement(&self) -> Option<&PgStatement> {
        self.query.statement()
    }

    fn take_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError> {
        match std::mem::replace(&mut self.supply, Supply::Supplied) {
            Supply::Pending(arguments) => Ok(Some(arguments)),
            // Never `None`, which would select the simple query protocol.
            Supply::Supplied => Err("decision arguments were already supplied".into()),
        }
    }

    fn persistent(&self) -> bool {
        self.query.persistent()
    }
}
