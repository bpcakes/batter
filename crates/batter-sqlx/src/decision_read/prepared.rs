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
    StreamExt, TryStreamExt,
    future::{BoxFuture, ready},
    stream::{self, BoxStream},
};
use sqlx::{
    Describe, Either, Execute, Executor, PgConnection, Postgres, SqlStr,
    error::BoxDynError,
    postgres::{PgArguments, PgQueryResult, PgRow, PgStatement, PgTypeInfo},
};
use std::{fmt, sync::Mutex};

pub(super) struct Prepared<'c> {
    connection: &'c mut PgConnection,
    arguments: PgArguments,
    completion: &'c Mutex<Completion>,
}

impl<'c> Prepared<'c> {
    pub(super) fn new(
        connection: &'c mut PgConnection,
        arguments: PgArguments,
        completion: &'c Mutex<Completion>,
    ) -> Self {
        Self {
            connection,
            arguments,
            completion,
        }
    }
}

impl fmt::Debug for Prepared<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Prepared")
    }
}

/// What the decision statement's response has shown, as one explicit state.
///
/// `Pending` moves once: to `Completed` at PostgreSQL's CommandComplete, to
/// `Failed` at the first error, or to `Empty` when the response ends without
/// either. The other states are final.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Completion {
    /// No command has completed and no error has arrived yet.
    Pending,
    /// PostgreSQL reported a completed command.
    Completed,
    /// The response reported an error, which is the statement's outcome.
    Failed,
    /// The response ended without a command: the text held none.
    Empty,
}

impl Completion {
    fn observe(cell: &Mutex<Self>, item: &Result<Either<PgQueryResult, PgRow>, sqlx::Error>) {
        let mut state = cell.lock().expect("private decision completion");
        if *state == Self::Pending {
            match item {
                Ok(Either::Left(_)) => *state = Self::Completed,
                Err(_) => *state = Self::Failed,
                Ok(Either::Right(_)) => {}
            }
        }
    }

    // At the end of the response: the error that replaces an empty result.
    fn finish(cell: &Mutex<Self>) -> Option<sqlx::Error> {
        let mut state = cell.lock().expect("private decision completion");
        match *state {
            Self::Pending => {
                *state = Self::Empty;
                Some(sqlx::Error::Protocol(
                    "the decision statement completed no command".into(),
                ))
            }
            Self::Completed | Self::Failed | Self::Empty => None,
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
        let completion = self.completion;
        let response = self
            .connection
            .fetch_many(Bound::new(query, self.arguments))
            .inspect(move |item| Completion::observe(completion, item));
        // Polled only after the response ended, which SQLx reports at ReadyForQuery.
        let end =
            stream::once(async move { Completion::finish(completion).map(Err) }).filter_map(ready);
        Box::pin(response.chain(end))
    }

    // SQLx's own semantics over the checked response: read it to its end, so a
    // row is returned only after PostgreSQL acknowledged the command, and keep
    // the first row.
    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxFuture<'e, Result<Option<PgRow>, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + Execute<'q, Postgres>,
    {
        let mut response = self.fetch_many(query);
        Box::pin(async move {
            let mut first = None;
            while let Some(item) = response.try_next().await? {
                if let Either::Right(row) = item {
                    first = first.or(Some(row));
                }
            }
            Ok(first)
        })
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
