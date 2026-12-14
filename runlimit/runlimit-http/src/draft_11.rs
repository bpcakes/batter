//! `draft-ietf-httpapi-ratelimit-headers-11` (`RateLimit-Policy` and `RateLimit`) encoders.
//! Deprecated in favor of [`draft_12`](crate::draft_12); partition keys are omitted to avoid
//! exposing subject material, and callers select policies and combine members.

pub use crate::encoding::quota_policy;
pub use crate::state::QuotaState;
use crate::{EncodingError, HeaderField, encoding::Member};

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
        .into_service_limit())
}
