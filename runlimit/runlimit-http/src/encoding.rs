use std::time::Duration;

use http::{HeaderName, HeaderValue};
use runlimit_core::{QuotaPeriod, RateLimitPolicy};
use std::fmt::Write as _;
use thiserror::Error;

/// Largest integer representable by an RFC 9651 Structured Field.
///
/// Migration: this replaces `runlimit_http::draft_11::MAX_STRUCTURED_FIELD_INTEGER`;
/// every draft module shares this one limit.
pub const MAX_STRUCTURED_FIELD_INTEGER: u64 = 999_999_999_999_999;

/// Maximum accepted byte length of a public policy name.
///
/// Migration: this replaces `runlimit_http::draft_11::MAX_POLICY_NAME_LENGTH`;
/// every draft module shares this one limit.
pub const MAX_POLICY_NAME_LENGTH: usize = 128;

/// A typed HTTP header name and value.
///
/// Migration: this replaces `runlimit_http::draft_11::HeaderField`; every
/// draft module returns this one type.
pub type HeaderField = (HeaderName, HeaderValue);

pub(crate) struct Member {
    encoded: String,
}

impl Member {
    pub(crate) fn policy(name: &str) -> Result<Self, EncodingError> {
        if name.is_empty() {
            return Err(EncodingError::EmptyPolicyName);
        }
        if name.len() > MAX_POLICY_NAME_LENGTH {
            return Err(EncodingError::PolicyNameTooLong {
                actual: name.len(),
                maximum: MAX_POLICY_NAME_LENGTH,
            });
        }

        let mut encoded = String::with_capacity(name.len() + 2);
        encoded.push('"');
        for (index, character) in name.char_indices() {
            if !matches!(character, '\u{20}'..='\u{7e}') {
                return Err(EncodingError::InvalidPolicyNameCharacter { index, character });
            }
            if matches!(character, '"' | '\\') {
                encoded.push('\\');
            }
            encoded.push(character);
        }
        encoded.push('"');
        Ok(Self { encoded })
    }

    pub(crate) fn integer(mut self, key: &'static str, value: u64) -> Result<Self, EncodingError> {
        if value > MAX_STRUCTURED_FIELD_INTEGER {
            return Err(EncodingError::StructuredFieldIntegerTooLarge {
                actual: value,
                maximum: MAX_STRUCTURED_FIELD_INTEGER,
            });
        }
        self.encoded.push(';');
        self.encoded.push_str(key);
        self.encoded.push('=');
        let _ = write!(self.encoded, "{value}");
        Ok(self)
    }

    pub(crate) fn into_service_limit(self) -> HeaderField {
        self.into_field(HeaderName::from_static("ratelimit"))
    }

    fn into_field(self, name: HeaderName) -> HeaderField {
        let value = HeaderValue::try_from(self.encoded)
            .expect("validated policy names and Structured Field literals are visible ASCII");
        (name, value)
    }
}

/// Encodes one `RateLimit-Policy` member as `"name";q=N;w=S` for both drafts.
/// The quota counts requests and the window is an exact number of seconds.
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
///
/// # Errors
/// Returns [`EncodingError`] for an invalid name, an out-of-range integer or a fractional second.
pub fn quota_policy<P: RateLimitPolicy + ?Sized>(
    name: &str,
    policy: &P,
) -> Result<HeaderField, EncodingError> {
    Ok(Member::policy(name)?
        .integer("q", policy.quota().get())?
        .integer("w", policy_window(policy.quota_period())?)?
        .into_field(HeaderName::from_static("ratelimit-policy")))
}

fn policy_window(period: QuotaPeriod) -> Result<u64, EncodingError> {
    if period.millis().is_multiple_of(1_000) {
        Ok(period.millis() / 1_000)
    } else {
        Err(EncodingError::QuotaPeriodNotWholeSeconds {
            actual: period.duration(),
        })
    }
}

/// Failure to encode `RateLimit-Policy` or `RateLimit` response metadata.
///
/// Every draft module returns this one type and validates the fields they
/// share in the same order (the policy name first, then each number), so a
/// shared field fails with the same error whichever revision the caller
/// selected. A field only one revision encodes, such as `-11`'s effective
/// window, fails only there.
///
/// Migration: this replaces `runlimit_http::draft_11::EncodingError`; its
/// variants are unchanged.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum EncodingError {
    /// The public policy name was empty.
    #[error("RateLimit policy name must not be empty")]
    EmptyPolicyName,
    /// The public policy name exceeded [`MAX_POLICY_NAME_LENGTH`].
    #[error("RateLimit policy name is {actual} bytes; the maximum is {maximum}")]
    PolicyNameTooLong {
        /// Supplied byte length.
        actual: usize,
        /// Largest accepted byte length.
        maximum: usize,
    },
    /// The public policy name contained a character outside visible ASCII.
    #[error(
        "RateLimit policy name contains invalid character {character:?} at byte index {index}; \
         use visible ASCII"
    )]
    InvalidPolicyNameCharacter {
        /// Zero-based byte index of the invalid character.
        index: usize,
        /// Invalid character.
        character: char,
    },
    /// A value exceeded the RFC 9651 Structured Field integer range.
    #[error("Structured Field integer {actual} exceeds maximum {maximum}")]
    StructuredFieldIntegerTooLarge {
        /// Supplied integer.
        actual: u64,
        /// Largest representable integer.
        maximum: u64,
    },
    /// The policy's replenishment period was not an exact whole second.
    #[error("RateLimit-Policy quota period {actual:?} is not an exact whole number of seconds")]
    QuotaPeriodNotWholeSeconds {
        /// Supplied quota period.
        actual: Duration,
    },
}
