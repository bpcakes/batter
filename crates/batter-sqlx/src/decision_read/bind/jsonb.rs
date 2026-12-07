//! Patch-free, stack-safe, frame-bounded PostgreSQL `jsonb` (`OID 3802`) and
//! `jsonb[]` (`OID 3807`) parameter bindings for [`serde_json::Value`].
//!
//! Avoids four upstream hazards:
//! 1. `sqlx-postgres` 0.9.1's `Json<T>` registers `patch_with` callbacks whose
//!    `apply_patches` indexes `&parameters[arg_index]` unchecked; writing binary
//!    version-1 `jsonb` directly avoids `patch_with`.
//! 2. `sqlx/json` enables `serde_json/raw_value` globally; declaring OIDs
//!    `3802`/`3807` directly leaves `sqlx/json` opt-in for consumers.
//! 3. `serde_json::to_writer` and `Value::drop` recurse; both run iteratively
//!    on reusable worklists with a
//!    [`super::jsonb_walk::MAX_JSONB_CONTAINER_DEPTH`] (`127`) cap.
//! 4. PostgreSQL 18 caps the entire `Bind` frame at
//!    [`super::frame::PQ_LARGE_MESSAGE_LIMIT`]; [`BoundedCounter`] preflights
//!    exact payload length and container depth before `PgArguments::add` runs,
//!    and [`BoundedBuf`] enforces the same ceiling while writing.

pub(super) use super::jsonb_walk::drop_value_iteratively;
#[cfg(test)]
pub(super) use super::jsonb_walk::{MAX_JSONB_CONTAINER_DEPTH, Step};
use super::{
    CheckedBind, EncodedArguments, PgDecisionBind, add_oid_arr, add_oid_bound, add_oid_opt,
    frame::{BIND_FRAME_LIMIT_ERR, WireBudget, ensure_fits},
    jsonb_walk::{
        BoundedBuf, BoundedCounter, JsonSink, drop_value_with_worklist, write_json_bounded,
    },
    private::{NonOptional, ScalarElement, SealToken, Sealed},
};
use serde_json::Value;
use sqlx::{
    Encode, Postgres, Type,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgHasArrayType, PgTypeInfo, types::Oid},
};

/// Built-in `pg_type.oid` for `jsonb` (`src/include/catalog/pg_type.dat`).
pub(super) const JSONB_OID: Oid = Oid(3802);

/// Built-in `pg_type.oid` for `jsonb[]` (`_jsonb`, `src/include/catalog/pg_type.dat`).
pub(super) const JSONB_ARRAY_OID: Oid = Oid(3807);

#[derive(Clone, Copy)]
pub(super) struct JsonbValue<'a> {
    pub(super) value: &'a Value,
    pub(super) max_buf_len: usize,
}

impl<'a> JsonbValue<'a> {
    pub(super) const fn new(value: &'a Value, max_buf_len: usize) -> Self {
        Self { value, max_buf_len }
    }
}

impl Type<Postgres> for JsonbValue<'_> {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(JSONB_OID)
    }
    fn compatible(ty: &PgTypeInfo) -> bool {
        ty.oid() == Some(JSONB_OID)
    }
}

impl PgHasArrayType for JsonbValue<'_> {
    fn array_type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(JSONB_ARRAY_OID)
    }
    fn array_compatible(ty: &PgTypeInfo) -> bool {
        ty.oid() == Some(JSONB_ARRAY_OID)
    }
}

impl WireBudget for JsonbValue<'_> {
    fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
        let mut counter = BoundedCounter::new(remaining);
        counter.push(1)?; // PostgreSQL binary jsonb version 1 prefix.
        let mut stack = Vec::new();
        write_json_bounded(&mut counter, self.value, &mut stack)
    }
}

impl Encode<'_, Postgres> for JsonbValue<'_> {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let mut out = BoundedBuf::new(buf, self.max_buf_len);
        // PostgreSQL binary jsonb format version 1, followed by UTF-8 JSON text.
        out.push(1)?;
        let mut stack = Vec::new();
        write_json_bounded(&mut out, self.value, &mut stack)?;
        Ok(IsNull::No)
    }
}

#[derive(Clone, Copy)]
pub(super) enum JsonbSlice<'a> {
    Owned(&'a [Value]),
    OwnedOpt(&'a [Option<Value>]),
    Borrowed(&'a [&'a Value]),
    BorrowedOpt(&'a [Option<&'a Value>]),
}

impl<'a> JsonbSlice<'a> {
    fn len(self) -> usize {
        match self {
            Self::Owned(s) => s.len(),
            Self::OwnedOpt(s) => s.len(),
            Self::Borrowed(s) => s.len(),
            Self::BorrowedOpt(s) => s.len(),
        }
    }

    fn get(self, index: usize) -> Option<&'a Value> {
        match self {
            Self::Owned(s) => Some(&s[index]),
            Self::OwnedOpt(s) => s[index].as_ref(),
            Self::Borrowed(s) => Some(s[index]),
            Self::BorrowedOpt(s) => s[index],
        }
    }
}

pub(super) struct JsonbArray<'a> {
    pub(super) slice: JsonbSlice<'a>,
    pub(super) max_buf_len: usize,
}

impl Type<Postgres> for JsonbArray<'_> {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(JSONB_ARRAY_OID)
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        ty.oid() == Some(JSONB_ARRAY_OID)
    }
}

impl WireBudget for JsonbArray<'_> {
    fn check_remaining(&self, remaining: usize) -> Result<(), BoxDynError> {
        let len = self.slice.len();
        let min_wire = len
            .checked_mul(4)
            .and_then(|slots| slots.checked_add(20))
            .ok_or(BIND_FRAME_LIMIT_ERR)?;
        ensure_fits(min_wire, remaining)?;
        let mut counter = BoundedCounter::new(remaining);
        counter.count(min_wire)?; // 20-byte 1D array header + all 4-byte element length words.
        let mut stack = Vec::new();
        for index in 0..len {
            if let Some(value) = self.slice.get(index) {
                let start = counter.written();
                counter.push(1)?;
                write_json_bounded(&mut counter, value, &mut stack)?;
                i32::try_from(counter.written() - start).map_err(|_| BIND_FRAME_LIMIT_ERR)?;
            }
        }
        Ok(())
    }
}

impl Encode<'_, Postgres> for JsonbArray<'_> {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let mut stack = Vec::new();
        encode_jsonb_array_with_stack(self, buf, &mut stack)
    }
}

pub(super) fn encode_jsonb_array_with_stack<'a>(
    array: &JsonbArray<'a>,
    buf: &mut PgArgumentBuffer,
    stack: &mut Vec<super::jsonb_walk::Step<'a>>,
) -> Result<IsNull, BoxDynError> {
    let len = array.slice.len();
    let count = i32::try_from(len)
        .map_err(|_| format!("encoded array length is too large for Postgres: {len}"))?;
    let mut out = BoundedBuf::new(buf, array.max_buf_len);
    let min_wire = len
        .checked_mul(4)
        .and_then(|slots| slots.checked_add(20))
        .ok_or(BIND_FRAME_LIMIT_ERR)?;
    out.reserve(min_wire)?;

    // PostgreSQL 1D binary array header: ndim=1, flags=0, elem_oid, len, lbound=1.
    out.extend(&1_i32.to_be_bytes())?;
    out.extend(&0_i32.to_be_bytes())?;
    out.extend(&JSONB_OID.0.to_be_bytes())?;
    out.extend(&count.to_be_bytes())?;
    out.extend(&1_i32.to_be_bytes())?;

    for index in 0..len {
        match array.slice.get(index) {
            None => out.extend(&(-1_i32).to_be_bytes())?,
            Some(value) => {
                let len_pos = out.buf.len();
                out.extend(&[0, 0, 0, 0, 1])?;
                let payload_start = len_pos + 4;
                write_json_bounded(&mut out, value, stack)?;
                let elem_len = i32::try_from(out.buf.len() - payload_start)
                    .map_err(|_| BIND_FRAME_LIMIT_ERR)?;
                out.buf[len_pos..len_pos + 4].copy_from_slice(&elem_len.to_be_bytes());
            }
        }
    }
    Ok(IsNull::No)
}

fn encode_jsonb_slice(
    slice: Option<JsonbSlice<'_>>,
    args: &mut EncodedArguments,
) -> Result<(), BoxDynError> {
    let max_buf_len = args.max_bytes();
    let array = slice.map(|slice| JsonbArray { slice, max_buf_len });
    add_oid_arr::<JsonbValue<'_>, Option<JsonbArray<'_>>>(args, array)
}

impl Sealed for Value {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        add_oid_bound(args, JsonbValue::new(self, args.max_bytes()))
    }
    fn dismantle_owned(&mut self, _token: SealToken) {
        drop_value_iteratively(std::mem::take(self));
    }
}
impl PgDecisionBind for Value {}
impl CheckedBind<Value> for Value {}
impl NonOptional for Value {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        let max_bytes = args.max_bytes();
        add_oid_opt(args, v.map(|v| JsonbValue::new(v, max_bytes)))
    }
}

impl Sealed for &Value {
    fn encode_oid_bound(&self, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        add_oid_bound(args, JsonbValue::new(self, args.max_bytes()))
    }
}
impl PgDecisionBind for &Value {}
impl CheckedBind<Value> for &Value {}
impl NonOptional for &Value {
    fn encode_opt_ref(v: Option<&Self>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        let max_bytes = args.max_bytes();
        add_oid_opt(args, v.copied().map(|v| JsonbValue::new(v, max_bytes)))
    }
}

impl super::private::CheckedElement<Value> for Option<Value> {}
impl super::private::ExactElement<Value> for Value {}
impl ScalarElement for Value {
    fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        encode_jsonb_slice(s.map(JsonbSlice::Owned), args)
    }
    fn encode_opt_elem_arr(
        s: Option<&[Option<Self>]>,
        args: &mut EncodedArguments,
    ) -> Result<(), BoxDynError> {
        encode_jsonb_slice(s.map(JsonbSlice::OwnedOpt), args)
    }
    fn dismantle_slice(items: &mut [Self]) {
        let mut worklist = Vec::new();
        for slot in items {
            drop_value_with_worklist(std::mem::take(slot), &mut worklist);
        }
    }
    fn dismantle_opt_slice(items: &mut [Option<Self>]) {
        let mut worklist = Vec::new();
        for slot in items {
            if let Some(value) = slot.take() {
                drop_value_with_worklist(value, &mut worklist);
            }
        }
    }
}

impl super::private::CheckedElement<Value> for &Value {}
impl super::private::CheckedElement<Value> for Option<&Value> {}
impl ScalarElement for &Value {
    fn encode_arr(s: Option<&[Self]>, args: &mut EncodedArguments) -> Result<(), BoxDynError> {
        encode_jsonb_slice(s.map(JsonbSlice::Borrowed), args)
    }
    fn encode_opt_elem_arr(
        s: Option<&[Option<Self>]>,
        args: &mut EncodedArguments,
    ) -> Result<(), BoxDynError> {
        encode_jsonb_slice(s.map(JsonbSlice::BorrowedOpt), args)
    }
}
