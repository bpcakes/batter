//! Compile-time-checked decision query decoders and macro support.
//!
//! The declarative macros in [`super::macros`] delegate SQL, parameter, and
//! output verification to the consumer's `sqlx::query*!` macros (using SQLx
//! offline `.sqlx/` metadata or a live database when not offline) inside
//! uncalled witness closures, then build an ordinary [`PgDecisionQuery`] whose
//! parameters are encoded solely through [`PgDecisionBind`].

mod column_name;

use super::{
    PgDecisionBind, PgDecisionDecode, PgDecisionQuery,
    bind::{ArgumentsState, bind_parameter},
    query::{self, decode_scalar},
};
use column_name::matches_field_column;
use sqlx::{
    Column, Decode, Postgres, Row, Type,
    postgres::{PgRow, types::Oid},
    query::{Map, Query, QueryScalar},
};
use std::{fmt, marker::PhantomData};

/// Built-in `pg_type.oid` for `void` (`src/include/catalog/pg_type.dat`).
const VOID_OID: Oid = Oid(2278);

pub(super) use execute_private::ExecuteRows;

pub(super) fn validate_void_row(row: &PgRow) -> Result<(), sqlx::Error> {
    for (ordinal, column) in row.columns().iter().enumerate() {
        let ty = column.type_info();
        if ty.oid() != Some(VOID_OID) {
            return Err(sqlx::Error::ColumnDecode {
                index: ordinal.to_string(),
                source: format!(
                    "checked execute query returned unexpected non-VOID column type {ty}"
                )
                .into(),
            });
        }
    }
    Ok(())
}

pub(super) mod execute_private {
    /// How `Prepared::execute` handles returned rows during stream drain.
    #[derive(Clone, Copy)]
    pub enum ExecuteRows {
        /// Text-built `PgDecisionQuery::new`: discard returned rows immediately.
        Ignore,
        /// Compile-time-checked `decision_query_execute!`: inspect column OIDs
        /// inline without retaining row payloads and reject any non-`VOID` column.
        VoidOnly,
    }

    pub trait Sealed {
        const ROWS: ExecuteRows;
    }
}

/// Sealed marker for unmapped decision queries accepted by
/// [`super::PgDecisionRead::execute`].
///
/// Implemented only for `()` (text-built [`PgDecisionQuery::new`]) and
/// [`PgCheckedExecute`] (compile-time-checked [`crate::decision_query_execute!`]).
/// Row-decoding queries (`scalar`, `column`, `map`, `try_map`,
/// [`PgCheckedScalar`], [`PgCheckedRow`]) are rejected at compile time.
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl batter_sqlx::PgDecisionExecute for Forged {}
/// ```
pub trait PgDecisionExecute: execute_private::Sealed + Send {}

impl execute_private::Sealed for () {
    const ROWS: ExecuteRows = ExecuteRows::Ignore;
}
impl PgDecisionExecute for () {}

/// Marker attached by [`crate::decision_query_execute!`] for a compile-time
/// verified statement that returns no non-`VOID` columns.
///
/// Accepted by [`super::PgDecisionRead::execute`]. Rejected at compile time by
/// `fetch_one`, `fetch_optional`, `fetch_all`, [`PgDecisionQuery::bind`],
/// [`PgDecisionQuery::map`], and [`PgDecisionQuery::try_map`].
///
/// At runtime, any returned row whose columns are not all PostgreSQL `VOID`
/// (`OID 2278`) fails closed with [`super::PgDecisionError::Statement`]
/// carrying [`sqlx::Error::ColumnDecode`], catching deployed schema drift such
/// as a `VOID` routine changed to return a boolean decision without retaining
/// row payloads in memory. (A drifted statement that returns zero rows reports
/// `rows_affected() == 0`.)
///
/// Construct this marker through [`crate::decision_query_execute!`]; the
/// underlying macro-expansion constructors live under [`crate::low_level`]
/// (`#[doc(hidden)]`) because bypassing the macro skips compile-time metadata
/// verification.
pub struct PgCheckedExecute(());

impl fmt::Debug for PgCheckedExecute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgCheckedExecute")
    }
}

impl execute_private::Sealed for PgCheckedExecute {
    const ROWS: ExecuteRows = ExecuteRows::VoidOnly;
}

impl PgDecisionExecute for PgCheckedExecute {}

/// Checked single-column scalar decoder attached by
/// [`crate::decision_query_scalar!`].
///
/// Enforces the same runtime single-column arity and `Type::compatible`
/// (including `NULL`) checks as [`super::PgDecisionScalar`], while preventing
/// additional unchecked `.bind(...)` calls and `execute` dispatch at compile
/// time.
///
/// Construct this marker through [`crate::decision_query_scalar!`]; the
/// underlying macro-expansion constructors live under [`crate::low_level`]
/// (`#[doc(hidden)]`) because bypassing the macro skips compile-time metadata
/// verification.
pub struct PgCheckedScalar<T>(PhantomData<fn() -> T>);

impl<T> fmt::Debug for PgCheckedScalar<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgCheckedScalar")
    }
}

impl<T> query::private::Sealed<T> for PgCheckedScalar<T>
where
    T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
{
    fn decode_row(&mut self, row: PgRow) -> Result<T, sqlx::Error> {
        decode_scalar::<T>(row)
    }
}

impl<T> PgDecisionDecode for PgCheckedScalar<T>
where
    T: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
{
    type Output = T;
}

/// Checked multi-column row decoder attached by [`crate::decision_query_as!`].
///
/// Decodes each declared struct field by unique SQLx column base name after
/// verifying exact column count and `Type::compatible` (including `NULL`),
/// while preventing additional unchecked `.bind(...)` calls and `execute`
/// dispatch at compile time.
///
/// Construct this marker through [`crate::decision_query_as!`]; the
/// underlying macro-expansion constructors live under [`crate::low_level`]
/// (`#[doc(hidden)]`) because bypassing the macro skips compile-time metadata
/// verification.
pub struct PgCheckedRow<O> {
    decode: fn(PgRow) -> Result<O, sqlx::Error>,
}

impl<O> fmt::Debug for PgCheckedRow<O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgCheckedRow")
    }
}

impl<O: Send> query::private::Sealed<O> for PgCheckedRow<O> {
    fn decode_row(&mut self, row: PgRow) -> Result<O, sqlx::Error> {
        (self.decode)(row)
    }
}

impl<O: Send> PgDecisionDecode for PgCheckedRow<O> {
    type Output = O;
}

/// Unchecked low-level macro-expansion support for [`crate::decision_query_execute!`],
/// [`crate::decision_query_scalar!`], and [`crate::decision_query_as!`].
///
/// Placed under [`crate::low_level`] (and `#[doc(hidden)]`) because Rust
/// requires items invoked from `#[macro_export]` macros to be `pub` on `$crate`
/// and SQLx's `query*!` macros produce the same Rust types as runtime
/// `sqlx::query*()` constructors. Calling these functions directly bypasses
/// compile-time SQL/metadata checking while still constructing `PgChecked*`
/// markers: callers who bypass the macros own all SQL, parameter, and output
/// verification and have no semver compatibility guarantee.
#[doc(hidden)]
pub mod macro_support {
    use super::*;

    /// Internal lifetime-erased SQLx witness trait implemented for every
    /// [`PgDecisionBind`] type.
    pub use super::super::bind::CheckedBind;

    /// Alias for [`sqlx::postgres::PgRow`] used in macro-generated decoders.
    pub type PgRow = sqlx::postgres::PgRow;

    /// Alias for [`sqlx::Error`] used in macro-generated decoders.
    pub type SqlxError = sqlx::Error;

    /// Zero-sized `'static` type witness carrying an already-encoded argument's
    /// SQLx check shape without borrowing caller locals or temporaries.
    pub struct ArgWitness<T: 'static>(PhantomData<fn() -> T>);

    impl<T: 'static> Clone for ArgWitness<T> {
        fn clone(&self) -> Self {
            *self
        }
    }

    impl<T: 'static> Copy for ArgWitness<T> {}

    /// Internal OID-only parameter accumulator populated eagerly as each macro
    /// argument is evaluated.
    pub struct CheckedArgs {
        arguments: ArgumentsState,
    }

    impl CheckedArgs {
        /// Create an empty parameter accumulator before evaluating arguments.
        #[allow(
            clippy::new_without_default,
            reason = "internal macro-expansion helper, not a public API type"
        )]
        pub fn new() -> Self {
            Self {
                arguments: ArgumentsState::new(),
            }
        }

        /// Immediately encode and append one built-in OID-backed parameter
        /// (installing the iterative JSON dismantling guard before subsequent
        /// macro arguments evaluate) and return its `'static` type witness.
        pub fn bind<T: PgDecisionBind + CheckedBind>(
            &mut self,
            mut value: T,
        ) -> ArgWitness<T::StaticWitness> {
            bind_parameter(&mut self.arguments, &mut value);
            ArgWitness(PhantomData)
        }
    }

    impl fmt::Debug for CheckedArgs {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("CheckedArgs")
        }
    }

    // CheckedArgs and ArgWitness must stay Send + Sync so `decision_query_*!`
    // with `.await` in a later bind expression remains Send inside spawned futures.
    const _: fn() = || {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<CheckedArgs>();
        assert_send::<ArgWitness<String>>();
        assert_sync::<ArgWitness<String>>();
    };

    /// Zero-sized witness connecting an anonymous `sqlx::query!` record to an
    /// explicit struct literal without implicit `.into()` coercions.
    pub struct RecordWitness<R>(PhantomData<fn() -> R>);

    impl<R> RecordWitness<R> {
        /// Type-check exact field types without running the closure.
        pub fn check_fields<O>(self, _check: impl FnOnce(R) -> O) {}
    }

    /// Materialize a previously bound argument's `'static` SQLx check type
    /// inside an uncalled witness closure without borrowing caller inputs.
    #[allow(
        clippy::unreachable,
        reason = "only referenced inside uncalled compile-time witness closures"
    )]
    pub fn phantom<T: 'static>(_: ArgWitness<T>) -> T {
        unreachable!("compile-time type witness must never be called at runtime")
    }

    /// Verify that a SQLx `query!` witness targets PostgreSQL and yields rows,
    /// returning its inferred record type for exact field checking.
    pub fn record_witness<'q, R, F, A>(
        _witness: impl FnOnce() -> Map<'q, Postgres, F, A>,
    ) -> RecordWitness<R>
    where
        F: FnMut(PgRow) -> Result<R, sqlx::Error> + Send,
    {
        RecordWitness(PhantomData)
    }

    /// Seal a checked execute query from a SQLx `query!` witness closure, SQL
    /// text, and eagerly bound [`CheckedArgs`]. Calling this directly bypasses
    /// compile-time SQL verification.
    pub fn execute<'q, A>(
        _witness: impl FnOnce() -> Query<'q, Postgres, A>,
        sql: &'static str,
        args: CheckedArgs,
    ) -> PgDecisionQuery<PgCheckedExecute> {
        PgDecisionQuery::from_checked(sql, args.arguments, PgCheckedExecute(()))
    }

    /// Seal a checked scalar query from a SQLx `query_scalar!` witness closure,
    /// SQL text, and eagerly bound [`CheckedArgs`]. Calling this directly
    /// bypasses compile-time SQL verification.
    pub fn scalar<'q, O, A>(
        _witness: impl FnOnce() -> QueryScalar<'q, Postgres, O, A>,
        sql: &'static str,
        args: CheckedArgs,
    ) -> PgDecisionQuery<PgCheckedScalar<O>>
    where
        O: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
    {
        PgDecisionQuery::from_checked(sql, args.arguments, PgCheckedScalar(PhantomData))
    }

    /// Seal a checked multi-column row query from a SQLx `query_as!` witness
    /// closure, SQL text, eagerly bound [`CheckedArgs`], and row decoder.
    /// Calling this directly bypasses compile-time SQL verification.
    pub fn row<'q, O, F, A>(
        _witness: impl FnOnce() -> Map<'q, Postgres, F, A>,
        sql: &'static str,
        args: CheckedArgs,
        decode: fn(PgRow) -> Result<O, sqlx::Error>,
    ) -> PgDecisionQuery<PgCheckedRow<O>>
    where
        F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
        O: Send,
    {
        PgDecisionQuery::from_checked(sql, args.arguments, PgCheckedRow { decode })
    }

    /// Fail closed if runtime schema drift changed the returned column count.
    pub fn require_column_count(row: &PgRow, expected: usize) -> Result<(), sqlx::Error> {
        let actual = row.columns().len();
        if actual != expected {
            return Err(sqlx::Error::ColumnDecode {
                index: "0".into(),
                source: format!(
                    "expected exactly {expected} columns for checked decision query, got {actual}"
                )
                .into(),
            });
        }
        Ok(())
    }

    /// Decode one struct field from a unique PostgreSQL output column,
    /// checking SQL type compatibility even when the value is `NULL`.
    pub fn try_get_field<'r, T>(row: &'r PgRow, field: &str) -> Result<T, sqlx::Error>
    where
        T: Decode<'r, Postgres> + Type<Postgres>,
    {
        let expected = field.strip_prefix("r#").unwrap_or(field);
        let mut matching = row
            .columns()
            .iter()
            .filter(|column| matches_field_column(column.name(), expected));
        let column = matching
            .next()
            .ok_or_else(|| sqlx::Error::ColumnNotFound(expected.into()))?;
        if matching.next().is_some() {
            return Err(sqlx::Error::ColumnDecode {
                index: expected.into(),
                source: "ambiguous output column name".into(),
            });
        }
        let ty = column.type_info();
        if !T::compatible(ty) {
            return Err(sqlx::Error::ColumnDecode {
                index: expected.into(),
                source: sqlx::error::mismatched_types::<Postgres, T>(ty),
            });
        }
        row.try_get_unchecked(column.ordinal())
    }
}
