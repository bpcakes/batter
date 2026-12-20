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

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum CacheProof {
    PoolProven,
    CheckConnection,
}

impl<'c> Prepared<'c> {
    pub(super) fn new(connection: &'c mut PgConnection, proof: CacheProof) -> Option<Self> {
        // Every physical connection in PgProfiledPool executes a persistent
        // query in after_connect. PoolProven holds only when every opened
        // connection observed cached_statements_size() > 0; otherwise
        // before_acquire re-probed the connection so cached_statements_size()
        // reflects this exact checkout's immutable cache setting.
        (proof == CacheProof::PoolProven || connection.cached_statements_size() > 0)
            .then_some(Self { connection })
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
