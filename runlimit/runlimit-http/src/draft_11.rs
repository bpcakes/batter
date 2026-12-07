//! `draft-ietf-httpapi-ratelimit-headers-11` (`RateLimit-Policy` and `RateLimit`) encoders.
//! Deprecated in favor of [`draft_12`](crate::draft_12); partition keys are omitted to avoid
//! exposing subject material, and callers select policies and combine members.

use http::HeaderName;
use runlimit_core::RateLimitPolicy;

pub use crate::state::QuotaState;
use crate::{
    EncodingError, HeaderField,
    encoding::{self, Member},
};

/// Encodes one `-11` `RateLimit-Policy` field (`"name";q=N;w=S`) with default request unit.
///
/// # Errors
///
/// Returns [`EncodingError`] if `name` is unsafe, a value overflows RFC 9651 integers, or
/// [`RateLimitPolicy::quota_period`] is not an exact number of whole seconds.
pub fn quota_policy<P: RateLimitPolicy + ?Sized>(
    name: &str,
    policy: &P,
) -> Result<HeaderField, EncodingError> {
    encoding::quota_policy(name, policy)
}

/// Encodes one `-11` `RateLimit` field (`"name";r=N;t=S`), rounding delays up to seconds.
///
/// # Errors
///
/// Does not emit `Retry-After` or choose a status; returns [`EncodingError`] when `name` is
/// unsafe or a value exceeds the Structured Field integer range.
pub fn service_limit(
    name: &str,
    state: impl Into<QuotaState>,
) -> Result<HeaderField, EncodingError> {
    let member = Member::policy(name)?;
    let limit = state.into().service_limit();
    Ok(member
        .integer("r", limit.available)?
        .integer("t", limit.effective_window)?
        .into_field(HeaderName::from_static("ratelimit")))
}
