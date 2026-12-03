//! Compile-time-checked decision query decoders and macro support.
//!
//! The declarative macros in [`super::macros`] delegate SQL, parameter, and
//! output verification to the consumer's `sqlx::query*!` macros (using SQLx
//! offline `.sqlx/` metadata or a live database when not offline) inside
//! uncalled witness closures, then build an ordinary [`PgDecisionQuery`] whose
//! parameters are encoded solely through [`PgDecisionBind`].

use super::{
    PgDecisionBind, PgDecisionDecode, PgDecisionQuery,
    bind::{ArgumentsState, bind_parameter},
    query::{self, decode_scalar},
};
use sqlx::{
    Column, Decode, Postgres, Row, Type,
    postgres::PgRow,
    query::{Map, Query, QueryScalar},
};
use std::{fmt, marker::PhantomData};

pub(super) mod execute_private {
    pub trait Sealed {}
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

impl execute_private::Sealed for () {}
impl PgDecisionExecute for () {}

/// Marker attached by [`crate::decision_query_execute!`] for a compile-time
/// verified statement that returns no non-`VOID` columns.
///
/// Accepted by [`super::PgDecisionRead::execute`]. Rejected at compile time by
/// `fetch_one`, `fetch_optional`, `fetch_all`, [`PgDecisionQuery::bind`],
/// [`PgDecisionQuery::map`], and [`PgDecisionQuery::try_map`].
pub struct PgCheckedExecute(());

impl fmt::Debug for PgCheckedExecute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgCheckedExecute")
    }
}

impl execute_private::Sealed for PgCheckedExecute {}
impl PgDecisionExecute for PgCheckedExecute {}

/// Checked single-column scalar decoder attached by
/// [`crate::decision_query_scalar!`].
///
/// Enforces the same runtime single-column arity and `Type::compatible`
/// (including `NULL`) checks as [`super::PgDecisionScalar`], while preventing
/// additional unchecked `.bind(...)` calls and `execute` dispatch at compile
/// time.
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

/// Match a PostgreSQL output column name against a Rust struct field name,
/// allowing SQLx's column override suffixes (`!`, `?`, `: Type`, `!: Type`,
/// `?: Type`) while rejecting arbitrary suffixes.
fn matches_field_column(column_name: &str, field: &str) -> bool {
    let Some(suffix) = column_name.strip_prefix(field) else {
        return false;
    };
    if suffix.is_empty() {
        return true;
    }
    if let Some(after_null) = suffix
        .strip_prefix('!')
        .or_else(|| suffix.strip_prefix('?'))
    {
        let trimmed = after_null.trim_start();
        return trimmed.is_empty() || trimmed.starts_with(':');
    }
    suffix.trim_start().starts_with(':')
}

/// Internal runtime and compile-time witness helpers used by the checked
/// decision query macros. Not part of the semver-covered public API.
#[doc(hidden)]
pub mod macro_support {
    use super::*;

    /// Alias for [`sqlx::postgres::PgRow`] used in macro-generated decoders.
    pub type PgRow = sqlx::postgres::PgRow;

    /// Alias for [`sqlx::Error`] used in macro-generated decoders.
    pub type SqlxError = sqlx::Error;

    /// Internal OID-only parameter accumulator sealed by [`Self::finish`].
    pub struct CheckedBuilder<D> {
        sql: &'static str,
        arguments: ArgumentsState,
        decode: D,
    }

    impl<D> CheckedBuilder<D> {
        /// Encode and append one built-in OID-backed parameter.
        pub fn bind<T: PgDecisionBind>(mut self, mut value: T) -> Self {
            bind_parameter(&mut self.arguments, &mut value);
            self
        }

        /// Seal the checked builder into a [`PgDecisionQuery`].
        pub fn finish(self) -> PgDecisionQuery<D> {
            PgDecisionQuery::from_checked(self.sql, self.arguments, self.decode)
        }
    }

    impl<D> fmt::Debug for CheckedBuilder<D> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("CheckedBuilder")
        }
    }

    /// Zero-sized witness connecting an anonymous `sqlx::query!` record to an
    /// explicit struct literal without implicit `.into()` coercions.
    pub struct RecordWitness<R>(PhantomData<fn() -> R>);

    impl<R> RecordWitness<R> {
        /// Type-check exact field types without running the closure.
        pub fn check_fields<O>(self, _check: impl FnOnce(R) -> O) {}
    }

    /// Preserve an argument's exact Rust type inside an uncalled witness
    /// closure without moving the runtime value.
    #[allow(
        clippy::unreachable,
        reason = "only referenced inside uncalled compile-time witness closures"
    )]
    pub fn phantom<T>(_: &T) -> T {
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

    /// Verify that a SQLx `query!` witness targets PostgreSQL with zero
    /// non-`VOID` output columns and start a checked execute builder.
    pub fn execute<'q, A>(
        _witness: impl FnOnce() -> Query<'q, Postgres, A>,
        sql: &'static str,
    ) -> CheckedBuilder<PgCheckedExecute> {
        CheckedBuilder {
            sql,
            arguments: ArgumentsState::new(),
            decode: PgCheckedExecute(()),
        }
    }

    /// Verify that a SQLx `query_scalar!` witness targets PostgreSQL with one
    /// non-`VOID` output column and start a checked scalar builder for `O`.
    pub fn scalar<'q, O, A>(
        _witness: impl FnOnce() -> QueryScalar<'q, Postgres, O, A>,
        sql: &'static str,
    ) -> CheckedBuilder<PgCheckedScalar<O>>
    where
        O: for<'r> Decode<'r, Postgres> + Type<Postgres> + Send,
    {
        CheckedBuilder {
            sql,
            arguments: ArgumentsState::new(),
            decode: PgCheckedScalar(PhantomData),
        }
    }

    /// Verify that a SQLx `query_as!` witness targets PostgreSQL for `O` and
    /// start a checked multi-column row builder.
    pub fn row<'q, O, F, A>(
        _witness: impl FnOnce() -> Map<'q, Postgres, F, A>,
        sql: &'static str,
        decode: fn(PgRow) -> Result<O, sqlx::Error>,
    ) -> CheckedBuilder<PgCheckedRow<O>>
    where
        F: FnMut(PgRow) -> Result<O, sqlx::Error> + Send,
        O: Send,
    {
        CheckedBuilder {
            sql,
            arguments: ArgumentsState::new(),
            decode: PgCheckedRow { decode },
        }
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

#[cfg(test)]
mod tests {
    use super::matches_field_column;

    #[test]
    fn matches_exact_names_and_valid_sqlx_override_suffixes_only() {
        for accepted in [
            "allowed",
            "allowed!",
            "allowed?",
            "allowed! ",
            "allowed? ",
            "allowed: bool",
            "allowed : bool",
            "allowed!: bool",
            "allowed?: bool",
            "allowed! : bool",
            "allowed? : Option<String>",
            "allowed:crate::Status",
        ] {
            assert!(
                matches_field_column(accepted, "allowed"),
                "expected {accepted:?} to match field 'allowed'"
            );
        }

        for rejected in [
            "allow",
            "allowed_extra",
            "allowed2",
            "allowed ",
            "allowed!extra",
            "allowed?extra",
            "allowed! extra",
            "allowed!!",
            "allowed??",
            "x_allowed",
            "",
        ] {
            assert!(
                !matches_field_column(rejected, "allowed"),
                "expected {rejected:?} NOT to match field 'allowed'"
            );
        }
    }
}
