//! Sealed built-in PostgreSQL OID parameter bindings for [`super::PgDecisionQuery`].
//!
//! SQLx resolves parameter types lacking a static PostgreSQL OID (such as
//! `#[derive(sqlx::Type)]` enums, composites, domains, or extension wrapper
//! types) by issuing catalog `SELECT` queries by type name before `Parse` or
//! between `Parse` and `Bind`. Sealing [`PgDecisionBind`] to Rust types with
//! fixed built-in PostgreSQL OIDs ensures parameter binding never triggers
//! by-name catalog queries.

use sqlx::{
    Arguments, Encode, Postgres, Type,
    error::BoxDynError,
    postgres::{PgArguments, PgHasArrayType},
};
use std::{borrow::Cow, sync::Arc};
use uuid::Uuid;

pub(super) mod private {
    use sqlx::{error::BoxDynError, postgres::PgArguments};

    pub trait Sealed {
        fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError>;
    }

    pub trait NonOptional: Sized {
        fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError>;
        fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError>;
    }

    pub trait ScalarElement: Sized {
        fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError>;
        fn encode_opt_elem_arr(
            s: Option<&[Option<Self>]>,
            args: &mut PgArguments,
        ) -> Result<(), BoxDynError>;
    }

    pub trait ArrayElement: Sized {
        fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError>;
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
/// - shared references (`&T`) and single-level `Option<T>` (`&Option<T>`) of
///   any non-optional bind type above or one-dimensional array below;
/// - one-dimensional PostgreSQL arrays (`&[E]`, `Vec<E>`, `[E; N]`, and shared
///   references to them) where `E` is `bool`, `i16`, `i32`, `i64`, `f32`,
///   `f64`, [`uuid::Uuid`], `&str`, `String`, `Box<str>`, `Cow<'_, str>`,
///   `&[u8]`, `Vec<u8>`, `[u8; M]`, `Box<[u8]>`, or `Option<...>` of one of
///   those scalar element types.
///
/// User-defined enums, composites, domains, and extension types resolved by
/// schema name are intentionally excluded so decision preparation never sends
/// by-name catalog lookup queries. Cast built-in text, integer, or byte
/// parameters in SQL instead (for example `$1::app_state`).
///
/// Custom `sqlx::Type` implementations, nested `Option<Option<T>>`, and
/// multi-dimensional `Vec<Vec<T>>` are rejected at compile time:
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
    arguments.add(value)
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

impl<S: private::ScalarElement> private::ArrayElement for S {
    fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        S::encode_arr(s, args)
    }
}
impl<S: private::ScalarElement> private::ArrayElement for Option<S> {
    fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        S::encode_opt_elem_arr(s, args)
    }
}

impl<T: private::NonOptional> private::Sealed for Option<T> {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        T::encode_opt(self, args)
    }
}
impl<T: private::NonOptional> PgDecisionBind for Option<T> {}
impl<T: private::NonOptional> private::Sealed for &Option<T> {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        T::encode_opt_ref(self.as_ref(), args)
    }
}
impl<T: private::NonOptional> PgDecisionBind for &Option<T> {}

impl<E: private::ArrayElement> private::Sealed for &[E] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self), args)
    }
}
impl<E: private::ArrayElement> PgDecisionBind for &[E] {}
impl<E: private::ArrayElement> private::NonOptional for &[E] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v, args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied(), args)
    }
}
impl<E: private::ArrayElement> private::Sealed for &&[E] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self), args)
    }
}
impl<E: private::ArrayElement> PgDecisionBind for &&[E] {}
impl<E: private::ArrayElement> private::NonOptional for &&[E] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied(), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().copied(), args)
    }
}

impl<E: private::ArrayElement> private::Sealed for Vec<E> {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: private::ArrayElement> PgDecisionBind for Vec<E> {}
impl<E: private::ArrayElement> private::NonOptional for Vec<E> {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.as_deref(), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(Vec::as_slice), args)
    }
}
impl<E: private::ArrayElement> private::Sealed for &Vec<E> {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: private::ArrayElement> PgDecisionBind for &Vec<E> {}
impl<E: private::ArrayElement> private::NonOptional for &Vec<E> {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(Vec::as_slice), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().map(Vec::as_slice), args)
    }
}

impl<E: private::ArrayElement, const N: usize> private::Sealed for [E; N] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: private::ArrayElement, const N: usize> PgDecisionBind for [E; N] {}
impl<E: private::ArrayElement, const N: usize> private::NonOptional for [E; N] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.as_ref().map(<[E; N]>::as_slice), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(<[E; N]>::as_slice), args)
    }
}
impl<E: private::ArrayElement, const N: usize> private::Sealed for &[E; N] {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(Some(self.as_slice()), args)
    }
}
impl<E: private::ArrayElement, const N: usize> PgDecisionBind for &[E; N] {}
impl<E: private::ArrayElement, const N: usize> private::NonOptional for &[E; N] {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.map(<[E; N]>::as_slice), args)
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        E::encode_arr(v.copied().map(<[E; N]>::as_slice), args)
    }
}

#[cfg(test)]
mod tests {
    use super::private::Sealed;
    use super::*;
    use crate::PgDecisionQuery;

    fn assert_oid<T: Type<Postgres> + PgHasArrayType>() {
        assert!(T::type_info().oid().is_some());
        assert!(T::array_type_info().oid().is_some());
    }

    fn bind_non_static<'outer: 'inner, 'inner>(
        query: PgDecisionQuery,
        opt_str: &'inner Option<&'outer str>,
        opt_cow: &'inner Option<Cow<'outer, str>>,
        vec_str: &'inner Vec<&'outer str>,
        slice_opt_bytes: &'inner [Option<&'outer [u8]>],
        opt_vec_str: &'inner Option<Vec<&'outer str>>,
    ) -> PgDecisionQuery {
        query
            .bind(opt_str)
            .bind(opt_cow)
            .bind(vec_str)
            .bind(slice_opt_bytes)
            .bind(opt_vec_str)
    }

    #[test]
    fn every_sealed_bind_family_carries_a_static_oid_and_encodes() {
        assert_oid::<bool>();
        assert_oid::<i16>();
        assert_oid::<i32>();
        assert_oid::<i64>();
        assert_oid::<f32>();
        assert_oid::<f64>();
        assert_oid::<Uuid>();
        assert_oid::<&str>();
        assert_oid::<String>();
        assert_oid::<Box<str>>();
        assert_oid::<Cow<'_, str>>();
        assert_oid::<&[u8]>();
        assert_oid::<Vec<u8>>();
        assert_oid::<Box<[u8]>>();
        assert_oid::<[u8; 4]>();
        assert!(
            <Cow<'_, [u8]> as Type<Postgres>>::type_info()
                .oid()
                .is_some()
        );
        assert!(<Arc<str> as Type<Postgres>>::type_info().oid().is_some());
        assert!(<Arc<[u8]> as Type<Postgres>>::type_info().oid().is_some());

        let mut args = PgArguments::default();
        true.encode_oid_bound(&mut args).expect("bool");
        7_i16.encode_oid_bound(&mut args).expect("i16");
        8_i32.encode_oid_bound(&mut args).expect("i32");
        9_i64.encode_oid_bound(&mut args).expect("i64");
        1.5_f32.encode_oid_bound(&mut args).expect("f32");
        2.5_f64.encode_oid_bound(&mut args).expect("f64");
        Uuid::nil().encode_oid_bound(&mut args).expect("uuid");
        "pending".encode_oid_bound(&mut args).expect("&str");
        String::from("ready")
            .encode_oid_bound(&mut args)
            .expect("String");
        (&b"bytes"[..]).encode_oid_bound(&mut args).expect("&[u8]");
        vec![1_u8, 2].encode_oid_bound(&mut args).expect("Vec<u8>");
        [3_u8, 4].encode_oid_bound(&mut args).expect("[u8; 2]");
        Some(42_i64)
            .encode_oid_bound(&mut args)
            .expect("Option<i64>");
        None::<Uuid>
            .encode_oid_bound(&mut args)
            .expect("None::<Uuid>");
        vec![1_i64, 2]
            .encode_oid_bound(&mut args)
            .expect("Vec<i64>");
        (&[Uuid::nil()][..])
            .encode_oid_bound(&mut args)
            .expect("&[Uuid]");
        vec![Some("a"), None]
            .encode_oid_bound(&mut args)
            .expect("Vec<Option<&str>>");
        assert_eq!(args.len(), 17);
    }

    fn bind_double_refs(
        query: PgDecisionQuery,
        str_ref: &&str,
        bytes_ref: &&[u8],
        slice_ref: &&[&str],
    ) -> PgDecisionQuery {
        query.bind(str_ref).bind(bytes_ref).bind(slice_ref)
    }

    #[test]
    fn non_static_borrowed_options_cows_and_arrays_encode_cleanly() {
        let owned = String::from("ephemeral");
        let opt_str = Some(owned.as_str());
        let opt_cow = Some(Cow::Borrowed(owned.as_str()));
        let vec_str = vec![owned.as_str()];
        let slice_opt_bytes = [Some(owned.as_bytes()), None];
        let opt_vec_str = Some(vec![owned.as_str()]);
        let str_ref = owned.as_str();
        let bytes_ref = owned.as_bytes();
        let slice_ref: &[&str] = vec_str.as_slice();

        let query = bind_non_static(
            PgDecisionQuery::new("SELECT 1"),
            &opt_str,
            &opt_cow,
            &vec_str,
            &slice_opt_bytes,
            &opt_vec_str,
        );
        let query =
            bind_double_refs(query, &str_ref, &bytes_ref, &slice_ref).bind(opt_str.as_ref());
        let (_, encoded, ()) = query.into_parts();
        assert_eq!(encoded.expect("all non-static borrows encoded").len(), 9);
    }
}
