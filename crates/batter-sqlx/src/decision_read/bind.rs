//! Sealed built-in PostgreSQL OID parameter bindings for [`super::PgDecisionQuery`].
//!
//! SQLx resolves parameter types lacking a static PostgreSQL OID (such as
//! `#[derive(sqlx::Type)]` enums, composites, domains, or extension wrapper
//! types) by issuing catalog `SELECT` queries by type name before `Parse` or
//! between `Parse` and `Bind`. Sealing [`PgDecisionBind`] to Rust types with
//! fixed built-in PostgreSQL OIDs ensures parameter binding never triggers
//! by-name catalog queries.

mod containers;
mod jsonb;

use super::query::ArgumentsState;
use sqlx::{
    Arguments, Encode, Postgres, Type,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgArguments, PgHasArrayType, PgTypeInfo},
};
use std::{borrow::Cow, sync::Arc};
use uuid::Uuid;

/// PostgreSQL 18 `PQ_LARGE_MESSAGE_LIMIT` (`MaxAllocSize - 1`, i.e.
/// `0x3fff_ffff - 1`), the maximum 4-byte length word accepted by
/// `pq_getmessage` for an incoming `Bind` message.
pub(super) const PQ_LARGE_MESSAGE_LIMIT: usize = 0x3fff_fffe;

/// Worst-case SQLx `Bind` message bytes outside `PgArguments`'s encoded
/// parameter buffer, counted inside the 4-byte length word:
/// - `4`: 4-byte message length word itself
/// - `1`: unnamed portal (`"\0"`)
/// - `18`: longest SQLx named statement (`"sqlx_s_4294967295\0"`)
/// - `2 + 2`: one binary parameter format code (`1_u16`, `1_i16`)
/// - `2`: `u16` parameter count
/// - `2 + 2`: one binary result format code (`1_u16`, `1_i16`)
pub(super) const BIND_FRAME_OVERHEAD: usize =
    4 + 1 + "sqlx_s_4294967295\0".len() + 2 + 2 + 2 + 2 + 2;

/// Maximum cumulative byte length of `PgArgumentBuffer` so the enclosing SQLx
/// `Bind` message never exceeds [`PQ_LARGE_MESSAGE_LIMIT`].
pub(super) const MAX_BIND_PARAMS_BYTES: usize = PQ_LARGE_MESSAGE_LIMIT - BIND_FRAME_OVERHEAD;

pub(super) const BIND_FRAME_LIMIT_ERR: &str =
    "decision bind parameters exceed PostgreSQL Bind message size limit";

pub(super) mod private {
    use sqlx::{error::BoxDynError, postgres::PgArguments};

    pub trait Sealed {
        fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError>
        where
            Self: Sized;
        fn discard_owned(self)
        where
            Self: Sized,
        {
        }
    }

    pub trait NonOptional: Sized {
        fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError>;
        fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError>;
        fn discard_opt(_: Option<Self>) {}
    }

    pub trait ScalarElement: Sized {
        fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError>;
        fn encode_opt_elem_arr(
            s: Option<&[Option<Self>]>,
            args: &mut PgArguments,
        ) -> Result<(), BoxDynError>;
        fn dismantle_slice(_: &mut [Self]) {}
        fn dismantle_opt_slice(_: &mut [Option<Self>]) {}
    }

    pub trait ArrayElement: Sized {
        fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError>;
        fn dismantle_slice(_: &mut [Self]) {}
    }
}

/// A PostgreSQL bind parameter whose SQLx type carries a static built-in OID.
///
/// Implemented for:
/// - booleans and fixed-width numbers: `bool`, `i16`, `i32`, `i64`, `f32`, `f64`;
/// - text: `&str`, `String`, `Box<str>`, `Arc<str>`, `Cow<'_, str>`;
/// - byte strings (`bytea`): `&[u8]`, `Vec<u8>`, `[u8; N]`, `Box<[u8]>`,
///   `Arc<[u8]>`, `Cow<'_, [u8]>`;
/// - identifiers: [`uuid::Uuid`];
/// - JSON (`jsonb`, OID `3802`): [`serde_json::Value`];
/// - shared references (`&T`) and single-level `Option<T>` (`&Option<T>`) of
///   any non-optional bind type above or one-dimensional array below;
/// - one-dimensional PostgreSQL arrays (`&[E]`, `Vec<E>`, `[E; N]`, and shared
///   references to them) where `E` is `bool`, `i16`, `i32`, `i64`, `f32`,
///   `f64`, [`uuid::Uuid`], [`serde_json::Value`], `&serde_json::Value`,
///   `&str`, `String`, `Box<str>`, `Cow<'_, str>`, `&[u8]`, `Vec<u8>`,
///   `[u8; M]`, `Box<[u8]>`, or `Option<...>` of one of those scalar element
///   types.
///
/// For `jsonb` parameters, `None::<serde_json::Value>` encodes SQL `NULL`,
/// whereas [`serde_json::Value::Null`] encodes a non-null JSON `'null'::jsonb`
/// scalar (`IS NOT NULL` in SQL). Convert typed Rust values beforehand with
/// [`serde_json::to_value`]: `sqlx::types::Json` is intentionally not
/// implemented (and `batter-sqlx` keeps `sqlx/json` opt-in so consumers retain
/// default `serde_json` behavior without `raw_value`), preventing `Json(None)`
/// from silently sending `'null'::jsonb`, `Json(&str)` from double-encoding
/// JSON text as a string scalar, and fallible `Serialize` errors from hiding
/// inside infallible parameter binding. Values are written iteratively in
/// PostgreSQL's `jsonb` binary wire format (`OID 3802` / `jsonb[]` `OID 3807`)
/// without dynamic `json` (`OID 114`) header patching; documents nested beyond
/// `127` enclosing arrays or objects (matching `serde_json`'s default recursion
/// budget) or exceeding the remaining PostgreSQL 18 `Bind` message frame budget
/// fail closed as [`super::PgDecisionError::Arguments`] before connection
/// acquisition, without recursive stack traversal or recursive drop of owned
/// inputs. Cast `$n::json` in SQL if a legacy `json` parameter is required, and
/// note that PostgreSQL `jsonb` rejects NUL (`\u0000`) code points on the server.
///
/// User-defined enums, composites, domains, and extension types resolved by
/// schema name are intentionally excluded so decision preparation never sends
/// by-name catalog lookup queries. Cast built-in text, integer, byte, or
/// `jsonb` parameters in SQL instead (for example `$1::app_state`).
///
/// Custom `sqlx::Type` implementations, SQLx wrapper types (`sqlx::types::Text`,
/// `sqlx::types::Json`), raw `serde_json::Map` values, nested `Option<Option<T>>`,
/// and multi-dimensional `Vec<Vec<T>>` are rejected at compile time:
///
/// ```compile_fail,E0277
/// use batter_sqlx::PgDecisionQuery;
///
/// struct CustomState(&'static str);
/// impl sqlx::Type<sqlx::Postgres> for CustomState {
///     fn type_info() -> sqlx::postgres::PgTypeInfo {
///         sqlx::postgres::PgTypeInfo::with_name("custom_state")
///     }
/// }
/// impl sqlx::Encode<'_, sqlx::Postgres> for CustomState {
///     fn encode_by_ref(
///         &self,
///         buf: &mut sqlx::postgres::PgArgumentBuffer,
///     ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
///         buf.extend_from_slice(self.0.as_bytes());
///         Ok(sqlx::encode::IsNull::No)
///     }
/// }
/// let _ = PgDecisionQuery::new("SELECT $1").bind(CustomState("ready"));
/// ```
///
/// ```compile_fail,E0277
/// let _ = batter_sqlx::PgDecisionQuery::new("SELECT $1, $2")
///     .bind(sqlx::types::Text("ready"))
///     .bind(serde_json::Map::new());
/// ```
///
/// ```compile_fail,E0277
/// let _ = batter_sqlx::PgDecisionQuery::new("SELECT $1").bind(Some(None::<i64>));
/// ```
///
/// ```compile_fail,E0277
/// let _ = batter_sqlx::PgDecisionQuery::new("SELECT $1").bind(vec![vec![1_i64]]);
/// ```
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl batter_sqlx::PgDecisionBind for Forged {}
/// ```
pub trait PgDecisionBind: private::Sealed {}

pub(super) fn bind_parameter<T: PgDecisionBind>(state: &mut ArgumentsState, value: T) {
    match state {
        ArgumentsState::Encoded(arguments) if arguments.len() >= usize::from(u16::MAX) => {
            value.discard_owned();
            let limit = "PostgreSQL prepared statements support at most 65535 parameters";
            *state = ArgumentsState::Failed(limit.into());
        }
        ArgumentsState::Encoded(arguments) => {
            if let Err(error) = value.encode_oid_bound(arguments) {
                *state = ArgumentsState::Failed(error);
            }
        }
        ArgumentsState::Failed(_) => value.discard_owned(),
    }
}

#[repr(transparent)]
struct FrameBounded<T>(T);

impl<T: Type<Postgres>> Type<Postgres> for FrameBounded<T> {
    fn type_info() -> PgTypeInfo {
        T::type_info()
    }
    fn compatible(ty: &PgTypeInfo) -> bool {
        T::compatible(ty)
    }
}

impl<'a, T: Encode<'a, Postgres>> Encode<'a, Postgres> for FrameBounded<T> {
    fn encode(self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        if buf.len() > MAX_BIND_PARAMS_BYTES {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        let is_null = self.0.encode(buf)?;
        if buf.len() > MAX_BIND_PARAMS_BYTES {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        Ok(is_null)
    }
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        if buf.len() > MAX_BIND_PARAMS_BYTES {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        let is_null = self.0.encode_by_ref(buf)?;
        if buf.len() > MAX_BIND_PARAMS_BYTES {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        Ok(is_null)
    }
    fn produces(&self) -> Option<PgTypeInfo> {
        self.0.produces()
    }
    fn size_hint(&self) -> usize {
        self.0.size_hint()
    }
}

fn add_oid_bound<'a, T: Encode<'a, Postgres> + Type<Postgres> + 'a>(
    arguments: &mut PgArguments,
    value: T,
) -> Result<(), BoxDynError> {
    if value
        .produces()
        .unwrap_or_else(T::type_info)
        .oid()
        .is_none()
    {
        return Err("decision bind parameter lacks a built-in PostgreSQL OID".into());
    }
    arguments.add(FrameBounded(value))
}

fn add_oid_opt<'a, T: Encode<'a, Postgres> + Type<Postgres> + 'a>(
    arguments: &mut PgArguments,
    value: Option<T>,
) -> Result<(), BoxDynError> {
    if T::type_info().oid().is_none() {
        return Err("decision optional parameter lacks a built-in PostgreSQL OID".into());
    }
    add_oid_bound(arguments, value)
}

fn add_oid_arr<
    'a,
    E: PgHasArrayType + Type<Postgres>,
    T: Encode<'a, Postgres> + Type<Postgres> + 'a,
>(
    arguments: &mut PgArguments,
    value: T,
) -> Result<(), BoxDynError> {
    if E::type_info().oid().is_none() || E::array_type_info().oid().is_none() {
        return Err("decision array parameter lacks a built-in PostgreSQL OID".into());
    }
    add_oid_bound(arguments, value)
}

macro_rules! impl_owned_scalar {
    ($($ty:ty),* $(,)?) => { $(
        impl private::Sealed for $ty {
            fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_bound(args, self) }
        }
        impl PgDecisionBind for $ty {}
        impl private::NonOptional for $ty {
            fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_opt(args, v) }
            fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_opt(args, v) }
        }
        impl private::Sealed for &$ty {
            fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_bound(args, self) }
        }
        impl PgDecisionBind for &$ty {}
        impl private::NonOptional for &$ty {
            fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_opt(args, v) }
            fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_opt(args, v.copied()) }
        }
    )* };
}

macro_rules! impl_owned_element {
    ($($ty:ty),* $(,)?) => { $(
        impl private::ScalarElement for $ty {
            fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_arr::<Self, _>(args, s) }
            fn encode_opt_elem_arr(s: Option<&[Option<Self>]>, args: &mut PgArguments) -> Result<(), BoxDynError> { add_oid_arr::<Self, _>(args, s) }
        }
    )* };
}

macro_rules! impl_borrowed_slice {
    ($slice:ty) => {
        impl private::Sealed for &$slice {
            fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, self)
            }
        }
        impl PgDecisionBind for &$slice {}
        impl private::NonOptional for &$slice {
            fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v)
            }
            fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.copied())
            }
        }
        impl private::Sealed for &&$slice {
            fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, *self)
            }
        }
        impl PgDecisionBind for &&$slice {}
        impl private::NonOptional for &&$slice {
            fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.copied())
            }
            fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.copied().copied())
            }
        }
        impl private::ScalarElement for &$slice {
            fn encode_arr<'r>(
                s: Option<&'r [Self]>,
                args: &mut PgArguments,
            ) -> Result<(), BoxDynError> {
                let s: Option<&'r [&'r $slice]> = s;
                add_oid_arr::<&'r $slice, _>(args, s)
            }
            fn encode_opt_elem_arr<'r>(
                s: Option<&'r [Option<Self>]>,
                args: &mut PgArguments,
            ) -> Result<(), BoxDynError> {
                let s: Option<&'r [Option<&'r $slice>]> = s;
                add_oid_arr::<&'r $slice, _>(args, s)
            }
        }
    };
}

macro_rules! impl_cow {
    ($borrowed:ty) => {
        impl private::Sealed for Cow<'_, $borrowed> {
            fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, self)
            }
        }
        impl PgDecisionBind for Cow<'_, $borrowed> {}
        impl private::NonOptional for Cow<'_, $borrowed> {
            fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v)
            }
            fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.map(Cow::as_ref))
            }
        }
        impl private::Sealed for &Cow<'_, $borrowed> {
            fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, self.as_ref())
            }
        }
        impl PgDecisionBind for &Cow<'_, $borrowed> {}
        impl private::NonOptional for &Cow<'_, $borrowed> {
            fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.map(Cow::as_ref))
            }
            fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.copied().map(Cow::as_ref))
            }
        }
    };
}

impl_owned_scalar!(
    bool,
    i16,
    i32,
    i64,
    f32,
    f64,
    Uuid,
    String,
    Box<str>,
    Arc<str>,
    Vec<u8>,
    Box<[u8]>,
    Arc<[u8]>
);
impl_owned_element!(
    bool,
    i16,
    i32,
    i64,
    f32,
    f64,
    Uuid,
    String,
    Box<str>,
    Vec<u8>,
    Box<[u8]>
);
impl_borrowed_slice!(str);
impl_borrowed_slice!([u8]);
impl_cow!(str);
impl_cow!([u8]);

impl private::ScalarElement for Cow<'_, str> {
    fn encode_arr<'r>(s: Option<&'r [Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        let s: Option<&'r [Cow<'r, str>]> = s;
        add_oid_arr::<Cow<'r, str>, _>(args, s)
    }
    fn encode_opt_elem_arr<'r>(
        s: Option<&'r [Option<Self>]>,
        args: &mut PgArguments,
    ) -> Result<(), BoxDynError> {
        let s: Option<&'r [Option<Cow<'r, str>>]> = s;
        add_oid_arr::<Cow<'r, str>, _>(args, s)
    }
}

impl<const N: usize> private::Sealed for [u8; N] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(args, self)
    }
}
impl<const N: usize> PgDecisionBind for [u8; N] {}
impl<const N: usize> private::NonOptional for [u8; N] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.map(<[u8; N]>::as_slice))
    }
}
impl<const N: usize> private::Sealed for &[u8; N] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(args, self.as_slice())
    }
}
impl<const N: usize> PgDecisionBind for &[u8; N] {}
impl<const N: usize> private::NonOptional for &[u8; N] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.map(<[u8; N]>::as_slice))
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.copied().map(<[u8; N]>::as_slice))
    }
}
impl<const N: usize> private::ScalarElement for [u8; N] {
    fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_arr::<Self, _>(args, s)
    }
    fn encode_opt_elem_arr(
        s: Option<&[Option<Self>]>,
        args: &mut PgArguments,
    ) -> Result<(), BoxDynError> {
        add_oid_arr::<Self, _>(args, s)
    }
}

#[cfg(test)]
mod tests;
