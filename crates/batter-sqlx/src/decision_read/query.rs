use super::{PgDecisionBind, bind::ArgumentsState, try_get_unique};
use sqlx::{
    Column, Decode, Postgres, Row, SqlSafeStr, SqlStr, Type,
    postgres::{PgArguments, PgRow},
};
use std::{fmt, marker::PhantomData};

pub(super) mod private {
    use sqlx::postgres::PgRow;

    pub trait Sealed<O> {
        fn decode_row(&mut self, row: PgRow) -> Result<O, sqlx::Error>;
    }

    pub trait Bindable {}
}

/// Sealed bound for runtime-built queries that accept additional [`PgDecisionQuery::bind`] calls.
pub trait PgDecisionBindable: private::Bindable {}

/// Sealed decoder for rows fetched through [`super::PgDecisionRead`].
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

impl<T> private::Bindable for PgDecisionScalar<T> {}
impl<T> PgDecisionBindable for PgDecisionScalar<T> {}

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

impl<T> private::Bindable for PgDecisionColumn<T> {}
impl<T> PgDecisionBindable for PgDecisionColumn<T> {}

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

impl<F, O> private::Bindable for PgDecisionMap<F, O> {}
impl<F, O> PgDecisionBindable for PgDecisionMap<F, O> {}

/// Fallible row mapper attached by [`PgDecisionQuery::try_map`].
pub struct PgDecisionTryMap<F, O> {
    mapper: F,
    marker: PhantomData<fn() -> O>,
}

impl<F, O> fmt::Debug for PgDecisionTryMap<F, O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionTryMap")
    }
}

impl<F, O> private::Sealed<O> for PgDecisionTryMap<F, O>
where
    F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
    O: Send,
{
    fn decode_row(&mut self, row: PgRow) -> Result<O, sqlx::Error> {
        (self.mapper)(row)
    }
}

impl<F, O> PgDecisionDecode for PgDecisionTryMap<F, O>
where
    F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
    O: Send,
{
    type Output = O;
}

impl<F, O> private::Bindable for PgDecisionTryMap<F, O> {}
impl<F, O> PgDecisionBindable for PgDecisionTryMap<F, O> {}

impl private::Sealed<PgRow> for () {
    fn decode_row(&mut self, row: PgRow) -> Result<PgRow, sqlx::Error> {
        Ok(row)
    }
}

impl PgDecisionDecode for () {
    type Output = PgRow;
}

impl private::Bindable for () {}
impl PgDecisionBindable for () {}

/// One prepared statement for [`super::PgDecisionRead`]. Binds encode once, left to right, with fixed PostgreSQL OIDs.
/// Cast binds for type-specific operators or routines (`$1::citext`, `$1::json`). Type empty slices explicitly (`&[] as &[i64]`).
/// Migration: replace `PgNativeQuery` with [`crate::decision_query_execute!`], [`crate::decision_query_scalar!`], or [`Self::new`].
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
            arguments: ArgumentsState::new(),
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
            arguments: ArgumentsState::new(),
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
            arguments: ArgumentsState::new(),
            decode: PgDecisionColumn {
                name,
                marker: PhantomData,
            },
        }
    }

    /// Maps each acknowledged row. [`try_get_unique`] checks the exact column name and SQL type compatibility, including for SQL `NULL`.
    /// Migration: use this for multi-column decisions previously using the preview `decision_query_as!` and `PgCheckedRow`.
    /// Migration: returns `PgDecisionQuery<PgDecisionTryMap<F, O>>` in place of `PgDecisionQuery<F>`.
    pub fn try_map<O, F>(self, mapper: F) -> PgDecisionQuery<PgDecisionTryMap<F, O>>
    where
        F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
        O: Send,
    {
        PgDecisionQuery {
            sql: self.sql,
            arguments: self.arguments,
            decode: PgDecisionTryMap {
                mapper,
                marker: PhantomData,
            },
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

impl<D: PgDecisionBindable> PgDecisionQuery<D> {
    /// Encodes one [`PgDecisionBind`] immediately. The first bind error is reported before acquisition on an active read.
    /// Migration: generic helpers calling `PgDecisionQuery::bind` now require `D: PgDecisionBindable`.
    pub fn bind<T: PgDecisionBind>(mut self, mut value: T) -> Self {
        super::bind::bind_parameter(&mut self.arguments, &mut value);
        self
    }
}

impl<D> PgDecisionQuery<D> {
    pub(super) fn from_checked(sql: &'static str, arguments: ArgumentsState, decode: D) -> Self {
        Self {
            sql: sql.into_sql_str(),
            arguments,
            decode,
        }
    }

    #[cfg(test)]
    pub(super) fn with_bind_budget(mut self, max_bytes: usize) -> Self {
        self.arguments.set_max_bytes(max_bytes);
        self
    }

    pub(super) fn into_parts(self) -> (SqlStr, Result<PgArguments, sqlx::Error>, D) {
        (self.sql, self.arguments.into_result(), self.decode)
    }
}

impl<D> fmt::Debug for PgDecisionQuery<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgDecisionQuery")
    }
}

pub(super) fn decode_scalar<T>(row: PgRow) -> Result<T, sqlx::Error>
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
mod tests;
