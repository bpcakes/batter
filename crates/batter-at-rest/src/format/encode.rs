use super::{
    ContentDescriptor, DescriptorBody, ENVELOPE_MAGIC, Envelope, SEALED_MAGIC, SealedPayload,
    WRAPPED_DATA_KEY_BYTES, WrappedKey, WrappedKeyBody,
};
use crate::{
    FORMAT_VERSION_V1, FORMAT_VERSION_V2, KEY_COMMITMENT_BYTES, MAX_ENVELOPE_BYTES,
    MAX_KEY_ID_BYTES, NONCE_BYTES, WRAPPING_SALT_BYTES,
};

pub(super) const V1_DESCRIPTOR_BYTES: usize = 2 + NONCE_BYTES;
pub(super) const V2_DESCRIPTOR_BYTES: usize = 2 + NONCE_BYTES + 1 + KEY_COMMITMENT_BYTES;
pub(super) const MAX_V1_ENVELOPE_BYTES: usize = 256;
const V1_WRAPPED_KEY_FIXED_BYTES: usize = 1 + 1 + NONCE_BYTES + 2 + WRAPPED_DATA_KEY_BYTES;
const V2_WRAPPED_KEY_FIXED_BYTES: usize =
    1 + 1 + WRAPPING_SALT_BYTES + 1 + NONCE_BYTES + 2 + WRAPPED_DATA_KEY_BYTES;
const ENVELOPE_OUTER_FIXED_BYTES: usize = 4 + 2 + 2;
const SEALED_PAYLOAD_FIXED_BYTES: usize = 4 + 2 + 4;
pub(super) const MAX_V1_CANONICAL_ENVELOPE_BYTES: usize = ENVELOPE_OUTER_FIXED_BYTES
    + V1_DESCRIPTOR_BYTES
    + V1_WRAPPED_KEY_FIXED_BYTES
    + MAX_KEY_ID_BYTES;
pub(super) const MAX_V2_CANONICAL_ENVELOPE_BYTES: usize = ENVELOPE_OUTER_FIXED_BYTES
    + V2_DESCRIPTOR_BYTES
    + V2_WRAPPED_KEY_FIXED_BYTES
    + MAX_KEY_ID_BYTES;
const _: () = assert!(
    MAX_V1_CANONICAL_ENVELOPE_BYTES <= MAX_V1_ENVELOPE_BYTES
        && MAX_V1_ENVELOPE_BYTES <= MAX_ENVELOPE_BYTES
        && MAX_V2_CANONICAL_ENVELOPE_BYTES <= MAX_ENVELOPE_BYTES,
    "the largest canonical v1 and v2 headers must fit their documented envelope limits"
);

impl ContentDescriptor {
    /// Encodes the descriptor canonically (14 bytes for v1, 47 bytes for v2).
    /// Migration: previously returned `[u8; 14]` for v1 only; now returns `Vec<u8>`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let reserved = self.encoded_len();
        let mut encoded = Vec::with_capacity(reserved);
        self.encode_into(&mut encoded);
        debug_assert_eq!(
            encoded.len(),
            reserved,
            "descriptor allocation must match its encoded length"
        );
        encoded
    }

    pub(crate) fn encoded_len(&self) -> usize {
        match self.body {
            DescriptorBody::V1 { .. } => V1_DESCRIPTOR_BYTES,
            DescriptorBody::V2 { .. } => V2_DESCRIPTOR_BYTES,
        }
    }

    pub(crate) fn encode_into(&self, encoded: &mut Vec<u8>) {
        let start = encoded.len();
        match &self.body {
            DescriptorBody::V1 { payload_nonce } => {
                encoded.push(FORMAT_VERSION_V1);
                encoded.push(NONCE_BYTES as u8);
                encoded.extend_from_slice(payload_nonce);
            }
            DescriptorBody::V2 {
                payload_nonce,
                key_commitment,
            } => {
                encoded.push(FORMAT_VERSION_V2);
                encoded.push(NONCE_BYTES as u8);
                encoded.extend_from_slice(payload_nonce);
                encoded.push(KEY_COMMITMENT_BYTES as u8);
                encoded.extend_from_slice(key_commitment);
            }
        }
        debug_assert_eq!(
            encoded.len() - start,
            self.encoded_len(),
            "descriptor length must match the bytes appended"
        );
    }
}

impl WrappedKey {
    /// Encodes this wrapper without duplicating the descriptor's format version.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let reserved = self.encoded_len();
        let mut encoded = Vec::with_capacity(reserved);
        self.encode_into(&mut encoded);
        debug_assert_eq!(
            encoded.len(),
            reserved,
            "wrapped key allocation must match its encoded length"
        );
        encoded
    }

    pub(super) fn encoded_len(&self) -> usize {
        match &self.body {
            WrappedKeyBody::V1 { key_id, .. } => V1_WRAPPED_KEY_FIXED_BYTES + key_id.as_str().len(),
            WrappedKeyBody::V2 { key_id, .. } => V2_WRAPPED_KEY_FIXED_BYTES + key_id.as_str().len(),
        }
    }

    pub(super) fn encode_into(&self, encoded: &mut Vec<u8>) {
        let start = encoded.len();
        match &self.body {
            WrappedKeyBody::V1 {
                key_id,
                nonce,
                encrypted_data_key,
            } => {
                let key_id = key_id.as_str().as_bytes();
                encoded.push(u8::try_from(key_id.len()).expect("validated key ID fits u8"));
                encoded.extend_from_slice(key_id);
                encoded.push(NONCE_BYTES as u8);
                encoded.extend_from_slice(nonce);
                encoded.extend_from_slice(&(WRAPPED_DATA_KEY_BYTES as u16).to_be_bytes());
                encoded.extend_from_slice(encrypted_data_key);
            }
            WrappedKeyBody::V2 {
                key_id,
                salt,
                nonce,
                encrypted_data_key,
            } => {
                let key_id = key_id.as_str().as_bytes();
                encoded.push(u8::try_from(key_id.len()).expect("validated key ID fits u8"));
                encoded.extend_from_slice(key_id);
                encoded.push(WRAPPING_SALT_BYTES as u8);
                encoded.extend_from_slice(salt);
                encoded.push(NONCE_BYTES as u8);
                encoded.extend_from_slice(nonce);
                encoded.extend_from_slice(&(WRAPPED_DATA_KEY_BYTES as u16).to_be_bytes());
                encoded.extend_from_slice(encrypted_data_key);
            }
        }
        debug_assert_eq!(
            encoded.len() - start,
            self.encoded_len(),
            "wrapped key length must match the bytes appended"
        );
    }
}

impl Envelope {
    /// Encodes the complete canonical envelope header.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let reserved = self.encoded_len();
        let mut encoded = Vec::with_capacity(reserved);
        self.encode_into(&mut encoded);
        debug_assert_eq!(
            encoded.len(),
            reserved,
            "envelope allocation must match its encoded length"
        );
        encoded
    }

    pub(super) fn encoded_len(&self) -> usize {
        ENVELOPE_OUTER_FIXED_BYTES + self.descriptor.encoded_len() + self.wrapped_key.encoded_len()
    }

    pub(super) fn encode_into(&self, encoded: &mut Vec<u8>) {
        let start = encoded.len();
        encoded.extend_from_slice(ENVELOPE_MAGIC);
        encoded.extend_from_slice(&length_prefix(self.descriptor.encoded_len()));
        self.descriptor.encode_into(encoded);
        encoded.extend_from_slice(&length_prefix(self.wrapped_key.encoded_len()));
        self.wrapped_key.encode_into(encoded);
        debug_assert_eq!(
            encoded.len() - start,
            self.encoded_len(),
            "header length prefix must match the bytes appended"
        );
        debug_assert!(
            encoded.len() - start <= MAX_ENVELOPE_BYTES,
            "encoded header exceeds the envelope limit"
        );
    }
}

impl SealedPayload {
    /// Encodes the envelope and body into one canonical portable value.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let envelope_len = self.envelope.encoded_len();
        let body_length =
            u32::try_from(self.ciphertext.len()).expect("validated ciphertext body fits u32");
        let reserved = self.encoded_len();
        let mut encoded = Vec::with_capacity(reserved);
        encoded.extend_from_slice(SEALED_MAGIC);
        encoded.extend_from_slice(&length_prefix(envelope_len));
        self.envelope.encode_into(&mut encoded);
        encoded.extend_from_slice(&body_length.to_be_bytes());
        encoded.extend_from_slice(&self.ciphertext);
        debug_assert_eq!(
            encoded.len(),
            reserved,
            "sealed payload allocation must match its encoded length"
        );
        encoded
    }

    pub(super) fn encoded_len(&self) -> usize {
        SEALED_PAYLOAD_FIXED_BYTES + self.envelope.encoded_len() + self.ciphertext.len()
    }
}

fn length_prefix(len: usize) -> [u8; 2] {
    u16::try_from(len)
        .expect("validated encoding component fits u16")
        .to_be_bytes()
}
