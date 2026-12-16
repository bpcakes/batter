use std::{fmt, str};

use crate::{
    Error, FORMAT_VERSION, MAX_BODY_BYTES, MAX_ENVELOPE_BYTES, NONCE_BYTES, SECRET_KEY_BYTES,
    TAG_BYTES, key::KeyId,
};

mod encode;

const DESCRIPTOR_BYTES: usize = 2 + NONCE_BYTES;
pub(crate) const WRAPPED_DATA_KEY_BYTES: usize = SECRET_KEY_BYTES + TAG_BYTES;
const ENVELOPE_MAGIC: &[u8; 4] = b"ATRE";
const SEALED_MAGIC: &[u8; 4] = b"ATRS";

/// Structurally validated content metadata: cryptographic format and payload nonce.
/// Decoding does not authenticate these values; successful cryptographic operations do.
#[derive(Clone, Eq, PartialEq)]
pub struct ContentDescriptor {
    format_version: u8,
    payload_nonce: [u8; NONCE_BYTES],
}

impl ContentDescriptor {
    pub(crate) fn new(payload_nonce: [u8; NONCE_BYTES]) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            payload_nonce,
        }
    }

    /// Decodes one exact canonical descriptor.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut decoder = Decoder::new(bytes);
        let format_version = decoder.byte()?;
        if format_version != FORMAT_VERSION {
            return Err(Error::UnsupportedVersion);
        }
        if usize::from(decoder.byte()?) != NONCE_BYTES {
            return Err(Error::MalformedEncoding);
        }
        let payload_nonce = decoder.array()?;
        decoder.finish()?;
        Ok(Self {
            format_version,
            payload_nonce,
        })
    }

    /// Returns the cryptographic format version.
    #[must_use]
    pub fn format_version(&self) -> u8 {
        self.format_version
    }

    /// Returns the payload nonce; decoding alone does not authenticate it.
    #[must_use]
    pub fn payload_nonce(&self) -> &[u8; NONCE_BYTES] {
        &self.payload_nonce
    }
}

impl fmt::Debug for ContentDescriptor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ContentDescriptor")
            .field("format_version", &self.format_version)
            .field("payload_nonce", &"<redacted>")
            .finish()
    }
}

/// Structurally validated metadata containing an encrypted data key and its tag.
#[derive(Clone, Eq, PartialEq)]
pub struct WrappedKey {
    key_id: KeyId,
    nonce: [u8; NONCE_BYTES],
    encrypted_data_key: [u8; WRAPPED_DATA_KEY_BYTES],
}

impl WrappedKey {
    pub(crate) fn new(
        key_id: KeyId,
        nonce: [u8; NONCE_BYTES],
        encrypted_data_key: [u8; WRAPPED_DATA_KEY_BYTES],
    ) -> Self {
        Self {
            key_id,
            nonce,
            encrypted_data_key,
        }
    }

    /// Low-level: decodes a canonical wrapper for `descriptor`'s version (structure only,
    /// not pairing). Prefer [`crate::Keyring::rewrap_envelope`] for rotation; verify via `open`.
    pub fn decode_for(descriptor: &ContentDescriptor, bytes: &[u8]) -> Result<Self, Error> {
        if descriptor.format_version != FORMAT_VERSION {
            return Err(Error::UnsupportedVersion);
        }
        let mut decoder = Decoder::new(bytes);
        let key_id_length = usize::from(decoder.byte()?);
        let key_id_bytes = decoder.take(key_id_length)?;
        let key_id = KeyId::new(str::from_utf8(key_id_bytes).map_err(|_| Error::InvalidKeyId)?)?;
        if usize::from(decoder.byte()?) != NONCE_BYTES {
            return Err(Error::MalformedEncoding);
        }
        let nonce = decoder.array()?;
        if usize::from(decoder.u16()?) != WRAPPED_DATA_KEY_BYTES {
            return Err(Error::MalformedEncoding);
        }
        let encrypted_data_key = decoder.array()?;
        decoder.finish()?;
        Ok(Self {
            key_id,
            nonce,
            encrypted_data_key,
        })
    }

    /// Returns the configured master-key ID needed to open this wrapper.
    #[must_use]
    pub fn key_id(&self) -> &KeyId {
        &self.key_id
    }

    pub(crate) fn nonce(&self) -> &[u8; NONCE_BYTES] {
        &self.nonce
    }

    pub(crate) fn encrypted_data_key(&self) -> &[u8; WRAPPED_DATA_KEY_BYTES] {
        &self.encrypted_data_key
    }
}

impl fmt::Debug for WrappedKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WrappedKey")
            .field("key_id", &"<redacted>")
            .field("nonce", &"<redacted>")
            .field("encrypted_data_key", &"<redacted>")
            .finish()
    }
}

/// A structurally validated header with immutable content and rotatable key metadata.
/// Construction and decoding do not verify authentication tags.
#[derive(Clone, Eq, PartialEq)]
pub struct Envelope {
    descriptor: ContentDescriptor,
    wrapped_key: WrappedKey,
}

impl Envelope {
    /// Low-level: combines independently validated parts without authenticating their pairing.
    /// Prefer [`crate::Keyring::rewrap_envelope`] for rotation; authenticate before trusting.
    #[must_use]
    pub fn from_parts(descriptor: ContentDescriptor, wrapped_key: WrappedKey) -> Self {
        Self {
            descriptor,
            wrapped_key,
        }
    }

    /// Decodes one exact canonical envelope header.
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

    /// Low-level compatibility: pairs this descriptor with `wrapped_key` without checking match.
    /// Mismatches fail only on authentication; prefer [`crate::Keyring::rewrap_envelope`].
    #[must_use]
    pub fn with_wrapped_key(&self, wrapped_key: WrappedKey) -> Self {
        Self {
            descriptor: self.descriptor.clone(),
            wrapped_key,
        }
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

/// Decoded envelope with an owned header and a borrowed ciphertext slice from the input buffer.
/// Validates structure only; call [`crate::Keyring::open`] to authenticate header and body.
///
/// ```
/// use batter_at_rest::{BorrowedSealedPayload, Context, KeyId, Keyring, SecretKey};
/// # fn example() -> Result<(), batter_at_rest::Error> {
/// let key_id = KeyId::new("primary-2026")?;
/// let keyring = Keyring::new(
///     key_id.clone(),
///     [(key_id, SecretKey::from_bytes([7_u8; 32]))],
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

fn validate_body(ciphertext: &[u8]) -> Result<(), Error> {
    validate_body_length(ciphertext.len())
}

fn validate_body_length(length: usize) -> Result<(), Error> {
    if !(TAG_BYTES..=MAX_BODY_BYTES).contains(&length) {
        return Err(Error::MalformedEncoding);
    }
    Ok(())
}

struct Decoder<'a> {
    remaining: &'a [u8],
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.take(N)?
            .try_into()
            .map_err(|_| Error::MalformedEncoding)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        if length > self.remaining.len() {
            return Err(Error::MalformedEncoding);
        }
        let (value, remaining) = self.remaining.split_at(length);
        self.remaining = remaining;
        Ok(value)
    }

    fn magic(&mut self, expected: &[u8]) -> Result<(), Error> {
        if self.take(expected.len())? != expected {
            return Err(Error::MalformedEncoding);
        }
        Ok(())
    }

    fn decode_length_prefixed_u16<T>(
        &mut self,
        decode: impl FnOnce(&'a [u8]) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let length = usize::from(self.u16()?);
        let bytes = self.take(length)?;
        decode(bytes).map_err(|error| match error {
            Error::TrailingData => Error::MalformedEncoding,
            other => other,
        })
    }

    fn finish(self) -> Result<(), Error> {
        if !self.remaining.is_empty() {
            return Err(Error::TrailingData);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
