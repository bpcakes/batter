//! `draft-ietf-httpapi-ratelimit-headers-12` encoders for `RateLimit-Policy` and `RateLimit`.
//! Omits `w`, `qu`, `pk`, `c`, `RateLimit-Partition`, and denied `RateLimit` headers; callers
//! must ensure combined policy names differ beyond ASCII case.

use runlimit_core::Allowance;

pub use crate::encoding::quota_policy;
use crate::{EncodingError, HeaderField, encoding::Member};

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
        .into_service_limit())
}
