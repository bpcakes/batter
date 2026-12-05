//! Narrow OID-bound query and checked row decoders for [`super::PgDecisionRead`].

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

/// Sealed marker for runtime-built [`PgDecisionQuery`] decoders that accept
/// chained [`PgDecisionQuery::bind`] calls.
///
/// Implemented for `()`, [`PgDecisionScalar`], [`PgDecisionColumn`],
/// [`PgDecisionMap`], and [`PgDecisionTryMap`]. Compile-time-checked queries
/// ([`super::PgCheckedExecute`] and [`super::PgCheckedScalar`]) intentionally omit this trait so unchecked
/// parameters cannot be appended after macro checking.
///
/// ```no_run
/// use batter_sqlx::{PgDecisionBindable, PgDecisionQuery};
///
/// fn with_tenant<D: PgDecisionBindable>(
///     query: PgDecisionQuery<D>,
///     tenant_id: i64,
/// ) -> PgDecisionQuery<D> {
///     query.bind(tenant_id)
/// }
/// ```
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl batter_sqlx::PgDecisionBindable for Forged {}
/// ```
pub trait PgDecisionBindable: private::Bindable {}

/// Sealed row decoder attached to a [`PgDecisionQuery`] for `fetch_one`,
/// `fetch_optional`, and `fetch_all`.
///
/// Implemented for `()` (returning the raw [`PgRow`]), [`PgDecisionScalar`],
/// [`PgDecisionColumn`], [`PgDecisionMap`], [`PgDecisionTryMap`],
/// and [`super::PgCheckedScalar`].
///
/// Migration: [`PgDecisionQuery::try_map`] now returns
/// `PgDecisionQuery<PgDecisionTryMap<F, O>>` instead of `PgDecisionQuery<F>`
/// (matching [`PgDecisionMap`]), and compile-time-checked queries return
/// [`super::PgCheckedScalar`].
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
/// For compile-time-checked statements over SQLx offline `.sqlx/` metadata or a
/// live PostgreSQL database, use [`crate::decision_query_execute!`]
/// or [`crate::decision_query_scalar!`]. For runtime-built text statements,
/// use [`Self::new`], [`Self::scalar`],
/// [`Self::column`], [`Self::try_map`], or [`Self::map`].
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
/// ```compile_fail,E0277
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

    /// Decode each acknowledged row with a fallible mapper.
    ///
    /// Use [`try_get_unique`] with each database column's exact name. It
    /// resolves reordered columns and verifies uniqueness and SQL type even for
    /// a NULL value.
    ///
    /// Migration: replace the preview `decision_query_as!` and `PgCheckedRow`
    /// with `PgDecisionQuery::new(sql).try_map(...)` for multi-column decisions.
    /// The mapper checks the deployed row at runtime.
    ///
    /// ```
    /// use batter_sqlx::{PgDecisionQuery, try_get_unique};
    /// struct Decision { allowed: bool, reason: Option<String> }
    /// let query = PgDecisionQuery::new("SELECT allowed, reason FROM decision_view")
    ///     .try_map(|row| Ok(Decision {
    ///         allowed: try_get_unique(&row, "allowed")?,
    ///         reason: try_get_unique(&row, "reason")?,
    ///     }));
    /// ```
    ///
    /// Migration: now returns `PgDecisionQuery<PgDecisionTryMap<F, O>>`
    /// instead of `PgDecisionQuery<F>`.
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
    /// Encode and append one built-in OID-backed parameter (`$1`, `$2`, …).
    ///
    /// Available only on runtime-built text queries ([`PgDecisionBindable`]);
    /// compile-time-checked queries constructed via
    /// [`crate::decision_query_execute!`] or [`crate::decision_query_scalar!`] fix their parameters at macro
    /// expansion time so unchecked parameters cannot be appended afterward.
    ///
    /// Migration: `PgDecisionQuery::bind` now requires `D: PgDecisionBindable`
    /// (implemented for all runtime-built text queries and omitted on
    /// compile-time-checked `PgChecked*` queries); generic helpers calling
    /// `query.bind(...)` should bound `D: PgDecisionBindable`.
    ///
    /// Borrowed slices and strings encode immediately into the owned buffer
    /// without tying the query type to the borrow lifetime. Binding fails on
    /// counts above `u16::MAX` (`65,535`), per-value lengths over `i32::MAX`,
    /// cumulative arguments over PostgreSQL 18's ~1 GiB `Bind` frame ceiling
    /// (`PQ_LARGE_MESSAGE_LIMIT` minus overhead), or `jsonb` nesting beyond
    /// this binder's `127`-container cap. The first failure stops before
    /// acquisition as [`super::PgDecisionError::Arguments`], unless already
    /// cancelled/expired on first poll ([`super::PgDecisionError::Interrupted`]).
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
