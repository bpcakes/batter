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
    #[derive(Clone, Copy)]
    pub enum ExecuteRows {
        Ignore,
        VoidOnly,
    }

    pub trait Sealed {
        const ROWS: ExecuteRows;
    }
}

/// Sealed bound for unmapped and checked execute-only queries accepted by [`super::PgDecisionRead::execute`].
pub trait PgDecisionExecute: execute_private::Sealed + Send {}

impl execute_private::Sealed for () {
    const ROWS: ExecuteRows = ExecuteRows::Ignore;
}
impl PgDecisionExecute for () {}

/// Execute-only result marker for [`crate::decision_query_execute!`].
/// A returned row with a non-`VOID` column yields [`super::PgDecisionError::Statement`].
/// With zero returned rows, execution reports the command's affected-row count.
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

/// Fetch-only decoder for [`crate::decision_query_scalar!`]. Each row must have exactly one column
/// compatible with `T`, including when the value is SQL `NULL`.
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

#[doc(hidden)]
pub mod macro_support {
    use super::*;

    pub struct ArgWitness<T: 'static>(PhantomData<fn() -> T>);

    impl<T: 'static> Clone for ArgWitness<T> {
        fn clone(&self) -> Self {
            *self
        }
    }

    impl<T: 'static> Copy for ArgWitness<T> {}

    pub struct CheckedArgs {
        arguments: ArgumentsState,
    }

    impl CheckedArgs {
        #[allow(
            clippy::new_without_default,
            reason = "internal macro-expansion helper, not a public API type"
        )]
        pub fn new() -> Self {
            Self {
                arguments: ArgumentsState::new(),
            }
        }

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

    // A later bind expression can await inside a spawned future.
    const _: fn() = || {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<CheckedArgs>();
        assert_send::<ArgWitness<String>>();
        assert_sync::<ArgWitness<String>>();
    };

    // Two reference layers select SQLx's exact MatchBorrow impl for unsuffixed numeric literals.
    #[allow(
        clippy::unreachable,
        reason = "only referenced inside uncalled compile-time witness closures"
    )]
    pub fn phantom<T: 'static>(_: ArgWitness<T>) -> &'static &'static T {
        unreachable!("compile-time type witness must never be called at runtime")
    }

    pub fn execute<'q, A>(
        _witness: impl FnOnce() -> Query<'q, Postgres, A>,
        sql: &'static str,
        args: CheckedArgs,
    ) -> PgDecisionQuery<PgCheckedExecute> {
        PgDecisionQuery::from_checked(sql, args.arguments, PgCheckedExecute(()))
    }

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
