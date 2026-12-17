use super::{
    ContentDescriptor, DESCRIPTOR_BYTES, ENVELOPE_MAGIC, Envelope, MAX_ENVELOPE_BYTES, NONCE_BYTES,
    SEALED_MAGIC, SealedPayload, WRAPPED_DATA_KEY_BYTES, WrappedKey,
};
use crate::MAX_KEY_ID_BYTES;

const WRAPPED_KEY_FIXED_BYTES: usize = 1 + 1 + NONCE_BYTES + 2 + WRAPPED_DATA_KEY_BYTES;
const ENVELOPE_PREFIX_BYTES: usize = 4 + 2 + DESCRIPTOR_BYTES + 2;
const SEALED_PAYLOAD_FIXED_BYTES: usize = 4 + 2 + 4;
pub(super) const MAX_CANONICAL_ENVELOPE_BYTES: usize =
    ENVELOPE_PREFIX_BYTES + WRAPPED_KEY_FIXED_BYTES + MAX_KEY_ID_BYTES;
const _: () = assert!(
    MAX_CANONICAL_ENVELOPE_BYTES <= MAX_ENVELOPE_BYTES,
    "the largest canonical header must fit the envelope limit"
);

impl ContentDescriptor {
    /// Encodes the descriptor as exactly 14 canonical bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; DESCRIPTOR_BYTES] {
        let mut encoded = [0_u8; DESCRIPTOR_BYTES];
        encoded[0] = self.format_version;
        encoded[1] = NONCE_BYTES as u8;
        encoded[2..].copy_from_slice(&self.payload_nonce);
        encoded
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
        WRAPPED_KEY_FIXED_BYTES + self.key_id.as_str().len()
    }

    pub(super) fn encode_into(&self, encoded: &mut Vec<u8>) {
        let start = encoded.len();
        let key_id = self.key_id.as_str().as_bytes();
        encoded.push(u8::try_from(key_id.len()).expect("validated key ID fits u8"));
        encoded.extend_from_slice(key_id);
        encoded.push(NONCE_BYTES as u8);
        encoded.extend_from_slice(&self.nonce);
        encoded.extend_from_slice(&(WRAPPED_DATA_KEY_BYTES as u16).to_be_bytes());
        encoded.extend_from_slice(&self.encrypted_data_key);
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
        ENVELOPE_PREFIX_BYTES + self.wrapped_key.encoded_len()
    }

    pub(super) fn encode_into(&self, encoded: &mut Vec<u8>) {
        let start = encoded.len();
        encoded.extend_from_slice(ENVELOPE_MAGIC);
        encoded.extend_from_slice(&length_prefix(DESCRIPTOR_BYTES));
        encoded.extend_from_slice(&self.descriptor.encode());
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
