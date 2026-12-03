//! Patch-free, stack-safe, frame-bounded PostgreSQL `jsonb` (`OID 3802`) and
//! `jsonb[]` (`OID 3807`) parameter bindings for [`serde_json::Value`].
//!
//! Four upstream hazards are avoided here:
//! 1. `sqlx-postgres` 0.9.0's built-in `Json<T>` encoder registers a
//!    `PgArgumentBuffer::patch_with` closure per value so legacy `json`
//!    (`OID 114`) parameters can overwrite the leading `0x01` `jsonb` version
//!    byte after `Describe`, and `PgArguments::apply_patches` indexes
//!    `&parameters[arg_index]` without bounds checks. Writing PostgreSQL's
//!    `jsonb` binary wire format directly avoids `patch_with` completely.
//! 2. `sqlx`'s `json` feature enables `serde_json/raw_value` across the
//!    consumer's dependency graph, altering how ordinary `serde_json`
//!    deserialization interprets `{"$serde_json::private::RawValue": ...}`
//!    payloads. Declaring the fixed built-in OIDs `3802` and `3807` directly
//!    leaves `sqlx/json` opt-in for consumers.
//! 3. `serde_json::to_writer` and `Value`'s `Drop` traverse nested arrays and
//!    objects recursively. Both serialization and owned-input disposal run
//!    iteratively on reusable heap worklists, and nesting beyond
//!    [`MAX_JSONB_CONTAINER_DEPTH`] (`127`, matching `serde_json`'s default
//!    `128`-level deserializer recursion budget) fails closed.
//! 4. PostgreSQL 18 caps the entire incoming `Bind` message at
//!    [`super::PQ_LARGE_MESSAGE_LIMIT`], while `sqlx-postgres` 0.9.0's
//!    `PgBindIter` writes every element before checking only `i32::MAX` per
//!    argument. [`BoundedBuf`] bounds total `PgArgumentBuffer` growth (counting
//!    prior arguments and `Bind` frame overhead) at
//!    [`super::MAX_BIND_PARAMS_BYTES`] before extending the buffer.

use super::{
    BIND_FRAME_LIMIT_ERR, MAX_BIND_PARAMS_BYTES, PgDecisionBind, add_oid_arr, add_oid_bound,
    add_oid_opt,
    private::{NonOptional, ScalarElement, Sealed},
};
use serde_json::Value;
use sqlx::{
    Encode, Postgres, Type,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgArguments, PgHasArrayType, PgTypeInfo, types::Oid},
};
use std::io::Write;

/// Built-in `pg_type.oid` for `jsonb` (`src/include/catalog/pg_type.dat`).
pub(super) const JSONB_OID: Oid = Oid(3802);

/// Built-in `pg_type.oid` for `jsonb[]` (`_jsonb`, `src/include/catalog/pg_type.dat`).
pub(super) const JSONB_ARRAY_OID: Oid = Oid(3807);

/// Maximum enclosing JSON array/object depth accepted on bind, matching
/// `serde_json::Deserializer`'s default `remaining_depth = 128` limit (`127`
/// nested containers around leaf values).
pub(super) const MAX_JSONB_CONTAINER_DEPTH: usize = 127;

#[derive(Clone, Copy)]
pub(super) struct JsonbValue<'a> {
    pub(super) value: &'a Value,
    pub(super) max_buf_len: usize,
}

impl<'a> JsonbValue<'a> {
    pub(super) const fn new(value: &'a Value) -> Self {
        Self {
            value,
            max_buf_len: MAX_BIND_PARAMS_BYTES,
        }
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

impl Encode<'_, Postgres> for JsonbArray<'_> {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let mut stack = Vec::new();
        encode_jsonb_array_with_stack(self, buf, &mut stack)
    }
}

pub(super) fn encode_jsonb_array_with_stack<'a>(
    array: &JsonbArray<'a>,
    buf: &mut PgArgumentBuffer,
    stack: &mut Vec<Step<'a>>,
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

struct BoundedBuf<'b> {
    buf: &'b mut Vec<u8>,
    max_buf_len: usize,
}

impl<'b> BoundedBuf<'b> {
    fn new(buf: &'b mut Vec<u8>, max_buf_len: usize) -> Self {
        Self { buf, max_buf_len }
    }

    fn reserve(&self, additional: usize) -> Result<(), BoxDynError> {
        let next = self
            .buf
            .len()
            .checked_add(additional)
            .ok_or(BIND_FRAME_LIMIT_ERR)?;
        if next > self.max_buf_len {
            return Err(BIND_FRAME_LIMIT_ERR.into());
        }
        Ok(())
    }

    fn push(&mut self, byte: u8) -> Result<(), BoxDynError> {
        self.reserve(1)?;
        self.buf.push(byte);
        Ok(())
    }

    fn extend(&mut self, bytes: &[u8]) -> Result<(), BoxDynError> {
        self.reserve(bytes.len())?;
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn write_json_str(&mut self, text: &str) -> Result<(), BoxDynError> {
        self.reserve(text.len().saturating_add(2))?;
        serde_json::to_writer(&mut *self, text)?;
        Ok(())
    }

    fn write_json_number(&mut self, number: &serde_json::Number) -> Result<(), BoxDynError> {
        serde_json::to_writer(&mut *self, number)?;
        Ok(())
    }
}

impl Write for BoundedBuf<'_> {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        self.reserve(chunk.len())
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        self.buf.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) enum Step<'a> {
    Value {
        value: &'a Value,
        depth: usize,
    },
    ArrayRest {
        iter: std::slice::Iter<'a, Value>,
        depth: usize,
    },
    ObjectRest {
        iter: serde_json::map::Iter<'a>,
        depth: usize,
    },
}

fn emit_value<'a>(
    out: &mut BoundedBuf<'_>,
    value: &'a Value,
    depth: usize,
    stack: &mut Vec<Step<'a>>,
) -> Result<(), BoxDynError> {
    match value {
        Value::Null => out.extend(b"null"),
        Value::Bool(true) => out.extend(b"true"),
        Value::Bool(false) => out.extend(b"false"),
        Value::Number(number) => out.write_json_number(number),
        Value::String(text) => out.write_json_str(text),
        Value::Array(items) => {
            if depth >= MAX_JSONB_CONTAINER_DEPTH {
                return Err("decision jsonb parameter exceeds maximum nesting depth of 127".into());
            }
            match items.split_first() {
                None => out.extend(b"[]"),
                Some((first, rest)) => {
                    out.push(b'[')?;
                    stack.push(Step::ArrayRest {
                        iter: rest.iter(),
                        depth: depth + 1,
                    });
                    stack.push(Step::Value {
                        value: first,
                        depth: depth + 1,
                    });
                    Ok(())
                }
            }
        }
        Value::Object(entries) => {
            if depth >= MAX_JSONB_CONTAINER_DEPTH {
                return Err("decision jsonb parameter exceeds maximum nesting depth of 127".into());
            }
            let mut iter = entries.iter();
            match iter.next() {
                None => out.extend(b"{}"),
                Some((key, first_val)) => {
                    out.push(b'{')?;
                    out.write_json_str(key)?;
                    out.push(b':')?;
                    stack.push(Step::ObjectRest {
                        iter,
                        depth: depth + 1,
                    });
                    stack.push(Step::Value {
                        value: first_val,
                        depth: depth + 1,
                    });
                    Ok(())
                }
            }
        }
    }
}

fn write_json_bounded<'a>(
    out: &mut BoundedBuf<'_>,
    root: &'a Value,
    stack: &mut Vec<Step<'a>>,
) -> Result<(), BoxDynError> {
    stack.clear();
    emit_value(out, root, 0, stack)?;
    while let Some(step) = stack.pop() {
        match step {
            Step::Value { value, depth } => emit_value(out, value, depth, stack)?,
            Step::ArrayRest { mut iter, depth } => match iter.next() {
                None => out.push(b']')?,
                Some(next_val) => {
                    out.push(b',')?;
                    stack.push(Step::ArrayRest { iter, depth });
                    emit_value(out, next_val, depth, stack)?;
                }
            },
            Step::ObjectRest { mut iter, depth } => match iter.next() {
                None => out.push(b'}')?,
                Some((key, next_val)) => {
                    out.push(b',')?;
                    out.write_json_str(key)?;
                    out.push(b':')?;
                    stack.push(Step::ObjectRest { iter, depth });
                    emit_value(out, next_val, depth, stack)?;
                }
            },
        }
    }
    Ok(())
}

enum OwnedChildren {
    Array(std::vec::IntoIter<Value>),
    Object(serde_json::map::IntoIter),
}

impl OwnedChildren {
    fn next_child(&mut self) -> Option<Value> {
        match self {
            Self::Array(iter) => iter.next(),
            Self::Object(iter) => iter.next().map(|(_, child)| child),
        }
    }
}

fn push_container(value: Value, worklist: &mut Vec<OwnedChildren>) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            worklist.push(OwnedChildren::Array(items.into_iter()));
        }
        Value::Object(map) if !map.is_empty() => {
            worklist.push(OwnedChildren::Object(map.into_iter()));
        }
        Value::Null
        | Value::Bool(_)
        | Value::Number(_)
        | Value::String(_)
        | Value::Array(_)
        | Value::Object(_) => {}
    }
}

/// Drop an owned [`Value`] without recursing on the call stack or copying
/// sibling elements into a second buffer. Owning iterators consume children
/// from each container's existing allocation using `O(depth)` worklist frames.
pub(super) fn drop_value_iteratively(root: Value) {
    let mut worklist = Vec::new();
    drop_value_with_worklist(root, &mut worklist);
}

fn drop_value_with_worklist(root: Value, worklist: &mut Vec<OwnedChildren>) {
    push_container(root, worklist);
    while let Some(top) = worklist.last_mut() {
        match top.next_child() {
            Some(child) => push_container(child, worklist),
            None => {
                let _ = worklist.pop();
            }
        }
    }
}

fn encode_jsonb_slice(
    slice: Option<JsonbSlice<'_>>,
    args: &mut PgArguments,
) -> Result<(), BoxDynError> {
    let array = slice.map(|slice| JsonbArray {
        slice,
        max_buf_len: MAX_BIND_PARAMS_BYTES,
    });
    add_oid_arr::<JsonbValue<'_>, Option<JsonbArray<'_>>>(args, array)
}

impl Sealed for Value {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        let result = add_oid_bound(args, JsonbValue::new(&self));
        drop_value_iteratively(self);
        result
    }
    fn discard_owned(self) {
        drop_value_iteratively(self);
    }
}
impl PgDecisionBind for Value {}
impl NonOptional for Value {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        let result = add_oid_opt(args, v.as_ref().map(JsonbValue::new));
        if let Some(value) = v {
            drop_value_iteratively(value);
        }
        result
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.map(JsonbValue::new))
    }
    fn discard_opt(v: Option<Self>) {
        if let Some(value) = v {
            drop_value_iteratively(value);
        }
    }
}

impl Sealed for &Value {
    fn encode_oid_bound(self, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_bound(args, JsonbValue::new(self))
    }
}
impl PgDecisionBind for &Value {}
impl NonOptional for &Value {
    fn encode_opt(v: Option<Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.map(JsonbValue::new))
    }
    fn encode_opt_ref(v: Option<&Self>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        add_oid_opt(args, v.copied().map(JsonbValue::new))
    }
}

impl ScalarElement for Value {
    fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        encode_jsonb_slice(s.map(JsonbSlice::Owned), args)
    }
    fn encode_opt_elem_arr(
        s: Option<&[Option<Self>]>,
        args: &mut PgArguments,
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

impl ScalarElement for &Value {
    fn encode_arr(s: Option<&[Self]>, args: &mut PgArguments) -> Result<(), BoxDynError> {
        encode_jsonb_slice(s.map(JsonbSlice::Borrowed), args)
    }
    fn encode_opt_elem_arr(
        s: Option<&[Option<Self>]>,
        args: &mut PgArguments,
    ) -> Result<(), BoxDynError> {
        encode_jsonb_slice(s.map(JsonbSlice::BorrowedOpt), args)
    }
}
