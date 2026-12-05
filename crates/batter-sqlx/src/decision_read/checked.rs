//! Compile-time-checked decision query decoders and macro support.
//!
//! The declarative macros in [`super::macros`] delegate SQL, parameter, and
//! output verification to the consumer's `sqlx::query*!` macros (using SQLx
//! offline `.sqlx/` metadata or a live database when not offline) inside
//! uncalled witness closures, then build an ordinary [`PgDecisionQuery`] whose
//! parameters are encoded solely through [`crate::PgDecisionBind`].

use super::{
    PgDecisionDecode, PgDecisionQuery,
    bind::{ArgumentsState, CheckedBind, bind_parameter},
    query::{self, decode_scalar},
};
use sqlx::{
    Column, Decode, Postgres, Row, Type,
    postgres::{PgRow, types::Oid},
    query::{Query, QueryScalar},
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
/// [`PgCheckedScalar`]) are rejected at compile time.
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

/// Unchecked low-level macro-expansion support for [`crate::decision_query_execute!`]
/// and [`crate::decision_query_scalar!`].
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
        pub fn bind<W: 'static>(&mut self, mut value: impl CheckedBind<W>) -> ArgWitness<W> {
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

    /// Materialize a previously bound argument's `'static` SQLx check type
    /// inside an uncalled witness closure without borrowing caller inputs.
    /// Two known reference layers select SQLx 0.9.1's exact `MatchBorrow<T, &&T>`
    /// case even while rustc is inferring an integer or float literal.
    #[allow(
        clippy::unreachable,
        reason = "only referenced inside uncalled compile-time witness closures"
    )]
    pub fn phantom<T: 'static>(_: ArgWitness<T>) -> &'static &'static T {
        unreachable!("compile-time type witness must never be called at runtime")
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
}
