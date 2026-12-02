//! Narrow OID-bound query and checked row decoders for [`super::PgDecisionRead`].

use super::{PgDecisionBind, try_get_unique};
use sqlx::{
    Arguments, Column, Decode, Postgres, Row, SqlSafeStr, SqlStr, Type,
    error::BoxDynError,
    postgres::{PgArguments, PgRow},
};
use std::{fmt, marker::PhantomData};

pub(super) mod private {
    use sqlx::postgres::PgRow;

    pub trait Sealed<O> {
        fn decode_row(&mut self, row: PgRow) -> Result<O, sqlx::Error>;
    }
}

/// Sealed row decoder attached to a [`PgDecisionQuery`] for `fetch_one`,
/// `fetch_optional`, and `fetch_all`.
///
/// Implemented for `()` (returning the raw [`PgRow`]), [`PgDecisionScalar`],
/// [`PgDecisionColumn`], [`PgDecisionMap`], and fallible row mapper functions
/// `FnMut(PgRow) -> Result<O, sqlx::Error> + Send` attached via
/// [`PgDecisionQuery::try_map`].
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl batter_sqlx::PgDecisionDecode for Forged {
///     type Output = ();
/// }
/// ```
pub trait PgDecisionDecode: private::Sealed<Self::Output> + Send {
    /// Decoded row value returned after the statement's response completes.
    type Output: Send;
}

/// Checked single-column scalar decoder attached by [`PgDecisionQuery::scalar`].
pub struct PgDecisionScalar<T>(PhantomData<fn() -> T>);

impl<T> fmt::Debug for PgDecisionScalar<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionScalar")
    }
}

impl<T> private::Sealed<T> for PgDecisionScalar<T>
where
    T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
{
    fn decode_row(&mut self, row: PgRow) -> Result<T, sqlx::Error> {
        decode_scalar::<T>(row)
    }
}

impl<T> PgDecisionDecode for PgDecisionScalar<T>
where
    T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
{
    type Output = T;
}

/// Checked unique-column decoder attached by [`PgDecisionQuery::column`].
pub struct PgDecisionColumn<T> {
    name: &'static str,
    marker: PhantomData<fn() -> T>,
}

impl<T> fmt::Debug for PgDecisionColumn<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionColumn")
    }
}

impl<T> private::Sealed<T> for PgDecisionColumn<T>
where
    T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
{
    fn decode_row(&mut self, row: PgRow) -> Result<T, sqlx::Error> {
        try_get_unique::<T>(&row, self.name)
    }
}

impl<T> PgDecisionDecode for PgDecisionColumn<T>
where
    T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
{
    type Output = T;
}

/// Infallible row mapper attached by [`PgDecisionQuery::map`].
pub struct PgDecisionMap<F, O> {
    mapper: F,
    marker: PhantomData<fn() -> O>,
}

impl<F, O> fmt::Debug for PgDecisionMap<F, O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionMap")
    }
}

impl<F, O> private::Sealed<O> for PgDecisionMap<F, O>
where
    F: FnMut(PgRow) -> O + Send,
    O: Send,
{
    fn decode_row(&mut self, row: PgRow) -> Result<O, sqlx::Error> {
        Ok((self.mapper)(row))
    }
}

impl<F, O> PgDecisionDecode for PgDecisionMap<F, O>
where
    F: FnMut(PgRow) -> O + Send,
    O: Send,
{
    type Output = O;
}

impl private::Sealed<PgRow> for () {
    fn decode_row(&mut self, row: PgRow) -> Result<PgRow, sqlx::Error> {
        Ok(row)
    }
}

impl PgDecisionDecode for () {
    type Output = PgRow;
}

impl<O, F> private::Sealed<O> for F
where
    F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
    O: Send,
{
    fn decode_row(&mut self, row: PgRow) -> Result<O, sqlx::Error> {
        (self)(row)
    }
}

impl<O, F> PgDecisionDecode for F
where
    F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
    O: Send,
{
    type Output = O;
}

pub(super) enum ArgumentsState {
    Encoded(PgArguments),
    Failed(BoxDynError),
}

/// One prepared PostgreSQL statement with OID-bound parameters for
/// [`super::PgDecisionRead`].
///
/// Unlike [`crate::PgNativeQuery`], this type does not implement
/// [`sqlx::Execute`], so external code cannot strip its bind arguments to
/// force SQLx's multi-command simple query protocol, attach foreign
/// connection-specific [`sqlx::postgres::PgStatement`] metadata, or bind
/// schema-named parameter types that trigger catalog `SELECT` lookups during
/// statement preparation.
///
/// Migration: `PgDecisionRead` no longer accepts `PgNativeQuery` (`sqlx::query`,
/// `sqlx::query_scalar`, `sqlx::query!`, `sqlx::query_as!`, `sqlx::query_scalar!`).
/// Replace `sqlx::query(...)` with [`Self::new`], `sqlx::query_scalar(...)` with
/// [`Self::scalar`] or [`Self::column`], and attach row decoders with
/// [`Self::try_map`] or [`Self::map`].
///
/// Native SQLx queries are rejected on `PgDecisionRead`:
///
/// ```compile_fail,E0308
/// async fn native_rejected(decision: batter_sqlx::PgDecisionRead<'_>) {
///     let _ = decision.execute(sqlx::query("SELECT 1")).await;
/// }
/// ```
///
/// Bind arguments cannot be taken through `sqlx::Execute`:
///
/// ```compile_fail,E0277
/// fn cannot_take_arguments(mut query: batter_sqlx::PgDecisionQuery) {
///     let _ = sqlx::Execute::take_arguments(&mut query);
/// }
/// ```
///
/// Attaching a row decoder produces a fetch-only query that `execute` rejects
/// at compile time instead of silently discarding the decoder:
///
/// ```compile_fail,E0308
/// async fn mapped_execute_rejected(decision: batter_sqlx::PgDecisionRead<'_>) {
///     let query = batter_sqlx::PgDecisionQuery::scalar::<i64>("SELECT 1");
///     let _ = decision.execute(query).await;
/// }
/// ```
#[must_use = "a decision query does nothing until passed to PgDecisionRead"]
pub struct PgDecisionQuery<D = ()> {
    sql: SqlStr,
    arguments: ArgumentsState,
    decode: D,
}

impl PgDecisionQuery<()> {
    /// Construct an unmapped decision statement from a static SQL literal or
    /// [`sqlx::AssertSqlSafe`] text.
    ///
    /// Pass directly to [`super::PgDecisionRead::execute`] for affected-row
    /// counts, to `fetch_*` for raw [`PgRow`] values, or refine with
    /// [`Self::try_map`] / [`Self::map`].
    pub fn new(sql: impl SqlSafeStr) -> Self {
        Self {
            sql: sql.into_sql_str(),
            arguments: ArgumentsState::Encoded(PgArguments::default()),
            decode: (),
        }
    }

    /// Construct a single-column scalar decision query with runtime PostgreSQL
    /// type checking, including when the column value is `NULL`.
    ///
    /// Borrowed [`sqlx::AssertSqlSafe`] SQL text is copied into an owned
    /// [`SqlStr`] immediately, so the returned query does not borrow the input
    /// string. A row with zero or more than one column, or an incompatible
    /// PostgreSQL column type, fails closed with
    /// [`super::PgDecisionError::Statement`] carrying
    /// [`sqlx::Error::ColumnDecode`].
    ///
    /// ```no_run
    /// use batter_sqlx::{PgDecisionQuery, PgDecisionRead, PgDecisionScalar};
    ///
    /// enum Queue {
    ///     Primary,
    ///     Priority,
    /// }
    ///
    /// fn pending_query(queue: Queue, id: i64) -> PgDecisionQuery<PgDecisionScalar<bool>> {
    ///     let table = match queue {
    ///         Queue::Primary => "public.requests",
    ///         Queue::Priority => "public.priority_requests",
    ///     };
    ///     let sql = format!("SELECT state = 'pending' FROM {table} WHERE id = $1");
    ///     PgDecisionQuery::scalar::<bool>(sqlx::AssertSqlSafe(sql.as_str())).bind(id)
    /// }
    ///
    /// # async fn run(read: PgDecisionRead<'_>) -> Result<bool, batter_sqlx::PgDecisionError> {
    /// read.fetch_one(pending_query(Queue::Primary, 7)).await
    /// # }
    /// ```
    pub fn scalar<T>(sql: impl SqlSafeStr) -> PgDecisionQuery<PgDecisionScalar<T>>
    where
        T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
    {
        PgDecisionQuery {
            sql: sql.into_sql_str(),
            arguments: ArgumentsState::Encoded(PgArguments::default()),
            decode: PgDecisionScalar(PhantomData),
        }
    }

    /// Construct a query that decodes one uniquely named output column via
    /// [`try_get_unique`], checking column uniqueness and SQL type compatibility
    /// even when the value is `NULL`.
    ///
    /// Borrowed [`sqlx::AssertSqlSafe`] SQL text is copied into an owned
    /// [`SqlStr`] immediately, so the returned query does not borrow the input
    /// string.
    ///
    /// ```no_run
    /// use batter_sqlx::{PgDecisionColumn, PgDecisionQuery, PgDecisionRead};
    ///
    /// enum Queue {
    ///     Primary,
    ///     Priority,
    /// }
    ///
    /// fn column_query(queue: Queue, id: i64) -> PgDecisionQuery<PgDecisionColumn<bool>> {
    ///     let table = match queue {
    ///         Queue::Primary => "public.requests",
    ///         Queue::Priority => "public.priority_requests",
    ///     };
    ///     let sql = format!("SELECT state = 'pending' AS pending FROM {table} WHERE id = $1");
    ///     PgDecisionQuery::column::<bool>(sqlx::AssertSqlSafe(sql.as_str()), "pending").bind(id)
    /// }
    ///
    /// # async fn run(read: PgDecisionRead<'_>) -> Result<bool, batter_sqlx::PgDecisionError> {
    /// read.fetch_one(column_query(Queue::Primary, 7)).await
    /// # }
    /// ```
    pub fn column<T>(
        sql: impl SqlSafeStr,
        name: &'static str,
    ) -> PgDecisionQuery<PgDecisionColumn<T>>
    where
        T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
    {
        PgDecisionQuery {
            sql: sql.into_sql_str(),
            arguments: ArgumentsState::Encoded(PgArguments::default()),
            decode: PgDecisionColumn {
                name,
                marker: PhantomData,
            },
        }
    }

    /// Decode each acknowledged row with a fallible mapper.
    ///
    /// Prefer [`try_get_unique`] inside multi-column mappers so column
    /// reordering or duplicate aliases fail closed.
    pub fn try_map<O, F>(self, mapper: F) -> PgDecisionQuery<F>
    where
        F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
        O: Send,
    {
        PgDecisionQuery {
            sql: self.sql,
            arguments: self.arguments,
            decode: mapper,
        }
    }

    /// Transform each acknowledged row with an infallible mapper.
    pub fn map<O, F>(self, mapper: F) -> PgDecisionQuery<PgDecisionMap<F, O>>
    where
        F: FnMut(PgRow) -> O + Send,
        O: Send,
    {
        PgDecisionQuery {
            sql: self.sql,
            arguments: self.arguments,
            decode: PgDecisionMap {
                mapper,
                marker: PhantomData,
            },
        }
    }
}

impl<D> PgDecisionQuery<D> {
    /// Encode and append one built-in OID-backed parameter (`$1`, `$2`, …).
    ///
    /// Borrowed slices and strings are encoded immediately into the owned
    /// parameter buffer without tying the query's type to the borrow lifetime.
    /// If an earlier or current parameter exceeds PostgreSQL's extended-protocol
    /// parameter count limit (`u16::MAX`, `65,535` parameters) or binary
    /// wire-size limit (`i32::MAX` bytes), the first encode failure is retained
    /// and reported as [`super::PgDecisionError::Arguments`] before any
    /// connection is acquired.
    pub fn bind<T: PgDecisionBind>(mut self, value: T) -> Self {
        if let ArgumentsState::Encoded(arguments) = &mut self.arguments {
            if arguments.len() >= usize::from(u16::MAX) {
                self.arguments = ArgumentsState::Failed(
                    "PostgreSQL prepared statements support at most 65535 parameters".into(),
                );
            } else if let Err(error) = value.encode_oid_bound(arguments) {
                self.arguments = ArgumentsState::Failed(error);
            }
        }
        self
    }

    pub(super) fn into_parts(self) -> (SqlStr, Result<PgArguments, sqlx::Error>, D) {
        let arguments = match self.arguments {
            ArgumentsState::Encoded(arguments) => Ok(arguments),
            ArgumentsState::Failed(error) => Err(sqlx::Error::Encode(error)),
        };
        (self.sql, arguments, self.decode)
    }
}

impl<D> fmt::Debug for PgDecisionQuery<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionQuery")
    }
}

fn decode_scalar<T>(row: PgRow) -> Result<T, sqlx::Error>
where
    T: for<'r> Decode<'r, Postgres> + Type<Postgres>,
{
    let columns = row.columns();
    if columns.len() != 1 {
        return Err(sqlx::Error::ColumnDecode {
            index: "0".into(),
            source: format!(
                "expected exactly 1 column for scalar decision query, got {}",
                columns.len()
            )
            .into(),
        });
    }
    let ty = columns[0].type_info();
    if !T::compatible(ty) {
        return Err(sqlx::Error::ColumnDecode {
            index: "0".into(),
            source: sqlx::error::mismatched_types::<Postgres, T>(ty),
        });
    }
    row.try_get_unchecked(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PgDecisionError, PgDecisionRead, PgSessionProfile, PgSessionTimeouts, low_level};
    use batter_core::operation::OperationOwner;
    use std::{error::Error, time::Duration};

    struct FailingBind(&'static str);

    impl crate::decision_read::bind::private::Sealed for FailingBind {
        fn encode_oid_bound(self, _: &mut PgArguments) -> Result<(), BoxDynError> {
            Err(self.0.into())
        }
    }

    impl PgDecisionBind for FailingBind {}

    fn assert_encode_message(result: Result<PgArguments, sqlx::Error>, expected: &str) {
        let error = result.expect_err("encode failure must be retained");
        let sqlx::Error::Encode(source) = error else {
            panic!("expected Encode variant, got {error:?}");
        };
        assert_eq!(source.to_string(), expected);
    }

    #[test]
    fn query_constructors_do_not_capture_borrowed_sql_lifetime() {
        #[derive(Clone, Copy)]
        enum Relation {
            Requests,
        }
        impl Relation {
            const fn sql_name(self) -> &'static str {
                match self {
                    Self::Requests => "public.requests",
                }
            }
        }

        fn build_unmapped(relation: Relation) -> PgDecisionQuery {
            let sql = format!("SELECT 1 FROM {}", relation.sql_name());
            PgDecisionQuery::new(sqlx::AssertSqlSafe(sql.as_str()))
        }

        fn build_scalar(relation: Relation) -> PgDecisionQuery<PgDecisionScalar<i64>> {
            let sql = format!("SELECT id FROM {}", relation.sql_name());
            PgDecisionQuery::scalar::<i64>(sqlx::AssertSqlSafe(sql.as_str()))
        }

        fn build_column(relation: Relation) -> PgDecisionQuery<PgDecisionColumn<i64>> {
            let sql = format!("SELECT id FROM {}", relation.sql_name());
            PgDecisionQuery::column::<i64>(sqlx::AssertSqlSafe(sql.as_str()), "id")
        }

        let (unmapped_sql, _, ()) = build_unmapped(Relation::Requests).into_parts();
        let (scalar_sql, _, _) = build_scalar(Relation::Requests).into_parts();
        let (column_sql, _, _) = build_column(Relation::Requests).into_parts();
        assert_eq!(unmapped_sql.as_str(), "SELECT 1 FROM public.requests");
        assert_eq!(scalar_sql.as_str(), "SELECT id FROM public.requests");
        assert_eq!(column_sql.as_str(), "SELECT id FROM public.requests");
    }

    #[test]
    fn bind_retains_first_encoder_and_overflow_failures_and_redacts_debug() {
        let encoder_failed = PgDecisionQuery::new("SELECT $1, $2, $3")
            .bind(FailingBind("first-secret-marker"))
            .bind(FailingBind("second-marker"))
            .bind(42_i64);
        assert_eq!(format!("{encoder_failed:?}"), "PgDecisionQuery");
        let (_, result, ()) = encoder_failed.into_parts();
        assert_encode_message(result, "first-secret-marker");

        let at_limit =
            (0..usize::from(u16::MAX)).fold(PgDecisionQuery::new("SELECT 1"), |q, _| q.bind(1_i16));
        let (_, ok_at_limit, ()) = at_limit.into_parts();
        assert_eq!(
            ok_at_limit.expect("65535 parameters must succeed").len(),
            usize::from(u16::MAX)
        );

        let overflow = (0..=usize::from(u16::MAX))
            .fold(PgDecisionQuery::new("SELECT 1"), |q, _| q.bind(1_i16))
            .bind(FailingBind("later-encoder-error"));
        assert_eq!(format!("{overflow:?}"), "PgDecisionQuery");
        let (_, result, ()) = overflow.into_parts();
        assert_encode_message(
            result,
            "PostgreSQL prepared statements support at most 65535 parameters",
        );
    }

    #[tokio::test]
    async fn failing_bind_and_overflow_report_arguments_on_all_four_methods_without_acquiring() {
        let profile = PgSessionProfile::new(
            "login",
            "login",
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )
        .expect("profile");
        let database = low_level::connect_profiled_pool_lazy(
            "postgres://login@127.0.0.1:1/unused".parse().expect("url"),
            profile,
            sqlx::postgres::PgPoolOptions::new().min_connections(0),
        )
        .expect("lazy pool");
        let owner = OperationOwner::new(Duration::from_secs(5)).expect("owner");
        let read = || {
            PgDecisionRead::within(
                &database,
                owner.context(),
                Duration::from_secs(1),
                "decision.args",
            )
            .expect("within")
        };
        let failing_scalar = || {
            PgDecisionQuery::scalar::<i64>("SELECT $1, $2")
                .bind(FailingBind("first-secret-marker"))
                .bind(FailingBind("second-marker"))
        };
        let failing_exec = PgDecisionQuery::new("SELECT $1, $2")
            .bind(FailingBind("first-secret-marker"))
            .bind(42_i64);

        let outcomes = [
            read().fetch_one(failing_scalar()).await.err(),
            read().fetch_optional(failing_scalar()).await.err(),
            read().fetch_all(failing_scalar()).await.err(),
            read().execute(failing_exec).await.err(),
        ];
        for outcome in outcomes {
            let error = outcome.expect("failing bind must fail before acquisition");
            let formatted = format!("{error} {error:?}");
            assert!(
                !formatted.contains("first-secret-marker"),
                "diagnostics must redact encode payload: {formatted}"
            );
            assert_eq!(
                error.to_string(),
                "PostgreSQL decision read could not encode its arguments; nothing was sent"
            );
            assert!(error.source().is_some(), "source must retain SqlxFailure");
            let PgDecisionError::Arguments(failure) = error else {
                panic!("expected Arguments, got {error:?}");
            };
            let sqlx::Error::Encode(cause) = failure.native() else {
                panic!("expected Encode cause, got {:?}", failure.native());
            };
            assert_eq!(cause.to_string(), "first-secret-marker");
        }

        let overflow = (0..=usize::from(u16::MAX))
            .fold(PgDecisionQuery::new("SELECT 1"), |q, _| q.bind(1_i16));
        let overflow_err = read()
            .execute(overflow)
            .await
            .expect_err("count overflow must fail before acquisition");
        assert!(matches!(overflow_err, PgDecisionError::Arguments(_)));
        assert_eq!(database.pool().size(), 0, "must never acquire");
    }
}
