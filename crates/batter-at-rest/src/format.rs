use std::fmt;

mod codec;

use codec::{
    Decoder, MAX_V1_WRAPPED_KEY_BYTES, MAX_V2_WRAPPED_KEY_BYTES, V1_DESCRIPTOR_BYTES,
    V2_DESCRIPTOR_BYTES, decode_descriptor, decode_wrapped_key, encode_descriptor,
    encode_wrapped_key, push_u16_length, validate_body, validate_body_length,
};

use crate::{
    Error, FORMAT_VERSION_V1, FORMAT_VERSION_V2, KEY_COMMITMENT_BYTES, MAX_ENVELOPE_BYTES,
    NONCE_BYTES, SECRET_KEY_BYTES, TAG_BYTES, WRAPPING_SALT_BYTES, key::KeyId,
};

pub(crate) const WRAPPED_DATA_KEY_BYTES: usize = SECRET_KEY_BYTES + TAG_BYTES;
const MAX_V1_CANONICAL_ENVELOPE_BYTES: usize =
    4 + 2 + V1_DESCRIPTOR_BYTES + 2 + MAX_V1_WRAPPED_KEY_BYTES;
const MAX_V2_CANONICAL_ENVELOPE_BYTES: usize =
    4 + 2 + V2_DESCRIPTOR_BYTES + 2 + MAX_V2_WRAPPED_KEY_BYTES;
const _: () = assert!(
    MAX_V1_CANONICAL_ENVELOPE_BYTES <= MAX_ENVELOPE_BYTES
        && MAX_V2_CANONICAL_ENVELOPE_BYTES <= MAX_ENVELOPE_BYTES,
    "the largest canonical v1 and v2 headers must fit the envelope limit"
);
const ENVELOPE_MAGIC: &[u8; 4] = b"ATRE";
const SEALED_MAGIC: &[u8; 4] = b"ATRS";

/// Cryptographic envelope format version.
///
/// Migration: `FORMAT_VERSION` was replaced by [`FormatVersion`],
/// [`FORMAT_VERSION_V1`], and [`FORMAT_VERSION_V2`];
/// [`ContentDescriptor::format_version`] now returns this exhaustive enum
/// instead of a raw `u8`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum FormatVersion {
    /// Legacy format version 1: AES-256-GCM, HKDF-SHA256, fixed wrapping salt.
    V1 = FORMAT_VERSION_V1,
    /// Current CNSA 2.0 format version 2: AES-256-GCM, HKDF-SHA384, 32-byte
    /// per-wrap random salt, and 32-byte CMT-4 payload key commitment.
    V2 = FORMAT_VERSION_V2,
}

impl FormatVersion {
    /// Returns the wire-format version byte (`1` or `2`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub(crate) const fn from_u8(byte: u8) -> Result<Self, Error> {
        match byte {
            FORMAT_VERSION_V1 => Ok(Self::V1),
            FORMAT_VERSION_V2 => Ok(Self::V2),
            _ => Err(Error::UnsupportedVersion),
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum DescriptorBody {
    V1 {
        payload_nonce: [u8; NONCE_BYTES],
    },
    V2 {
        payload_nonce: [u8; NONCE_BYTES],
        key_commitment: [u8; KEY_COMMITMENT_BYTES],
    },
}

/// Structurally validated content metadata: cryptographic format, payload
/// nonce, and (in version 2) payload key commitment.
///
/// Decoding does not authenticate these values; successful cryptographic
/// operations do.
#[derive(Clone, Eq, PartialEq)]
pub struct ContentDescriptor {
    body: DescriptorBody,
}

impl ContentDescriptor {
    pub(crate) fn new_v1(payload_nonce: [u8; NONCE_BYTES]) -> Self {
        Self {
            body: DescriptorBody::V1 { payload_nonce },
        }
    }

    pub(crate) fn new_v2(
        payload_nonce: [u8; NONCE_BYTES],
        key_commitment: [u8; KEY_COMMITMENT_BYTES],
    ) -> Self {
        Self {
            body: DescriptorBody::V2 {
                payload_nonce,
                key_commitment,
            },
        }
    }

    pub(crate) fn from_body(body: DescriptorBody) -> Self {
        Self { body }
    }

    /// Decodes one exact canonical descriptor (version 1 or version 2).
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        decode_descriptor(bytes)
    }

    /// Encodes the descriptor canonically (14 bytes for version 1, 47 bytes for
    /// version 2).
    ///
    /// Migration: `ContentDescriptor::encode` previously returned `[u8; 14]`
    /// for version 1 only; it now returns `Vec<u8>` to carry both versions.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        encode_descriptor(&self.body)
    }

    /// Returns the cryptographic format version.
    ///
    /// Migration: `ContentDescriptor::format_version` previously returned a raw
    /// `u8`; it now returns the exhaustive [`FormatVersion`] enum.
    #[must_use]
    pub fn format_version(&self) -> FormatVersion {
        match self.body {
            DescriptorBody::V1 { .. } => FormatVersion::V1,
            DescriptorBody::V2 { .. } => FormatVersion::V2,
        }
    }

    /// Returns the payload nonce; decoding alone does not authenticate it.
    #[must_use]
    pub fn payload_nonce(&self) -> &[u8; NONCE_BYTES] {
        match &self.body {
            DescriptorBody::V1 { payload_nonce } | DescriptorBody::V2 { payload_nonce, .. } => {
                payload_nonce
            }
        }
    }

    pub(crate) fn body(&self) -> &DescriptorBody {
        &self.body
    }
}

impl fmt::Debug for ContentDescriptor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.body {
            DescriptorBody::V1 { .. } => formatter
                .debug_struct("ContentDescriptor")
                .field("format_version", &FormatVersion::V1)
                .field("payload_nonce", &"<redacted>")
                .finish(),
            DescriptorBody::V2 { .. } => formatter
                .debug_struct("ContentDescriptor")
                .field("format_version", &FormatVersion::V2)
                .field("payload_nonce", &"<redacted>")
                .field("key_commitment", &"<redacted>")
                .finish(),
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum WrappedKeyBody {
    V1 {
        key_id: KeyId,
        nonce: [u8; NONCE_BYTES],
        encrypted_data_key: [u8; WRAPPED_DATA_KEY_BYTES],
    },
    V2 {
        key_id: KeyId,
        salt: [u8; WRAPPING_SALT_BYTES],
        nonce: [u8; NONCE_BYTES],
        encrypted_data_key: [u8; WRAPPED_DATA_KEY_BYTES],
    },
}

/// Structurally validated metadata containing an encrypted data key and its tag.
#[derive(Clone, Eq, PartialEq)]
pub struct WrappedKey {
    body: WrappedKeyBody,
}

impl WrappedKey {
    pub(crate) fn new_v1(
        key_id: KeyId,
        nonce: [u8; NONCE_BYTES],
        encrypted_data_key: [u8; WRAPPED_DATA_KEY_BYTES],
    ) -> Self {
        Self {
            body: WrappedKeyBody::V1 {
                key_id,
                nonce,
                encrypted_data_key,
            },
        }
    }

    pub(crate) fn new_v2(
        key_id: KeyId,
        salt: [u8; WRAPPING_SALT_BYTES],
        nonce: [u8; NONCE_BYTES],
        encrypted_data_key: [u8; WRAPPED_DATA_KEY_BYTES],
    ) -> Self {
        Self {
            body: WrappedKeyBody::V2 {
                key_id,
                salt,
                nonce,
                encrypted_data_key,
            },
        }
    }

    pub(crate) fn from_body(body: WrappedKeyBody) -> Self {
        Self { body }
    }

    /// Low-level reconstruction: decodes one exact canonical wrapper for the
    /// supplied descriptor version.
    ///
    /// This checks structure, not whether the wrapper belongs to that descriptor.
    /// Prefer [`crate::Keyring::rewrap_envelope`] for ordinary key rotation;
    /// split-storage readers must keep the decoded descriptor, wrapper, and body
    /// from the same authoritative record before authenticating them with `open`.
    pub fn decode_for(descriptor: &ContentDescriptor, bytes: &[u8]) -> Result<Self, Error> {
        decode_wrapped_key(descriptor.format_version(), bytes)
    }

    /// Encodes this wrapper without duplicating the descriptor's format version.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        encode_wrapped_key(&self.body)
    }

    /// Returns the format version for which this wrapper was decoded or built.
    #[must_use]
    pub fn format_version(&self) -> FormatVersion {
        match self.body {
            WrappedKeyBody::V1 { .. } => FormatVersion::V1,
            WrappedKeyBody::V2 { .. } => FormatVersion::V2,
        }
    }

    /// Returns the configured master-key ID needed to open this wrapper.
    #[must_use]
    pub fn key_id(&self) -> &KeyId {
        match &self.body {
            WrappedKeyBody::V1 { key_id, .. } | WrappedKeyBody::V2 { key_id, .. } => key_id,
        }
    }

    pub(crate) fn body(&self) -> &WrappedKeyBody {
        &self.body
    }

    #[cfg(test)]
    pub(crate) fn salt(&self) -> Option<&[u8; WRAPPING_SALT_BYTES]> {
        match &self.body {
            WrappedKeyBody::V1 { .. } => None,
            WrappedKeyBody::V2 { salt, .. } => Some(salt),
        }
    }

    #[cfg(test)]
    pub(crate) fn nonce(&self) -> &[u8; NONCE_BYTES] {
        match &self.body {
            WrappedKeyBody::V1 { nonce, .. } | WrappedKeyBody::V2 { nonce, .. } => nonce,
        }
    }
}

impl fmt::Debug for WrappedKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.body {
            WrappedKeyBody::V1 { .. } => formatter
                .debug_struct("WrappedKey")
                .field("format_version", &FormatVersion::V1)
                .field("key_id", &"<redacted>")
                .field("nonce", &"<redacted>")
                .field("encrypted_data_key", &"<redacted>")
                .finish(),
            WrappedKeyBody::V2 { .. } => formatter
                .debug_struct("WrappedKey")
                .field("format_version", &FormatVersion::V2)
                .field("key_id", &"<redacted>")
                .field("salt", &"<redacted>")
                .field("nonce", &"<redacted>")
                .field("encrypted_data_key", &"<redacted>")
                .finish(),
        }
    }
}

/// A structurally validated header with immutable content and rotatable key
/// metadata guaranteed to share one [`FormatVersion`].
///
/// Construction and decoding do not verify authentication tags.
#[derive(Clone, Eq, PartialEq)]
pub struct Envelope {
    descriptor: ContentDescriptor,
    wrapped_key: WrappedKey,
}

impl Envelope {
    /// Low-level reconstruction: combines independently validated parts of the
    /// same [`FormatVersion`].
    ///
    /// Rejects cross-version pairs with [`Error::VersionMismatch`]. This does
    /// not authenticate descriptor/wrapper pairing. Prefer
    /// [`crate::Keyring::rewrap_envelope`] when rotating a complete header;
    /// split-storage callers must retain the original descriptor and wrapper
    /// association and authenticate before using the resulting envelope.
    ///
    /// Migration: `Envelope::from_parts` now returns `Result<Self, Error>` and
    /// rejects cross-version descriptor/wrapper pairs with
    /// [`Error::VersionMismatch`].
    pub fn from_parts(
        descriptor: ContentDescriptor,
        wrapped_key: WrappedKey,
    ) -> Result<Self, Error> {
        if descriptor.format_version() != wrapped_key.format_version() {
            return Err(Error::VersionMismatch);
        }
        Ok(Self {
            descriptor,
            wrapped_key,
        })
    }

    /// Decodes one exact canonical envelope header (version 1 or version 2).
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_ENVELOPE_BYTES {
            return Err(Error::MalformedEncoding);
        }
        let mut decoder = Decoder::new(bytes);
        decoder.magic(ENVELOPE_MAGIC)?;
        let descriptor = decoder.decode_length_prefixed_u16(ContentDescriptor::decode)?;
        let wrapped_key = decoder
            .decode_length_prefixed_u16(|bytes| WrappedKey::decode_for(&descriptor, bytes))?;
        decoder.finish()?;
        Ok(Self {
            descriptor,
            wrapped_key,
        })
    }

    /// Encodes the complete canonical envelope header.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let descriptor = self.descriptor.encode();
        let wrapped_key = self.wrapped_key.encode();
        let mut encoded = Vec::with_capacity(4 + 2 + descriptor.len() + 2 + wrapped_key.len());
        encoded.extend_from_slice(ENVELOPE_MAGIC);
        push_u16_length(&mut encoded, &descriptor);
        push_u16_length(&mut encoded, &wrapped_key);
        debug_assert!(
            encoded.len() <= MAX_ENVELOPE_BYTES,
            "encoded header exceeds the envelope limit"
        );
        encoded
    }

    /// Returns the immutable content descriptor.
    #[must_use]
    pub fn content_descriptor(&self) -> &ContentDescriptor {
        &self.descriptor
    }

    /// Returns the rotatable wrapped-key metadata.
    #[must_use]
    pub fn wrapped_key(&self) -> &WrappedKey {
        &self.wrapped_key
    }

    /// Low-level compatibility: returns a header with this descriptor and the
    /// supplied replacement wrapper of the same [`FormatVersion`].
    ///
    /// Rejects cross-version wrappers with [`Error::VersionMismatch`]. A
    /// same-version wrapper may still belong to another descriptor; that
    /// mismatch is rejected only when authentication runs. Prefer
    /// [`crate::Keyring::rewrap_envelope`] for ordinary key rotation.
    ///
    /// Migration: `Envelope::with_wrapped_key` now returns `Result<Self, Error>`
    /// and rejects cross-version wrappers with [`Error::VersionMismatch`].
    pub fn with_wrapped_key(&self, wrapped_key: WrappedKey) -> Result<Self, Error> {
        Self::from_parts(self.descriptor.clone(), wrapped_key)
    }
}

impl fmt::Debug for Envelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Envelope")
            .field("descriptor", &self.descriptor)
            .field("wrapped_key", &self.wrapped_key)
            .finish()
    }
}

/// An owned envelope header and bounded ciphertext body, including its tag.
/// Construction and decoding validate structure, not cryptographic authenticity.
#[derive(Eq, PartialEq)]
pub struct SealedPayload {
    envelope: Envelope,
    ciphertext: Vec<u8>,
}

impl SealedPayload {
    /// Combines a validated envelope with a bounded ciphertext body.
    pub fn from_parts(envelope: Envelope, ciphertext: Vec<u8>) -> Result<Self, Error> {
        validate_body(&ciphertext)?;
        Ok(Self {
            envelope,
            ciphertext,
        })
    }

    /// Decodes one exact canonical composite payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let borrowed = BorrowedSealedPayload::decode(bytes)?;
        Ok(Self {
            envelope: borrowed.envelope,
            ciphertext: borrowed.ciphertext.to_vec(),
        })
    }

    /// Encodes the envelope and body into one canonical portable value.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let envelope = self.envelope.encode();
        let body_length =
            u32::try_from(self.ciphertext.len()).expect("validated ciphertext body fits u32");
        let mut encoded = Vec::with_capacity(4 + 2 + envelope.len() + 4 + self.ciphertext.len());
        encoded.extend_from_slice(SEALED_MAGIC);
        push_u16_length(&mut encoded, &envelope);
        encoded.extend_from_slice(&body_length.to_be_bytes());
        encoded.extend_from_slice(&self.ciphertext);
        encoded
    }

    /// Returns the validated envelope header.
    #[must_use]
    pub fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    /// Returns the ciphertext body, including its unverified authentication tag.
    #[must_use]
    pub fn ciphertext(&self) -> &[u8] {
        &self.ciphertext
    }

    /// Borrows split storage without concatenating or cloning ciphertext.
    #[must_use]
    pub fn as_ref(&self) -> SealedPayloadRef<'_> {
        SealedPayloadRef {
            envelope: &self.envelope,
            ciphertext: &self.ciphertext,
        }
    }
}

impl fmt::Debug for SealedPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SealedPayload")
            .field("envelope", &self.envelope)
            .field("ciphertext", &"<redacted>")
            .field("ciphertext_len", &self.ciphertext.len())
            .finish()
    }
}

/// A decoded composite with an owned header and a ciphertext slice borrowed
/// directly from the canonical encoding. Decoding validates structure only;
/// [`crate::Keyring::open`] authenticates the header, body, and supplied context.
///
/// The encoded buffer must remain alive while this value is used. Parsing may
/// allocate for header fields, and opening allocates a plaintext buffer, but
/// decoding does not copy the ciphertext body.
///
/// ```
/// use batter_at_rest::{
///     BorrowedSealedPayload, Context, FormatPolicy, KeyId, Keyring, SecretKey,
/// };
/// # fn example() -> Result<(), batter_at_rest::Error> {
/// let key_id = KeyId::new("primary-2026")?;
/// let keyring = Keyring::new(
///     key_id.clone(),
///     [(key_id, SecretKey::from_bytes([7_u8; 32]))],
///     FormatPolicy::V2Only,
/// )?;
/// let context = Context::for_row(
///     "example", "private-record", b"owner", b"record", "record-v1",
/// )?;
/// let encoded = keyring.seal(&context, b"payload")?.encode();
/// let decoded = BorrowedSealedPayload::decode(&encoded)?;
/// let plaintext = keyring.open(&context, decoded.as_ref())?;
/// assert_eq!(plaintext.as_slice(), b"payload");
/// # Ok(())
/// # }
/// # example().unwrap();
/// ```
///
/// The view cannot outlive the encoded buffer:
///
/// ```compile_fail
/// use batter_at_rest::{BorrowedSealedPayload, Error};
/// fn invalid() -> Result<(), Error> {
///     let encoded = vec![0_u8; 32];
///     let decoded = BorrowedSealedPayload::decode(&encoded)?;
///     drop(encoded);
///     let _ = decoded.ciphertext();
///     Ok(())
/// }
/// ```
///
/// A view returned by `as_ref` also cannot outlive the decoded header owner:
///
/// ```compile_fail
/// use batter_at_rest::{BorrowedSealedPayload, Error};
/// fn invalid() -> Result<(), Error> {
///     let encoded = vec![0_u8; 32];
///     let decoded = BorrowedSealedPayload::decode(&encoded)?;
///     let view = decoded.as_ref();
///     drop(decoded);
///     let _ = view.envelope();
///     Ok(())
/// }
/// ```
///
/// A scoped view compiles because both owners remain alive through its use:
///
/// ```
/// use batter_at_rest::{BorrowedSealedPayload, Error};
/// fn scoped(encoded: &[u8]) -> Result<(), Error> {
///     let decoded = BorrowedSealedPayload::decode(encoded)?;
///     let view = decoded.as_ref();
///     let _ = (view.envelope(), view.ciphertext());
///     Ok(())
/// }
/// # let _ = scoped;
/// ```
pub struct BorrowedSealedPayload<'a> {
    envelope: Envelope,
    ciphertext: &'a [u8],
}

impl<'a> BorrowedSealedPayload<'a> {
    /// Decodes one exact canonical composite and borrows its ciphertext body.
    /// No key or context is needed, so successful decoding does not authenticate it.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, Error> {
        let mut decoder = Decoder::new(bytes);
        decoder.magic(SEALED_MAGIC)?;
        let envelope = decoder.decode_length_prefixed_u16(Envelope::decode)?;
        let body_length = usize::try_from(decoder.u32()?).map_err(|_| Error::MalformedEncoding)?;
        validate_body_length(body_length)?;
        let ciphertext = decoder.take(body_length)?;
        decoder.finish()?;
        Ok(Self {
            envelope,
            ciphertext,
        })
    }

    /// Returns the structurally validated but unauthenticated envelope header.
    #[must_use]
    pub fn envelope(&self) -> &Envelope {
        &self.envelope
    }

    /// Returns the borrowed ciphertext body, including its unverified tag.
    #[must_use]
    pub fn ciphertext(&self) -> &[u8] {
        self.ciphertext
    }

    /// Borrows the decoded header and body for [`crate::Keyring::open`].
    #[must_use]
    pub fn as_ref(&self) -> SealedPayloadRef<'_> {
        SealedPayloadRef {
            envelope: &self.envelope,
            ciphertext: self.ciphertext,
        }
    }
}

impl fmt::Debug for BorrowedSealedPayload<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BorrowedSealedPayload")
            .field("envelope", &self.envelope)
            .field("ciphertext", &"<redacted>")
            .field("ciphertext_len", &self.ciphertext.len())
            .finish()
    }
}

/// A borrowed decrypt view over a structurally validated header and bounded body.
/// Construction does not authenticate the header or body.
#[derive(Clone, Copy)]
pub struct SealedPayloadRef<'a> {
    envelope: &'a Envelope,
    ciphertext: &'a [u8],
}

impl<'a> SealedPayloadRef<'a> {
    /// Checks body length and borrows an independently stored header and body.
    pub fn new(envelope: &'a Envelope, ciphertext: &'a [u8]) -> Result<Self, Error> {
        validate_body(ciphertext)?;
        Ok(Self {
            envelope,
            ciphertext,
        })
    }

    /// Returns the borrowed envelope header.
    #[must_use]
    pub fn envelope(self) -> &'a Envelope {
        self.envelope
    }

    /// Returns the borrowed ciphertext body.
    #[must_use]
    pub fn ciphertext(self) -> &'a [u8] {
        self.ciphertext
    }
}

impl fmt::Debug for SealedPayloadRef<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SealedPayloadRef")
            .field("envelope", self.envelope)
            .field("ciphertext", &"<redacted>")
            .field("ciphertext_len", &self.ciphertext.len())
            .finish()
    }
}

#[cfg(test)]
mod tests;
