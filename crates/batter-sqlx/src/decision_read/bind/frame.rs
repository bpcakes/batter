//! PostgreSQL 18 `Bind` message frame ceiling and pre-allocation wire-size
//! preflight for [`super::PgDecisionBind`] parameters.
//!
//! PostgreSQL 18 caps the entire incoming `Bind` message at
//! [`PQ_LARGE_MESSAGE_LIMIT`] (`MaxAllocSize - 1`), not `i32::MAX` per
//! parameter. [`EncodedArguments`] tracks the cumulative encoded byte count at
//! the query level and checks both the 4-byte parameter length prefix and each
//! parameter's wire preflight *before* calling `PgArguments::add`, preventing
//! SQLx from reallocating a near-full `PgArgumentBuffer` on a rejected bind.

use sqlx::{
    Arguments, Encode, Postgres, Type,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgArguments, PgTypeInfo},
};
use std::{borrow::Cow, cell::Cell, sync::Arc};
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

/// Query-level parameter encoding state for [`super::super::PgDecisionQuery`].
pub(crate) enum ArgumentsState {
    Encoded(EncodedArguments),
    Failed(BoxDynError),
}

impl ArgumentsState {
    pub(crate) fn new() -> Self {
        Self::Encoded(EncodedArguments::new())
    }

    #[cfg(test)]
    pub(crate) fn set_max_bytes(&mut self, max_bytes: usize) {
        if let Self::Encoded(arguments) = self {
            arguments.set_max_bytes(max_bytes);
        }
    }

    pub(crate) fn into_result(self) -> Result<PgArguments, sqlx::Error> {
        match self {
            Self::Encoded(arguments) => Ok(arguments.into_arguments()),
            Self::Failed(error) => Err(sqlx::Error::Encode(error)),
        }
    }
}

/// Encoded PostgreSQL parameters paired with their tracked cumulative wire byte
/// length and Bind frame ceiling.
pub struct EncodedArguments {
    arguments: PgArguments,
    encoded_bytes: usize,
    max_bytes: usize,
}

impl EncodedArguments {
    pub(crate) fn new() -> Self {
        Self {
            arguments: PgArguments::default(),
            encoded_bytes: 0,
            max_bytes: MAX_BIND_PARAMS_BYTES,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    #[cfg(test)]
    pub(super) fn encoded_bytes(&self) -> usize {
        self.encoded_bytes
    }

    pub(crate) fn len(&self) -> usize {
        self.arguments.len()
    }

    pub(super) fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub(crate) fn into_arguments(self) -> PgArguments {
        self.arguments
    }

    pub(super) fn add_oid_bound<'a, T: Encode<'a, Postgres> + Type<Postgres> + WireBudget + 'a>(
        &mut self,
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
        // Check the 4-byte parameter length prefix and payload preflight BEFORE
        // calling PgArguments::add so SQLx never appends [0; 4] to a near-full
        // buffer when the next parameter does not fit.
        let remaining = self
            .max_bytes
            .checked_sub(self.encoded_bytes)
            .and_then(|rem| rem.checked_sub(4))
            .ok_or(BIND_FRAME_LIMIT_ERR)?;
        value.check_remaining(remaining)?;
        let end_len = Cell::new(self.encoded_bytes);
        self.arguments.add(RecordedFrame {
            value,
            max_buf_len: self.max_bytes,
            end_len: &end_len,
        })?;
        self.encoded_bytes = end_len.get();
        Ok(())
    }
}

/// Preflight check that a sealed bind value's binary payload fits within the
/// remaining bytes of `PgArgumentBuffer` (excluding the outer 4-byte parameter
/// length word checked by [`EncodedArguments::add_oid_bound`]).
pub(super) trait WireBudget {
    fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError>;
}

/// Exact binary payload byte length of one native PostgreSQL 1D array element
/// (excluding the element's 4-byte length prefix written by `PgBindIter`).
pub(super) trait ElementWireLen {
    fn elem_wire_len(&self) -> usize;
}

pub(super) fn ensure_fits(bytes: usize, remaining: usize) -> Result<(), BoxDynError> {
    if bytes > remaining {
        return Err(BIND_FRAME_LIMIT_ERR.into());
    }
    Ok(())
}

macro_rules! impl_fixed_wire_len {
    ($($ty:ty => $bytes:expr),* $(,)?) => { $(
        impl WireBudget for $ty {
            fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
                ensure_fits($bytes, remaining)
            }
        }
        impl ElementWireLen for $ty {
            fn elem_wire_len(&self) -> usize {
                $bytes
            }
        }
    )* };
}

impl_fixed_wire_len!(
    bool => 1,
    i16 => 2,
    i32 => 4,
    f32 => 4,
    i64 => 8,
    f64 => 8,
    Uuid => 16,
);

macro_rules! impl_len_wire_budget {
    ($($ty:ty),* $(,)?) => { $(
        impl WireBudget for $ty {
            fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
                ensure_fits(self.len(), remaining)
            }
        }
    )* };
}

macro_rules! impl_len_elem_wire {
    ($($ty:ty),* $(,)?) => { $(
        impl ElementWireLen for $ty {
            fn elem_wire_len(&self) -> usize {
                self.len()
            }
        }
    )* };
}

impl_len_wire_budget!(
    str,
    String,
    Box<str>,
    Arc<str>,
    Cow<'_, str>,
    [u8],
    Vec<u8>,
    Box<[u8]>,
    Arc<[u8]>,
    Cow<'_, [u8]>,
);
impl_len_elem_wire!(
    &str,
    String,
    Box<str>,
    Cow<'_, str>,
    &[u8],
    Vec<u8>,
    Box<[u8]>,
);
impl<const N: usize> ElementWireLen for [u8; N] {
    fn elem_wire_len(&self) -> usize {
        N
    }
}

impl<T: ElementWireLen> ElementWireLen for Option<T> {
    fn elem_wire_len(&self) -> usize {
        self.as_ref().map_or(0, ElementWireLen::elem_wire_len)
    }
}

impl<T: WireBudget + ?Sized> WireBudget for &T {
    fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
        (**self).check_remaining(remaining)
    }
}

impl<T: WireBudget> WireBudget for Option<T> {
    fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
        match self {
            None => Ok(()),
            Some(value) => value.check_remaining(remaining),
        }
    }
}

impl<E: ElementWireLen> WireBudget for [E] {
    fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
        // PostgreSQL 1D binary array header (20 bytes) + 4-byte length word per element.
        let min_bytes = self
            .len()
            .checked_mul(4)
            .and_then(|slots| slots.checked_add(20))
            .ok_or(BIND_FRAME_LIMIT_ERR)?;
        ensure_fits(min_bytes, remaining)?;
        let mut total = min_bytes;
        for item in self {
            total = total
                .checked_add(item.elem_wire_len())
                .ok_or(BIND_FRAME_LIMIT_ERR)?;
            ensure_fits(total, remaining)?;
        }
        Ok(())
    }
}

struct RecordedFrame<'m, T> {
    value: T,
    max_buf_len: usize,
    end_len: &'m Cell<usize>,
}

impl<T: Type<Postgres>> Type<Postgres> for RecordedFrame<'_, T> {
    fn type_info() -> PgTypeInfo {
        T::type_info()
    }
    fn compatible(ty: &PgTypeInfo) -> bool {
        T::compatible(ty)
    }
}

impl<'a, T: Encode<'a, Postgres>> Encode<'a, Postgres> for RecordedFrame<'_, T> {
    fn encode(self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        if buf.len() > self.max_buf_len {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        let is_null = self.value.encode(buf)?;
        if buf.len() > self.max_buf_len {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        self.end_len.set(buf.len());
        Ok(is_null)
    }
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        if buf.len() > self.max_buf_len {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        let is_null = self.value.encode_by_ref(buf)?;
        if buf.len() > self.max_buf_len {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        self.end_len.set(buf.len());
        Ok(is_null)
    }
    fn produces(&self) -> Option<PgTypeInfo> {
        self.value.produces()
    }
    fn size_hint(&self) -> usize {
        self.value.size_hint()
    }
}
