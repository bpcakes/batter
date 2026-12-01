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

    pub trait ArrayElement {}
}

/// A PostgreSQL bind parameter whose SQLx type carries a static built-in OID.
///
/// Implemented for:
/// - booleans and fixed-width numbers: `bool`, `i16`, `i32`, `i64`, `f32`, `f64`;
/// - text: `&str`, `String`, `Box<str>`, `Arc<str>`, `Cow<'_, str>`;
/// - byte strings (`bytea`): `&[u8]`, `Vec<u8>`, `[u8; N]`, `Box<[u8]>`,
///   `Arc<[u8]>`, `Cow<'_, [u8]>`;
/// - identifiers: [`uuid::Uuid`];
/// - nullable `Option<T>`, shared references `&T`, and one-dimensional
///   PostgreSQL arrays (`&[T]`, `Vec<T>`, `[T; N]`) of the types above.
///
/// User-defined enums, composites, domains, and extension types resolved by
/// schema name are intentionally excluded so decision preparation never sends
/// by-name catalog lookup queries. Cast built-in text, integer, or byte
/// parameters in SQL instead (for example `$1::app_state`).
///
/// Custom `sqlx::Type` implementations are rejected at compile time:
///
/// ```compile_fail,E0277
/// use batter_sqlx::PgDecisionQuery;
///
/// struct CustomState(&'static str);
///
/// impl sqlx::Type<sqlx::Postgres> for CustomState {
///     fn type_info() -> sqlx::postgres::PgTypeInfo {
///         sqlx::postgres::PgTypeInfo::with_name("custom_state")
///     }
/// }
///
/// impl sqlx::Encode<'_, sqlx::Postgres> for CustomState {
///     fn encode_by_ref(
///         &self,
///         buf: &mut sqlx::postgres::PgArgumentBuffer,
///     ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
///         buf.extend_from_slice(self.0.as_bytes());
///         Ok(sqlx::encode::IsNull::No)
///     }
/// }
///
/// let _ = PgDecisionQuery::new("SELECT $1").bind(CustomState("ready"));
/// ```
///
/// The trait is sealed against external implementations:
///
/// ```compile_fail,E0277
/// struct Forged;
/// impl batter_sqlx::PgDecisionBind<'_> for Forged {}
/// ```
pub trait PgDecisionBind<'a>: private::Sealed {}

fn add_oid_bound<'a, T>(arguments: &mut PgArguments, value: T) -> Result<(), BoxDynError>
where
    T: Encode<'a, Postgres> + Type<Postgres>,
{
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

fn add_oid_array<'a, E, T>(arguments: &mut PgArguments, value: T) -> Result<(), BoxDynError>
where
    E: PgHasArrayType + Type<Postgres>,
    T: Encode<'a, Postgres> + Type<Postgres>,
{
    if E::type_info().oid().is_none() || E::array_type_info().oid().is_none() {
        return Err("decision array parameter lacks a built-in PostgreSQL OID".into());
    }
    add_oid_bound(arguments, value)
}

macro_rules! impl_scalar_and_element {
    ($($ty:ty),* $(,)?) => {
        $(
            impl private::Sealed for $ty {
                fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
                    add_oid_bound(arguments, self)
                }
            }
            impl PgDecisionBind<'_> for $ty {}

            impl private::Sealed for &$ty {
                fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
                    add_oid_bound(arguments, self)
                }
            }
            impl<'a> PgDecisionBind<'a> for &'a $ty {}

            impl private::ArrayElement for $ty {}
        )*
    };
}

impl_scalar_and_element!(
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

impl private::Sealed for &str {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self)
    }
}
impl<'a> PgDecisionBind<'a> for &'a str {}
impl private::ArrayElement for &str {}

impl private::Sealed for Cow<'_, str> {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self)
    }
}
impl<'a> PgDecisionBind<'a> for Cow<'a, str> {}
impl private::Sealed for &Cow<'_, str> {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self.as_ref())
    }
}
impl<'a> PgDecisionBind<'a> for &'a Cow<'a, str> {}
impl private::ArrayElement for Cow<'_, str> {}

impl private::Sealed for &[u8] {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self)
    }
}
impl<'a> PgDecisionBind<'a> for &'a [u8] {}
impl private::ArrayElement for &[u8] {}

impl private::Sealed for Cow<'_, [u8]> {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self)
    }
}
impl<'a> PgDecisionBind<'a> for Cow<'a, [u8]> {}
impl private::Sealed for &Cow<'_, [u8]> {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self.as_ref())
    }
}
impl<'a> PgDecisionBind<'a> for &'a Cow<'a, [u8]> {}

impl<const N: usize> private::Sealed for [u8; N] {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self)
    }
}
impl<const N: usize> PgDecisionBind<'_> for [u8; N] {}
impl<const N: usize> private::Sealed for &[u8; N] {
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(arguments, self.as_slice())
    }
}
impl<'a, const N: usize> PgDecisionBind<'a> for &'a [u8; N] {}
impl<const N: usize> private::ArrayElement for [u8; N] {}

impl<E: private::ArrayElement> private::ArrayElement for Option<E> {}

impl<'a, T> private::Sealed for Option<T>
where
    T: PgDecisionBind<'a> + Encode<'a, Postgres> + Type<Postgres> + 'a,
{
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        if T::type_info().oid().is_none() {
            return Err("decision optional parameter lacks a built-in PostgreSQL OID".into());
        }
        add_oid_bound(arguments, self)
    }
}
impl<'a, T> PgDecisionBind<'a> for Option<T> where
    T: PgDecisionBind<'a> + Encode<'a, Postgres> + Type<Postgres> + 'a
{
}

impl<'a, T> private::Sealed for &'a Option<T>
where
    &'a T: PgDecisionBind<'a>,
    T: Encode<'a, Postgres> + Type<Postgres>,
    for<'r> &'r T: Encode<'r, Postgres>,
{
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        if T::type_info().oid().is_none() {
            return Err("decision optional parameter lacks a built-in PostgreSQL OID".into());
        }
        add_oid_bound(arguments, self.as_ref())
    }
}
impl<'a, T> PgDecisionBind<'a> for &'a Option<T>
where
    &'a T: PgDecisionBind<'a>,
    T: Encode<'a, Postgres> + Type<Postgres>,
    for<'r> &'r T: Encode<'r, Postgres>,
{
}

impl<'a, E> private::Sealed for &'a [E]
where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>,
{
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_array::<E, _>(arguments, self)
    }
}
impl<'a, E> PgDecisionBind<'a> for &'a [E] where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>
{
}

impl<'a, E> private::Sealed for Vec<E>
where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>,
    for<'s> &'s [E]: Encode<'a, Postgres>,
{
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_array::<E, _>(arguments, self)
    }
}
impl<'a, E> PgDecisionBind<'a> for Vec<E>
where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>,
    for<'s> &'s [E]: Encode<'a, Postgres>,
{
}

impl<'a, E> private::Sealed for &'a Vec<E>
where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>,
{
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_array::<E, _>(arguments, self.as_slice())
    }
}
impl<'a, E> PgDecisionBind<'a> for &'a Vec<E> where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>
{
}

impl<'a, E, const N: usize> private::Sealed for [E; N]
where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>,
    for<'s> &'s [E]: Encode<'a, Postgres>,
{
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_array::<E, _>(arguments, self)
    }
}
impl<'a, E, const N: usize> PgDecisionBind<'a> for [E; N]
where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>,
    for<'s> &'s [E]: Encode<'a, Postgres>,
{
}

impl<'a, E, const N: usize> private::Sealed for &'a [E; N]
where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>,
{
    fn encode_oid_bound(self, arguments: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_array::<E, _>(arguments, self.as_slice())
    }
}
impl<'a, E, const N: usize> PgDecisionBind<'a> for &'a [E; N] where
    E: private::ArrayElement + PgHasArrayType + Type<Postgres> + Encode<'a, Postgres>
{
}

#[cfg(test)]
mod tests {
    use super::private::Sealed;
    use super::*;

    fn assert_oid<T: Type<Postgres> + PgHasArrayType>() {
        assert!(
            T::type_info().oid().is_some(),
            "{} must have a static PostgreSQL OID",
            std::any::type_name::<T>()
        );
        assert!(
            T::array_type_info().oid().is_some(),
            "{}[] must have a static PostgreSQL OID",
            std::any::type_name::<T>()
        );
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
        assert_oid::<Cow<'_, str>>();
        assert_oid::<&[u8]>();
        assert_oid::<Vec<u8>>();
        assert_oid::<[u8; 4]>();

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
        assert_eq!(args.len(), 17, "all 17 OID-backed arguments encoded");
    }
}
