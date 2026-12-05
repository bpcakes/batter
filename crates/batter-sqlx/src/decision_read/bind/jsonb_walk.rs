//! Stack-safe iterative JSON text counting, bounded encoding, and non-recursive
//! owned [`serde_json::Value`] disposal for [`super::jsonb`].

use super::frame::BIND_FRAME_LIMIT_ERR;
use serde_json::Value;
use sqlx::error::BoxDynError;
use std::io::Write;

/// Maximum enclosing JSON array/object depth accepted on bind, matching
/// `serde_json::Deserializer`'s default `remaining_depth = 128` limit (`127`
/// nested containers around leaf values).
pub(super) const MAX_JSONB_CONTAINER_DEPTH: usize = 127;

fn check_limit(current: usize, additional: usize, limit: usize) -> Result<usize, BoxDynError> {
    let next = current
        .checked_add(additional)
        .ok_or(BIND_FRAME_LIMIT_ERR)?;
    if next > limit {
        return Err(BIND_FRAME_LIMIT_ERR.into());
    }
    Ok(next)
}

pub(super) trait JsonSink {
    fn push(&mut self, byte: u8) -> Result<(), BoxDynError>;
    fn extend(&mut self, bytes: &[u8]) -> Result<(), BoxDynError>;
    fn write_json_str(&mut self, text: &str) -> Result<(), BoxDynError>;
    fn write_json_number(&mut self, number: &serde_json::Number) -> Result<(), BoxDynError>;
}

pub(super) struct BoundedCounter {
    written: usize,
    limit: usize,
}

impl BoundedCounter {
    pub(super) fn new(limit: usize) -> Self {
        Self { written: 0, limit }
    }

    pub(super) fn written(&self) -> usize {
        self.written
    }

    pub(super) fn count(&mut self, additional: usize) -> Result<(), BoxDynError> {
        self.written = check_limit(self.written, additional, self.limit)?;
        Ok(())
    }
}

impl Write for BoundedCounter {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        self.count(chunk.len())
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl JsonSink for BoundedCounter {
    fn push(&mut self, _byte: u8) -> Result<(), BoxDynError> {
        self.count(1)
    }

    fn extend(&mut self, bytes: &[u8]) -> Result<(), BoxDynError> {
        self.count(bytes.len())
    }

    fn write_json_str(&mut self, text: &str) -> Result<(), BoxDynError> {
        let _ = check_limit(self.written, text.len().saturating_add(2), self.limit)?;
        serde_json::to_writer(&mut *self, text)?;
        Ok(())
    }

    fn write_json_number(&mut self, number: &serde_json::Number) -> Result<(), BoxDynError> {
        serde_json::to_writer(&mut *self, number)?;
        Ok(())
    }
}

pub(super) struct BoundedBuf<'b> {
    pub(super) buf: &'b mut Vec<u8>,
    max_buf_len: usize,
}

impl<'b> BoundedBuf<'b> {
    pub(super) fn new(buf: &'b mut Vec<u8>, max_buf_len: usize) -> Self {
        Self { buf, max_buf_len }
    }

    pub(super) fn reserve(&self, additional: usize) -> Result<(), BoxDynError> {
        let _ = check_limit(self.buf.len(), additional, self.max_buf_len)?;
        Ok(())
    }
}

impl JsonSink for BoundedBuf<'_> {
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

fn emit_value<'a, S: JsonSink>(
    out: &mut S,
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

pub(super) fn write_json_bounded<'a, S: JsonSink>(
    out: &mut S,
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

pub(super) enum OwnedChildren {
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

pub(super) fn drop_value_with_worklist(root: Value, worklist: &mut Vec<OwnedChildren>) {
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
