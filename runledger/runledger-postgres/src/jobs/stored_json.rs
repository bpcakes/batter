use serde_json::Value;

use crate::{Error, QueryError, QueryErrorKind, Result};

// serde_json writes any depth but refuses to read an array or object inside 127
// others, so a deeper row would fail every claim, reap or promotion batch it joins.
const MAX_DEPTH: usize = 127;

pub(super) fn validate_json(value: &Value) -> Result<()> {
    match defect(value, 0) {
        None => Ok(()),
        Some(detail) => Err(Error::QueryError(QueryError::from_kind(
            QueryErrorKind::JobInvalidJson,
            detail,
        ))),
    }
}

fn defect(value: &Value, parents: usize) -> Option<&'static str> {
    const NUL: &str = "JSON text contains U+0000";
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
        Value::String(text) => text.contains('\0').then_some(NUL),
        _ if parents == MAX_DEPTH => Some("JSON is nested deeper than 127 levels"),
        Value::Array(items) => items.iter().find_map(|item| defect(item, parents + 1)),
        Value::Object(fields) => fields.iter().find_map(|(key, item)| {
            if key.contains('\0') {
                Some(NUL)
            } else {
                defect(item, parents + 1)
            }
        }),
    }
}
