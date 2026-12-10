use batter_core::{DiagnosticCause, RedactedDiagnostic};
use std::fmt;

/// A value-free failure from key validation, format validation, or cryptography.
///
/// Variants intentionally carry no source value. `Display` and `Debug` can
/// therefore be sent through ordinary error plumbing without exposing key
/// material, plaintext, or application context identifiers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A master key did not contain exactly 32 bytes.
    InvalidSecretKey,
    /// An imported MAC key did not match the algorithm's required byte length,
    /// or HKDF input key material was empty.
    InvalidMacKey,
    /// A wrapping-key identifier was empty, oversized, or noncanonical.
    InvalidKeyId,
    /// Keyring construction received the same identifier more than once.
    DuplicateKeyId,
    /// The configured current key does not exist in the supplied entries.
    CurrentKeyUnavailable,
    /// Opening or rewrapping requires a key absent from this keyring.
    KeyUnavailable,
    /// A context component was empty, oversized, or noncanonical.
    InvalidContext,
    /// The plaintext exceeds the format's documented limit.
    PlaintextTooLarge,
    /// Encoded data is truncated, inconsistent, oversized, or noncanonical.
    MalformedEncoding,
    /// Encoded data names a cryptographic format version this crate does not support.
    UnsupportedVersion,
    /// A descriptor and wrapped key came from different cryptographic format versions.
    VersionMismatch,
    /// A version-1 envelope was rejected because this keyring enforces version 2 only.
    LegacyFormatDisabled,
    /// A version-1 envelope cannot be metadata-rewrapped under the active cutover policy;
    /// upgrade it via open-and-reseal instead.
    LegacyFormatRequiresReseal,
    /// Bytes remain after an otherwise complete canonical value.
    TrailingData,
    /// Ciphertext, associated data, a wrapped data key, a key commitment, or a MAC
    /// failed authentication.
    AuthenticationFailed,
    /// The operating-system random source could not fill a required value.
    RandomnessUnavailable,
    /// A fixed cryptographic construction could not be initialized.
    CryptographicFailure,
}

impl Error {
    const fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::InvalidSecretKey => ("at_rest.invalid_secret_key", "invalid secret-key length"),
            Self::InvalidMacKey => (
                "at_rest.invalid_mac_key",
                "invalid MAC key or derivation input",
            ),
            Self::InvalidKeyId => ("at_rest.invalid_key_id", "invalid key identifier"),
            Self::DuplicateKeyId => ("at_rest.duplicate_key_id", "duplicate key identifier"),
            Self::CurrentKeyUnavailable => (
                "at_rest.current_key_unavailable",
                "current key is unavailable",
            ),
            Self::KeyUnavailable => ("at_rest.key_unavailable", "required key is unavailable"),
            Self::InvalidContext => ("at_rest.invalid_context", "invalid encryption context"),
            Self::PlaintextTooLarge => (
                "at_rest.plaintext_too_large",
                "plaintext exceeds the supported limit",
            ),
            Self::MalformedEncoding => ("at_rest.malformed_encoding", "malformed at-rest encoding"),
            Self::UnsupportedVersion => (
                "at_rest.unsupported_version",
                "unsupported at-rest format version",
            ),
            Self::VersionMismatch => (
                "at_rest.version_mismatch",
                "mismatched at-rest envelope component versions",
            ),
            Self::LegacyFormatDisabled => (
                "at_rest.legacy_format_disabled",
                "legacy at-rest format version 1 is disabled",
            ),
            Self::LegacyFormatRequiresReseal => (
                "at_rest.legacy_format_requires_reseal",
                "legacy at-rest format version 1 requires open-and-reseal under the active policy",
            ),
            Self::TrailingData => (
                "at_rest.trailing_data",
                "trailing data after at-rest encoding",
            ),
            Self::AuthenticationFailed => (
                "at_rest.authentication_failed",
                "at-rest authentication failed",
            ),
            Self::RandomnessUnavailable => (
                "at_rest.randomness_unavailable",
                "operating-system randomness is unavailable",
            ),
            Self::CryptographicFailure => (
                "at_rest.cryptographic_failure",
                "at-rest cryptographic operation failed",
            ),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.labels().1)
    }
}

impl std::error::Error for Error {}

impl RedactedDiagnostic for Error {
    fn diagnostic_cause(&self) -> DiagnosticCause {
        let (code, summary) = self.labels();
        DiagnosticCause::new(code, summary)
    }
}

#[cfg(test)]
mod tests {
    use super::Error;
    use batter_core::RedactedDiagnostic;
    use std::collections::HashSet;

    #[test]
    fn every_variant_has_a_distinct_code_and_its_display_summary() {
        let variants = [
            Error::InvalidSecretKey,
            Error::InvalidMacKey,
            Error::InvalidKeyId,
            Error::DuplicateKeyId,
            Error::CurrentKeyUnavailable,
            Error::KeyUnavailable,
            Error::InvalidContext,
            Error::PlaintextTooLarge,
            Error::MalformedEncoding,
            Error::UnsupportedVersion,
            Error::VersionMismatch,
            Error::LegacyFormatDisabled,
            Error::LegacyFormatRequiresReseal,
            Error::TrailingData,
            Error::AuthenticationFailed,
            Error::RandomnessUnavailable,
            Error::CryptographicFailure,
        ];
        let mut codes = HashSet::new();
        for error in variants {
            let cause = error.diagnostic_cause();
            assert!(
                cause.code.starts_with("at_rest."),
                "{error:?} code namespace"
            );
            assert!(codes.insert(cause.code), "{error:?} code is unique");
            assert_eq!(
                cause.summary,
                error.to_string(),
                "{error:?} summary matches Display"
            );
        }
    }
}
