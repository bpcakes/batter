//! `draft-ietf-httpapi-ratelimit-headers-12` encoders for `RateLimit-Policy` and `RateLimit`.
//! Omits `w`, `qu`, `pk`, `c`, `RateLimit-Partition`, and denied `RateLimit` headers; callers
//! must ensure combined policy names differ beyond ASCII case.

use http::HeaderName;
use runlimit_core::{Allowance, RateLimitPolicy};

use crate::{
    EncodingError, HeaderField,
    encoding::{self, Member},
};

/// Encodes one `-12` `RateLimit-Policy` field (`"name";q=N;w=S`).
///
/// # Errors
///
/// Returns [`EncodingError`] if `name` is unsafe, a value overflows RFC 9651 integers, or
/// [`RateLimitPolicy::quota_period`] is not an exact number of whole seconds.
///
/// ```
/// use runlimit_core::{FixedWindowPolicy, PolicyId, ScopeId};
/// use std::time::Duration;
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let policy = FixedWindowPolicy::new(
///     PolicyId::new("example.read")?,
///     ScopeId::new("owner")?,
///     100,
///     Duration::from_secs(60),
/// )?;
/// let (name, value) = runlimit_http::draft_12::quota_policy("reads", &policy)?;
/// assert_eq!(name.as_str(), "ratelimit-policy");
/// assert_eq!(value.to_str()?, "\"reads\";q=100;w=60");
/// # Ok(())
/// # }
/// # example().unwrap();
/// ```
pub fn quota_policy<P: RateLimitPolicy + ?Sized>(
    name: &str,
    policy: &P,
) -> Result<HeaderField, EncodingError> {
    encoding::quota_policy(name, policy)
}

/// Encodes one `-12` `RateLimit` field (`"name";a=N`) for an admitted allowance snapshot.
/// Omits `w` and `Retry-After`; returns [`EncodingError`] if `name` is unsafe or the
/// available quota exceeds the Structured Field integer range.
///
/// # Errors
///
/// Returns an error if validation or execution fails.
///
/// ```
/// use runlimit_core::{Allowance, Capacity};
/// use std::time::Duration;
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let allowance = Allowance::new(Capacity::new(100)?, 99, Duration::from_millis(49_001))?;
/// let (name, value) = runlimit_http::draft_12::service_limit("reads", allowance)?;
/// assert_eq!(name.as_str(), "ratelimit");
/// assert_eq!(value.to_str()?, "\"reads\";a=99");
/// # Ok(())
/// # }
/// # example().unwrap();
/// ```
///
/// ```compile_fail,E0308
/// use runlimit_core::{Capacity, QuotaDenial};
/// use std::time::Duration;
///
/// let denial = QuotaDenial::new(Capacity::new(100).unwrap(), Duration::from_secs(1));
/// let _ = runlimit_http::draft_12::service_limit("reads", denial);
/// ```
pub fn service_limit(name: &str, allowance: Allowance) -> Result<HeaderField, EncodingError> {
    Ok(Member::policy(name)?
        .integer("a", allowance.available())?
        .into_field(HeaderName::from_static("ratelimit")))
}
