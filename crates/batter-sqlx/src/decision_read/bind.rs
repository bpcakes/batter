//! Sealed built-in PostgreSQL OID parameter bindings for [`super::PgDecisionQuery`].
//!
//! SQLx resolves parameter types lacking a static PostgreSQL OID (such as
//! `#[derive(sqlx::Type)]` enums, composites, domains, or extension wrapper
//! types) by issuing catalog `SELECT` queries by type name before `Parse` or
//! between `Parse` and `Bind`. Sealing [`PgDecisionBind`] to Rust types with
//! fixed built-in PostgreSQL OIDs ensures parameter binding never triggers
//! by-name catalog queries.

mod containers;
mod frame;
mod jsonb;
mod jsonb_walk;

use frame::WireBudget;
pub(super) use frame::{ArgumentsState, EncodedArguments};
#[cfg(test)]
use frame::{
    BIND_FRAME_LIMIT_ERR, BIND_FRAME_OVERHEAD, MAX_BIND_PARAMS_BYTES, PQ_LARGE_MESSAGE_LIMIT,
};
use sqlx::{Encode, Postgres, Type, error::BoxDynError, postgres::PgHasArrayType};
use std::{borrow::Cow, sync::Arc};
use uuid::Uuid;

pub(super) mod private {
    use super::EncodedArguments;
    use sqlx::error::BoxDynError;

    #[derive(Clone, Copy)]
    pub struct SealToken(());

    impl SealToken {
        pub(super) const fn new() -> Self {
            Self(())
        }
    }

    pub trait Sealed {
        fn encode_oid_bound(&self, arguments: &mut EncodedArguments) -> Result<(), BoxDynError>;
        fn dismantle_owned(&mut self, _token: SealToken) {}
    }

    pub trait NonOptional: Sealed + Sized {
        fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments)
        -> Result<(), BoxDynError>;
    }

    /// Slices accept the exact Rust element. Additional impls cover SQLx's
    /// built-in mappings, which can normalize ownership and omit element nullability.
    pub trait CheckedElement<W> {}
    impl<E: ExactElement<W>, W> CheckedElement<W> for E {}

    /// Preserve the input's Rust type and nullability, erasing borrow lifetimes
    /// only in the compile-time witness.
    pub trait ExactElement<W> {}
    impl<T: 'static + ?Sized> ExactElement<&'static T> for &T {}
    impl<T: 'static + ToOwned + ?Sized> ExactElement<std::borrow::Cow<'static, T>>
        for std::borrow::Cow<'_, T>
    {
    }
    impl<E: ExactElement<W>, W> ExactElement<Option<W>> for Option<E> {}

    // BYTEA and numeric arrays share the slice witness. A single container
    // impl lets SQLx infer whether an integer literal denotes a byte or an
    // array element. PgDecisionBind still selects the actual wire encoder.
    impl ExactElement<u8> for u8 {}

    pub trait ScalarElement: Sized {
        fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError>;
        fn encode_opt_elem_arr(
            s: Option<&[Option<Self>]>,
            args: &mut EncodedArguments,
        ) -> Result<(), BoxDynError>;
        fn dismantle_slice(_: &mut [Self]) {}
        fn dismantle_opt_slice(_: &mut [Option<Self>]) {}
    }

    pub trait ArrayElement: Sized {
        fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError>;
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
/// fail closed before connection acquisition (reported as
/// [`super::PgDecisionError::Arguments`], or
/// [`super::PgDecisionError::Interrupted`] if the read is already cancelled or
/// expired on first poll), without recursive stack traversal or recursive drop
/// of owned inputs. Cast `$n::json` in SQL if a legacy `json` parameter is
/// required, and note that PostgreSQL `jsonb` rejects NUL (`\u0000`) code
/// points on the server.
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
/// let _ = batter_sqlx::PgDecisionQuery::new("SELECT $1")
///     .bind(sqlx::types::Text("ready"));
/// ```
///
/// ```compile_fail,E0277
/// let _ = batter_sqlx::PgDecisionQuery::new("SELECT $1")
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
///
/// ```compile_fail,E0061
/// let mut doc = serde_json::json!({"ok": true});
/// let bound: &mut dyn batter_sqlx::PgDecisionBind = &mut doc;
/// bound.dismantle_owned();
/// ```
pub trait PgDecisionBind: private::Sealed {}

/// SQLx input type for this value's PostgreSQL wire type. A trait parameter
/// lets a described SQL type constrain an unsuffixed numeric input during
/// inference. This relation is private to the adapter.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot bind as the SQLx input type `{W}`",
    label = "incompatible checked decision parameter",
    note = "checked decision query parameters must implement `PgDecisionBind` (built-in PostgreSQL OIDs; pass `serde_json::Value` instead of `sqlx::types::Json`, or cast from built-in OIDs in SQL)"
)]
pub trait CheckedBind<W>: PgDecisionBind {}

pub(super) fn bind_parameter<T: PgDecisionBind>(state: &mut ArgumentsState, value: &mut T) {
    struct DismantleOnDrop<'a, T: private::Sealed>(&'a mut T);
    impl<T: private::Sealed> Drop for DismantleOnDrop<'_, T> {
        fn drop(&mut self) {
            self.0.dismantle_owned(private::SealToken::new());
        }
    }
    let guard = DismantleOnDrop(value);
    match state {
        ArgumentsState::Encoded(arguments) if arguments.len() >= usize::from(u16::MAX) => {
            let limit = "PostgreSQL prepared statements support at most 65535 parameters";
            *state = ArgumentsState::Failed(limit.into());
        }
        ArgumentsState::Encoded(arguments) => {
            if let Err(error) = guard.0.encode_oid_bound(arguments) {
                *state = ArgumentsState::Failed(error);
            }
        }
        ArgumentsState::Failed(_) => {}
    }
}

fn add_oid_bound<'a, T: Encode<'a, Postgres> + Type<Postgres> + WireBudget + 'a>(
    arguments: &mut EncodedArguments,
    value: T,
) -> Result<(), BoxDynError> {
    arguments.add_oid_bound(value)
}

fn add_oid_opt<'a, T: Encode<'a, Postgres> + Type<Postgres> + WireBudget + 'a>(
    arguments: &mut EncodedArguments,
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
    T: Encode<'a, Postgres> + Type<Postgres> + WireBudget + 'a,
>(
    arguments: &mut EncodedArguments,
    value: T,
) -> Result<(), BoxDynError> {
    if E::type_info().oid().is_none() || E::array_type_info().oid().is_none() {
        return Err("decision array parameter lacks a built-in PostgreSQL OID".into());
    }
    add_oid_bound(arguments, value)
}

macro_rules! impl_owned_scalar {
    ($($ty:ty $(=> $wire:ty)?),* $(,)?) => { $(
        impl private::Sealed for $ty {
            fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> { add_oid_bound(args, self) }
        }
        impl PgDecisionBind for $ty {}
        $(impl CheckedBind<$wire> for $ty {})?
        impl private::NonOptional for $ty {
            fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> { add_oid_opt(args, v) }
        }
        impl private::Sealed for &$ty {
            fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> { add_oid_bound(args, *self) }
        }
        impl PgDecisionBind for &$ty {}
        $(impl CheckedBind<$wire> for &$ty {})?
        impl private::NonOptional for &$ty {
            fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> { add_oid_opt(args, v.copied()) }
        }
    )* };
}

macro_rules! impl_owned_element {
    ($($ty:ty $(=> $wire:ty)?),* $(,)?) => { $(
        impl_owned_element!(@default $ty $(=> $wire)?);
        impl private::ExactElement<$ty> for $ty {}
        impl private::ScalarElement for $ty {
            fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError> { add_oid_arr::<Self, _>(args, s) }
            fn encode_opt_elem_arr(s: Option<&[Option<Self>]>, args: &mut EncodedArguments) -> Result<(), BoxDynError> { add_oid_arr::<Self, _>(args, s) }
        }
    )* };
    (@default $ty:ty) => {
        impl private::CheckedElement<$ty> for Option<$ty> {}
    };
    (@default $ty:ty => $wire:ty) => {
        impl private::CheckedElement<$wire> for $ty {}
        impl private::CheckedElement<$wire> for Option<$ty> {}
    };
}

macro_rules! impl_borrowed_slice {
    ($slice:ty, $element:ty) => {
        impl private::Sealed for &$slice {
            fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, *self)
            }
        }
        impl PgDecisionBind for &$slice {}
        impl private::NonOptional for &$slice {
            fn encode_opt_ref(
                v: Option<&Self>,
                args: &mut EncodedArguments,
            ) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.copied())
            }
        }
        impl private::Sealed for &&$slice {
            fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, **self)
            }
        }
        impl PgDecisionBind for &&$slice {}
        impl private::NonOptional for &&$slice {
            fn encode_opt_ref(
                v: Option<&Self>,
                args: &mut EncodedArguments,
            ) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.copied().copied())
            }
        }
        impl private::CheckedElement<$element> for &$slice {}
        impl private::CheckedElement<$element> for Option<&$slice> {}
        impl private::ScalarElement for &$slice {
            fn encode_arr<'r>(
                s: Option<&'r [Self]>,
                args: &mut EncodedArguments,
            ) -> Result<(), BoxDynError> {
                let s: Option<&'r [&'r $slice]> = s;
                add_oid_arr::<&'r $slice, _>(args, s)
            }
            fn encode_opt_elem_arr<'r>(
                s: Option<&'r [Option<Self>]>,
                args: &mut EncodedArguments,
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
            fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, Cow::as_ref(self))
            }
        }
        impl PgDecisionBind for Cow<'_, $borrowed> {}
        impl CheckedBind<&'static $borrowed> for Cow<'_, $borrowed> {}
        impl private::NonOptional for Cow<'_, $borrowed> {
            fn encode_opt_ref(
                v: Option<&Self>,
                args: &mut EncodedArguments,
            ) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.map(Cow::as_ref))
            }
        }
        impl private::Sealed for &Cow<'_, $borrowed> {
            fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
                add_oid_bound(args, Cow::as_ref(*self))
            }
        }
        impl PgDecisionBind for &Cow<'_, $borrowed> {}
        impl CheckedBind<&'static $borrowed> for &Cow<'_, $borrowed> {}
        impl private::NonOptional for &Cow<'_, $borrowed> {
            fn encode_opt_ref(
                v: Option<&Self>,
                args: &mut EncodedArguments,
            ) -> Result<(), BoxDynError> {
                add_oid_opt(args, v.copied().map(Cow::as_ref))
            }
        }
    };
}

impl_owned_scalar!(
    bool => bool, i16 => i16, i32 => i32, i64 => i64, f32 => f32, f64 => f64, Uuid => Uuid,
    String => String, Box<str> => &'static str, Arc<str> => &'static str,
    Vec<u8>, Box<[u8]> => &'static [u8], Arc<[u8]> => &'static [u8],
);
impl_owned_element!(
    bool, i16, i32, i64, f32, f64, Uuid, String, Box<str> => String, Vec<u8>, Box<[u8]> => Vec<u8>,
);
impl CheckedBind<&'static str> for &str {}
impl CheckedBind<&'static str> for &&str {}
impl_borrowed_slice!(str, String);
impl_borrowed_slice!([u8], Vec<u8>);
impl_cow!(str);
impl_cow!([u8]);

impl private::CheckedElement<String> for Cow<'_, str> {}
impl private::CheckedElement<String> for Option<Cow<'_, str>> {}

impl private::ScalarElement for Cow<'_, str> {
    fn encode_arr<'r>(
        s: Option<&'r [Self]>,
        args: &mut EncodedArguments,
    ) -> Result<(), BoxDynError> {
        let s: Option<&'r [Cow<'r, str>]> = s;
        add_oid_arr::<Cow<'r, str>, _>(args, s)
    }
    fn encode_opt_elem_arr<'r>(
        s: Option<&'r [Option<Self>]>,
        args: &mut EncodedArguments,
    ) -> Result<(), BoxDynError> {
        let s: Option<&'r [Option<Cow<'r, str>>]> = s;
        add_oid_arr::<Cow<'r, str>, _>(args, s)
    }
}

impl<const N: usize> private::Sealed for [u8; N] {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        add_oid_bound(args, self.as_slice())
    }
}
impl<const N: usize> PgDecisionBind for [u8; N] {}
impl<const N: usize> private::NonOptional for [u8; N] {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.map(<[u8; N]>::as_slice))
    }
}
impl<const N: usize> private::Sealed for &[u8; N] {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        add_oid_bound(args, self.as_slice())
    }
}
impl<const N: usize> PgDecisionBind for &[u8; N] {}
impl<const N: usize> private::NonOptional for &[u8; N] {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.copied().map(<[u8; N]>::as_slice))
    }
}
impl<const N: usize> private::CheckedElement<Vec<u8>> for [u8; N] {}
impl<const N: usize> private::CheckedElement<Vec<u8>> for Option<[u8; N]> {}
impl<const N: usize> private::ExactElement<[u8; N]> for [u8; N] {}
impl<const N: usize> private::ScalarElement for [u8; N] {
    fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        add_oid_arr::<Self, _>(args, s)
    }
    fn encode_opt_elem_arr(
        s: Option<&[Option<Self>]>,
        args: &mut EncodedArguments,
    ) -> Result<(), BoxDynError> {
        add_oid_arr::<Self, _>(args, s)
    }
}

#[cfg(test)]
mod frame_tests;
#[cfg(test)]
mod tests;
