//! Private one-statement wire driver for [`super::PgDecisionRead`].
//!
//! `PgDecisionRead` extracts the query's owned SQL text and `PgArguments`
//! before acquiring a connection, then runs the bound statement directly on
//! `&mut PgConnection` without exposing or implementing [`sqlx::Executor`].
//! Because `Bound::take_arguments` always supplies `Some(PgArguments)`, SQLx
//! always uses the extended protocol (`Parse`, `Bind`, `Execute`), never its
//! multi-command simple query protocol.
//!
//! Every response is drained through `CommandComplete` and `ReadyForQuery`
//! before any row decoder runs:
//! - a text with no command yields `EmptyQueryResponse` without `CommandComplete`
//!   and fails closed with [`WireFailure::NoCommand`];
//! - `fetch_single` tracks cardinality explicitly (`Zero`, `One`, `Multiple`)
//!   and fails closed with [`WireFailure::MultipleRows`] when a completed
//!   command yields more than one row.

use super::{
    PgDecisionDecode, PgDecisionExecute,
    checked::{ExecuteRows, validate_void_row},
};
use futures_util::TryStreamExt;
use sqlx::{
    Connection, Either, Execute as SqlxExecute, Executor, PgConnection, Postgres, SqlStr,
    error::BoxDynError,
    postgres::{PgArguments, PgQueryResult, PgRow, PgStatement},
};
use std::{fmt, future::Future};

pub(super) struct Prepared<'c> {
    connection: &'c mut PgConnection,
}

pub(super) enum WireFailure {
    NoCommand,
    MultipleRows,
    Sqlx(sqlx::Error),
}

enum Completion {
    AwaitingCommand,
    CommandComplete,
}

enum SingleRow {
    Zero,
    One(PgRow),
    Multiple,
}

pub(super) struct ExecuteOutput {
    result: PgQueryResult,
    unexpected_row: Option<sqlx::Error>,
}

impl<'c> Prepared<'c> {
    pub(super) fn new(connection: &'c mut PgConnection) -> Option<Self> {
        // Mandatory profile verification just executed a persistent query on this
        // physical connection. An entry proves its cache is enabled, including
        // when the pool's current connect options differ from this checkout's.
        (connection.cached_statements_size() > 0).then_some(Self { connection })
    }

    pub(super) async fn fetch_single(
        self,
        sql: SqlStr,
        arguments: PgArguments,
    ) -> Result<Option<PgRow>, WireFailure> {
        let cardinality = self
            .collect(sql, arguments, SingleRow::Zero, |state, step| {
                if let Either::Right(row) = step {
                    *state = match std::mem::replace(state, SingleRow::Multiple) {
                        SingleRow::Zero => SingleRow::One(row),
                        SingleRow::One(_) | SingleRow::Multiple => SingleRow::Multiple,
                    };
                }
            })
            .await?;
        match cardinality {
            SingleRow::Zero => Ok(None),
            SingleRow::One(row) => Ok(Some(row)),
            SingleRow::Multiple => Err(WireFailure::MultipleRows),
        }
    }

    pub(super) async fn fetch_all(
        self,
        sql: SqlStr,
        arguments: PgArguments,
    ) -> Result<Vec<PgRow>, WireFailure> {
        self.collect(sql, arguments, Vec::new(), |rows, step| {
            if let Either::Right(row) = step {
                rows.push(row);
            }
        })
        .await
    }

    pub(super) async fn execute(
        self,
        sql: SqlStr,
        arguments: PgArguments,
        rows: ExecuteRows,
    ) -> Result<ExecuteOutput, WireFailure> {
        self.collect(
            sql,
            arguments,
            ExecuteOutput {
                result: PgQueryResult::default(),
                unexpected_row: None,
            },
            |output, step| match step {
                Either::Left(result) => output.result.extend([result]),
                Either::Right(row) => match rows {
                    ExecuteRows::Ignore => {}
                    ExecuteRows::VoidOnly => {
                        if output.unexpected_row.is_none()
                            && let Err(error) = validate_void_row(&row)
                        {
                            output.unexpected_row = Some(error);
                        }
                    }
                },
            },
        )
        .await
    }

    /// Drain the driver stream through `CommandComplete` and `ReadyForQuery`
    /// before releasing accumulated output to any caller row decoder.
    async fn collect<T>(
        self,
        sql: SqlStr,
        arguments: PgArguments,
        mut output: T,
        mut retain: impl FnMut(&mut T, Either<PgQueryResult, PgRow>),
    ) -> Result<T, WireFailure> {
        let mut completion = Completion::AwaitingCommand;
        let mut response = self.connection.fetch_many(Bound::new(sql, arguments));
        while let Some(step) = response.try_next().await.map_err(WireFailure::Sqlx)? {
            if step.is_left() {
                completion = Completion::CommandComplete;
            }
            retain(&mut output, step);
        }
        match completion {
            Completion::CommandComplete => Ok(output),
            Completion::AwaitingCommand => Err(WireFailure::NoCommand),
        }
    }
}

impl fmt::Debug for Prepared<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Prepared")
    }
}

/// Owned SQL text and OID-bound parameters handed once to `PgConnection`.
struct Bound {
    sql: SqlStr,
    supply: Supply,
}

enum Supply {
    Pending(PgArguments),
    Supplied,
}

impl Bound {
    fn new(sql: SqlStr, arguments: PgArguments) -> Self {
        Self {
            sql,
            supply: Supply::Pending(arguments),
        }
    }
}

impl SqlxExecute<'static, Postgres> for Bound {
    fn sql(self) -> SqlStr {
        self.sql
    }

    // Always describe on the decision connection itself.
    fn statement(&self) -> Option<&PgStatement> {
        None
    }

    fn take_arguments(&mut self) -> Result<Option<PgArguments>, BoxDynError> {
        match std::mem::replace(&mut self.supply, Supply::Supplied) {
            Supply::Pending(arguments) => Ok(Some(arguments)),
            // Never `None`, which would select SQLx's simple query protocol.
            Supply::Supplied => Err("decision arguments were already supplied".into()),
        }
    }

    // Always prepare a named statement. Between Parse and Bind SQLx resolves
    // any uncached described result or parameter OIDs via simple-query catalog
    // lookups, which destroy an unnamed statement; the named statement ends
    // with the retired session.
    fn persistent(&self) -> bool {
        true
    }
}

pub(super) trait Mode<D>: Send {
    type Wire: Send;
    type Output: Send;

    fn run<'c>(
        prepared: Prepared<'c>,
        sql: SqlStr,
        arguments: PgArguments,
    ) -> impl Future<Output = Result<Self::Wire, WireFailure>> + Send + 'c;

    fn decode(decode: D, wire: Self::Wire) -> Result<Self::Output, sqlx::Error>;
}

pub(super) struct FetchOne;
pub(super) struct FetchOptional;
pub(super) struct FetchAll;
pub(super) struct Execute;

impl<D: PgDecisionDecode> Mode<D> for FetchOne {
    type Wire = Option<PgRow>;
    type Output = D::Output;

    fn run<'c>(
        prepared: Prepared<'c>,
        sql: SqlStr,
        arguments: PgArguments,
    ) -> impl Future<Output = Result<Option<PgRow>, WireFailure>> + Send + 'c {
        prepared.fetch_single(sql, arguments)
    }

    fn decode(mut decode: D, wire: Option<PgRow>) -> Result<D::Output, sqlx::Error> {
        match wire {
            Some(row) => decode.decode_row(row),
            None => Err(sqlx::Error::RowNotFound),
        }
    }
}

impl<D: PgDecisionDecode> Mode<D> for FetchOptional {
    type Wire = Option<PgRow>;
    type Output = Option<D::Output>;

    fn run<'c>(
        prepared: Prepared<'c>,
        sql: SqlStr,
        arguments: PgArguments,
    ) -> impl Future<Output = Result<Option<PgRow>, WireFailure>> + Send + 'c {
        prepared.fetch_single(sql, arguments)
    }

    fn decode(mut decode: D, wire: Option<PgRow>) -> Result<Option<D::Output>, sqlx::Error> {
        match wire {
            Some(row) => decode.decode_row(row).map(Some),
            None => Ok(None),
        }
    }
}

impl<D: PgDecisionDecode> Mode<D> for FetchAll {
    type Wire = Vec<PgRow>;
    type Output = Vec<D::Output>;

    fn run<'c>(
        prepared: Prepared<'c>,
        sql: SqlStr,
        arguments: PgArguments,
    ) -> impl Future<Output = Result<Vec<PgRow>, WireFailure>> + Send + 'c {
        prepared.fetch_all(sql, arguments)
    }

    fn decode(mut decode: D, wire: Vec<PgRow>) -> Result<Vec<D::Output>, sqlx::Error> {
        wire.into_iter().map(|row| decode.decode_row(row)).collect()
    }
}

impl<D: PgDecisionExecute> Mode<D> for Execute {
    type Wire = ExecuteOutput;
    type Output = PgQueryResult;

    fn run<'c>(
        prepared: Prepared<'c>,
        sql: SqlStr,
        arguments: PgArguments,
    ) -> impl Future<Output = Result<ExecuteOutput, WireFailure>> + Send + 'c {
        prepared.execute(sql, arguments, D::ROWS)
    }

    fn decode(_: D, wire: ExecuteOutput) -> Result<PgQueryResult, sqlx::Error> {
        if let Some(error) = wire.unexpected_row {
            return Err(error);
        }
        Ok(wire.result)
    }
}
