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
    /// An imported MAC key did not contain exactly 32 bytes, or HKDF input key
    /// material was empty.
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
    /// Encoded data names a cryptographic format this crate does not support.
    UnsupportedVersion,
    /// Bytes remain after an otherwise complete canonical value.
    TrailingData,
    /// Ciphertext, associated data, a wrapped data key, or a MAC failed authentication.
    AuthenticationFailed,
    /// The operating-system random source could not fill a required value.
    RandomnessUnavailable,
    /// A fixed cryptographic construction could not be initialized.
    CryptographicFailure,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidSecretKey => "invalid secret-key length",
            Self::InvalidMacKey => "invalid MAC key or derivation input",
            Self::InvalidKeyId => "invalid key identifier",
            Self::DuplicateKeyId => "duplicate key identifier",
            Self::CurrentKeyUnavailable => "current key is unavailable",
            Self::KeyUnavailable => "required key is unavailable",
            Self::InvalidContext => "invalid encryption context",
            Self::PlaintextTooLarge => "plaintext exceeds the supported limit",
            Self::MalformedEncoding => "malformed at-rest encoding",
            Self::UnsupportedVersion => "unsupported at-rest format version",
            Self::TrailingData => "trailing data after at-rest encoding",
            Self::AuthenticationFailed => "at-rest authentication failed",
            Self::RandomnessUnavailable => "operating-system randomness is unavailable",
            Self::CryptographicFailure => "at-rest cryptographic operation failed",
        })
    }
}

impl std::error::Error for Error {}
