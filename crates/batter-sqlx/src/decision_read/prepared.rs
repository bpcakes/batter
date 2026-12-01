//! The only SQLx executor a decision statement reaches.
//!
//! The read takes the query value's bind arguments before it acquires a
//! connection. Every sealed query type then hands its inner value to this
//! executor (`Map` applies its mapper to the rows it returns), and the executor
//! passes the connection that value together with the taken arguments. SQLx
//! chooses the simple query protocol only for a value without arguments, so a
//! statement sent from here always uses Parse, Bind and Execute.
//!
//! The executor also watches the statement's response: a text with no command
//! completes none (PostgreSQL answers with EmptyQueryResponse, which SQLx
//! ignores), so a response that ends without a completed command ends with an
//! error here instead of an empty result.

use futures_util::{
    TryStreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use sqlx::{
    Connection, Describe, Either, Execute, Executor, PgConnection, Postgres, SqlStr,
    error::BoxDynError,
    postgres::{PgArguments, PgQueryResult, PgRow, PgStatement, PgTypeInfo},
};
use std::fmt;

pub(super) struct Prepared<'c> {
    connection: &'c mut PgConnection,
    arguments: PgArguments,
    completion: &'c mut Completion,
}

impl<'c> Prepared<'c> {
    pub(super) fn new(
        connection: &'c mut PgConnection,
        arguments: PgArguments,
        completion: &'c mut Completion,
    ) -> Option<Self> {
        // Mandatory profile verification just executed a persistent query on this
        // physical connection. An entry proves its cache is enabled, including
        // when the pool's current connect options differ from this checkout's.
        (connection.cached_statements_size() > 0).then_some(Self {
            connection,
            arguments,
            completion,
        })
    }

    /// The sole consumer of the driver stream. Its accumulator is private until
    /// CommandComplete and a successful end of stream (ReadyForQuery). Only
    /// adapter-owned retention runs here, never a caller's mapper or decoder.
    async fn collect<'q, E, T>(
        self,
        query: E,
        mut output: T,
        mut retain: impl FnMut(&mut T, Either<PgQueryResult, PgRow>),
    ) -> Result<T, sqlx::Error>
    where
        E: 'q + Execute<'q, Postgres>,
    {
        let mut response = self
            .connection
            .fetch_many(Bound::new(query, self.arguments));
        while let Some(step) = response.try_next().await? {
            if step.is_left() {
                *self.completion = Completion::CommandComplete;
            }
            retain(&mut output, step);
        }
        self.completion.finish(output)
    }
}

impl fmt::Debug for Prepared<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Prepared")
    }
}

/// A CommandComplete can still be followed by a database or transport error.
pub(super) enum Completion {
    AwaitingCommand,
    CommandComplete,
    NoCommand,
}

impl Completion {
    // Called only at a successful end of stream.
    fn finish<T>(&mut self, output: T) -> Result<T, sqlx::Error> {
        match self {
            Self::CommandComplete => Ok(output),
            Self::AwaitingCommand | Self::NoCommand => {
                *self = Self::NoCommand;
                Err(sqlx::Error::Protocol(
                    "the decision statement completed no command".into(),
                ))
            }
        }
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
        let acknowledged = self.collect(query, Vec::new(), Vec::push);
        Box::pin(
            stream::once(acknowledged)
                .map_ok(|steps| stream::iter(steps.into_iter().map(Ok)))
                .try_flatten(),
        )
    }

    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxFuture<'e, Result<Option<PgRow>, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + Execute<'q, Postgres>,
    {
        Box::pin(self.collect(query, None, |first, step| {
            if let Either::Right(row) = step {
                first.get_or_insert(row);
            }
        }))
    }

    fn execute<'e, 'q: 'e, E>(self, query: E) -> BoxFuture<'e, Result<PgQueryResult, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + Execute<'q, Postgres>,
    {
        Box::pin(
            self.collect(query, PgQueryResult::default(), |total, step| {
                if let Either::Left(result) = step {
                    total.extend([result]);
                }
            }),
        )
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

/// The value SQLx receives: the query's own SQL, with the arguments the read
/// took before acquisition.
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

    // Never the value's own prepared statement: its metadata came from another
    // connection, where the same text can name columns in another order. Without
    // it SQLx describes the statement on the decision connection.
    fn statement(&self) -> Option<&PgStatement> {
        None
    }

    fn take_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError> {
        match std::mem::replace(&mut self.supply, Supply::Supplied) {
            Supply::Pending(arguments) => Ok(Some(arguments)),
            // Never `None`, which would select the simple query protocol.
            Supply::Supplied => Err("decision arguments were already supplied".into()),
        }
    }

    // Always a named statement. Between Parse and Bind SQLx runs simple-query
    // lookups for the described types it has not cached (by OID) and for
    // uncached types declared by name nested in composite or array arguments,
    // which it checks on every execution. A simple query destroys the unnamed
    // statement; a named one ends with the retired session.
    fn persistent(&self) -> bool {
        true
    }
}
