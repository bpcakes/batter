//! One request's owned-body start: the continuation admission records and the
//! request method, with the rule for the length a built response declares.

use crate::lock;
use axum::{
    extract::Request,
    http::{
        HeaderMap, Method, StatusCode,
        header::{CONTENT_LENGTH, TRANSFER_ENCODING},
        response::Parts,
    },
};
use batter_core::lifecycle::low_level::OperationContinuation;
use http_body::SizeHint;
use std::sync::{Arc, Mutex};

/// One request's owned-body start: a single allocation per admitted request,
/// shared by every clone of its admission record.
#[derive(Clone)]
pub(crate) struct BodyStart(Arc<Shared>);

struct Shared {
    method: Method,
    continuation: Mutex<Option<OperationContinuation>>,
}

impl BodyStart {
    /// Admission's record for `request`.
    pub(crate) fn new(request: &Request, continuation: OperationContinuation) -> Self {
        Self(Arc::new(Shared {
            method: request.method().clone(),
            continuation: Mutex::new(Some(continuation)),
        }))
    }

    pub(crate) fn take_continuation(&self) -> Option<OperationContinuation> {
        lock(&self.0.continuation).take()
    }

    /// Read the length that classifies completion and the initial transport
    /// size hint from the built response, querying the source at most once.
    ///
    /// Contentless responses declare no length for outcome accounting. Axum
    /// can still use the hint for a HEAD or conditional GET representation
    /// length, or to strip a nonempty successful CONNECT body.
    pub(super) fn hand_over_size(
        &self,
        parts: &Parts,
        size: impl FnOnce() -> SizeHint,
    ) -> HandOverSize {
        hand_over_size(&self.0.method, parts, size)
    }
}

pub(super) struct HandOverSize {
    pub(super) declared: Option<u64>,
    pub(super) transport_hint: SizeHint,
}

fn hand_over_size(method: &Method, parts: &Parts, size: impl FnOnce() -> SizeHint) -> HandOverSize {
    let (header_length, needs_exact_length) = if carries_no_content(method, parts.status) {
        (None, false)
    } else {
        let length = content_length(&parts.headers);
        (length, length.is_none())
    };
    // A present but invalid length still needs a source size for accounting.
    // Forwarding that size would bypass the HTTP/1 encoder's header validation.
    let forward_hint = !parts.headers.contains_key(CONTENT_LENGTH)
        && (needs_exact_length || transport_needs_size_hint(method, parts));
    let hint = if needs_exact_length || forward_hint {
        size()
    } else {
        SizeHint::default()
    };
    HandOverSize {
        declared: if needs_exact_length {
            hint.exact()
        } else {
            header_length
        },
        transport_hint: if forward_hint {
            hint
        } else {
            SizeHint::default()
        },
    }
}

fn transport_needs_size_hint(method: &Method, parts: &Parts) -> bool {
    if method == Method::CONNECT && parts.status.is_success() {
        return !parts.headers.contains_key(TRANSFER_ENCODING);
    }
    (method == Method::HEAD
        && !parts.status.is_informational()
        && parts.status != StatusCode::NO_CONTENT)
        || (method == Method::GET && parts.status == StatusCode::NOT_MODIFIED)
}

fn carries_no_content(method: &Method, status: StatusCode) -> bool {
    method == Method::HEAD
        || method == Method::CONNECT && status.is_success()
        || status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
}

/// A `Content-Length` that states one length: every value plain decimal
/// digits (RFC 9110, section 8.6), and all values equal. Any other header
/// declares nothing here.
fn content_length(headers: &HeaderMap) -> Option<u64> {
    let mut values = headers
        .get_all(CONTENT_LENGTH)
        .iter()
        .map(|value| digits(value.as_bytes()));
    let first = values.next()??;
    values.all(|value| value == Some(first)).then_some(first)
}

/// No sign, no whitespace, no overflow.
fn digits(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0_u64, |length, &byte| {
        byte.is_ascii_digit().then_some(())?;
        length.checked_mul(10)?.checked_add(u64::from(byte - b'0'))
    })
}

#[cfg(test)]
#[path = "start_tests.rs"]
mod tests;
