#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod context;
mod crypto;
mod error;
mod format;
mod key;
mod mac;

pub use context::Context;
pub use error::Error;
pub use format::{
    BorrowedSealedPayload, ContentDescriptor, Envelope, FormatVersion, SealedPayload,
    SealedPayloadRef, WrappedKey,
};
pub use key::{FormatPolicy, KeyId, Keyring, SecretKey};
pub use mac::{MacKey, MacKeySha384, MacKeySha512, constant_time_eq};

/// Legacy envelope cryptographic format version 1 (AES-256-GCM + HKDF-SHA256).
///
/// Migration: `FORMAT_VERSION` was replaced by [`FORMAT_VERSION_V1`], [`FORMAT_VERSION_V2`],
/// and the exhaustive [`FormatVersion`] enum so callers handle v1 and v2 explicitly.
pub const FORMAT_VERSION_V1: u8 = 1;
/// Current CNSA 2.0 envelope cryptographic format version 2 (AES-256-GCM + HKDF-SHA384 +
/// per-wrap salt + CMT-4 key commitment).
pub const FORMAT_VERSION_V2: u8 = 2;
/// Required byte length of a configured master key and random data key.
pub const SECRET_KEY_BYTES: usize = 32;
/// Required byte length of an imported HMAC-SHA256 key and its tag.
pub const MAC_BYTES: usize = 32;
/// Required byte length of an imported HMAC-SHA384 key and its tag.
pub const MAC_SHA384_BYTES: usize = 48;
/// Required byte length of an imported HMAC-SHA512 key and its tag.
pub const MAC_SHA512_BYTES: usize = 64;
/// Required AES-GCM nonce length.
pub const NONCE_BYTES: usize = 12;
/// Required AES-GCM authentication-tag length.
pub const TAG_BYTES: usize = 16;
/// Required per-wrap random HKDF salt length in envelope format version 2.
pub const WRAPPING_SALT_BYTES: usize = 32;
/// Required CMT-4 payload key-commitment length in envelope format version 2.
pub const KEY_COMMITMENT_BYTES: usize = 32;
/// Maximum persisted key-ID length.
pub const MAX_KEY_ID_BYTES: usize = 128;
/// Maximum namespace, purpose, or payload-schema label length.
pub const MAX_CONTEXT_LABEL_BYTES: usize = 64;
/// Maximum owner, resource, or tenant binding component length.
pub const MAX_BINDING_COMPONENT_BYTES: usize = 128;
/// Maximum canonical encoded context length.
pub const MAX_CONTEXT_BYTES: usize = 512;
/// Maximum canonical encoded envelope-header length across supported versions.
///
/// Worst-case canonical headers are 214 bytes for version 1 and 280 bytes for
/// version 2 (with a 128-byte key ID).
pub const MAX_ENVELOPE_BYTES: usize = 384;
/// Maximum plaintext accepted by [`Keyring::seal`].
pub const MAX_PLAINTEXT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum ciphertext-body length, including its authentication tag.
pub const MAX_BODY_BYTES: usize = MAX_PLAINTEXT_BYTES + TAG_BYTES;
