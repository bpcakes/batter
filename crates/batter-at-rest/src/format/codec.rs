use std::str;

use crate::{
    Error, KEY_COMMITMENT_BYTES, MAX_BODY_BYTES, MAX_KEY_ID_BYTES, NONCE_BYTES, SECRET_KEY_BYTES,
    TAG_BYTES, WRAPPING_SALT_BYTES,
    format::{
        ContentDescriptor, DescriptorBody, FormatVersion, WRAPPED_DATA_KEY_BYTES, WrappedKey,
        WrappedKeyBody,
    },
    key::KeyId,
};

pub(crate) const V1_DESCRIPTOR_BYTES: usize = 2 + NONCE_BYTES;
pub(crate) const V2_DESCRIPTOR_BYTES: usize = 2 + NONCE_BYTES + 1 + KEY_COMMITMENT_BYTES;
pub(crate) const MAX_V1_WRAPPED_KEY_BYTES: usize =
    1 + MAX_KEY_ID_BYTES + 1 + NONCE_BYTES + 2 + WRAPPED_DATA_KEY_BYTES;
pub(crate) const MAX_V2_WRAPPED_KEY_BYTES: usize =
    1 + MAX_KEY_ID_BYTES + 1 + WRAPPING_SALT_BYTES + 1 + NONCE_BYTES + 2 + WRAPPED_DATA_KEY_BYTES;

pub(crate) fn decode_descriptor(bytes: &[u8]) -> Result<ContentDescriptor, Error> {
    let mut decoder = Decoder::new(bytes);
    let version = FormatVersion::from_u8(decoder.byte()?)?;
    if usize::from(decoder.byte()?) != NONCE_BYTES {
        return Err(Error::MalformedEncoding);
    }
    let payload_nonce = decoder.array()?;
    let body = match version {
        FormatVersion::V1 => DescriptorBody::V1 { payload_nonce },
        FormatVersion::V2 => {
            if usize::from(decoder.byte()?) != KEY_COMMITMENT_BYTES {
                return Err(Error::MalformedEncoding);
            }
            let key_commitment = decoder.array()?;
            DescriptorBody::V2 {
                payload_nonce,
                key_commitment,
            }
        }
    };
    decoder.finish()?;
    Ok(ContentDescriptor::from_body(body))
}

pub(crate) fn encode_descriptor(body: &DescriptorBody) -> Vec<u8> {
    match body {
        DescriptorBody::V1 { payload_nonce } => {
            let mut encoded = Vec::with_capacity(V1_DESCRIPTOR_BYTES);
            encoded.push(FormatVersion::V1.as_u8());
            encoded.push(NONCE_BYTES as u8);
            encoded.extend_from_slice(payload_nonce);
            encoded
        }
        DescriptorBody::V2 {
            payload_nonce,
            key_commitment,
        } => {
            let mut encoded = Vec::with_capacity(V2_DESCRIPTOR_BYTES);
            encoded.push(FormatVersion::V2.as_u8());
            encoded.push(NONCE_BYTES as u8);
            encoded.extend_from_slice(payload_nonce);
            encoded.push(KEY_COMMITMENT_BYTES as u8);
            encoded.extend_from_slice(key_commitment);
            encoded
        }
    }
}

pub(crate) fn decode_wrapped_key(
    version: FormatVersion,
    bytes: &[u8],
) -> Result<WrappedKey, Error> {
    let mut decoder = Decoder::new(bytes);
    let key_id_length = usize::from(decoder.byte()?);
    let key_id_bytes = decoder.take(key_id_length)?;
    let key_id = KeyId::new(str::from_utf8(key_id_bytes).map_err(|_| Error::InvalidKeyId)?)?;
    let body = match version {
        FormatVersion::V1 => {
            if usize::from(decoder.byte()?) != NONCE_BYTES {
                return Err(Error::MalformedEncoding);
            }
            let nonce = decoder.array()?;
            if usize::from(decoder.u16()?) != WRAPPED_DATA_KEY_BYTES {
                return Err(Error::MalformedEncoding);
            }
            let encrypted_data_key = decoder.array()?;
            WrappedKeyBody::V1 {
                key_id,
                nonce,
                encrypted_data_key,
            }
        }
        FormatVersion::V2 => {
            if usize::from(decoder.byte()?) != WRAPPING_SALT_BYTES {
                return Err(Error::MalformedEncoding);
            }
            let salt = decoder.array()?;
            if usize::from(decoder.byte()?) != NONCE_BYTES {
                return Err(Error::MalformedEncoding);
            }
            let nonce = decoder.array()?;
            if usize::from(decoder.u16()?) != WRAPPED_DATA_KEY_BYTES {
                return Err(Error::MalformedEncoding);
            }
            let encrypted_data_key = decoder.array()?;
            WrappedKeyBody::V2 {
                key_id,
                salt,
                nonce,
                encrypted_data_key,
            }
        }
    };
    decoder.finish()?;
    Ok(WrappedKey::from_body(body))
}

pub(crate) fn encode_wrapped_key(body: &WrappedKeyBody) -> Vec<u8> {
    match body {
        WrappedKeyBody::V1 {
            key_id,
            nonce,
            encrypted_data_key,
        } => {
            let key_id = key_id.as_str().as_bytes();
            let mut encoded =
                Vec::with_capacity(1 + key_id.len() + 1 + NONCE_BYTES + 2 + WRAPPED_DATA_KEY_BYTES);
            encoded.push(u8::try_from(key_id.len()).expect("validated key ID fits u8"));
            encoded.extend_from_slice(key_id);
            encoded.push(NONCE_BYTES as u8);
            encoded.extend_from_slice(nonce);
            encoded.extend_from_slice(&(WRAPPED_DATA_KEY_BYTES as u16).to_be_bytes());
            encoded.extend_from_slice(encrypted_data_key);
            encoded
        }
        WrappedKeyBody::V2 {
            key_id,
            salt,
            nonce,
            encrypted_data_key,
        } => {
            let key_id = key_id.as_str().as_bytes();
            let mut encoded = Vec::with_capacity(
                1 + key_id.len()
                    + 1
                    + WRAPPING_SALT_BYTES
                    + 1
                    + NONCE_BYTES
                    + 2
                    + WRAPPED_DATA_KEY_BYTES,
            );
            encoded.push(u8::try_from(key_id.len()).expect("validated key ID fits u8"));
            encoded.extend_from_slice(key_id);
            encoded.push(WRAPPING_SALT_BYTES as u8);
            encoded.extend_from_slice(salt);
            encoded.push(NONCE_BYTES as u8);
            encoded.extend_from_slice(nonce);
            encoded.extend_from_slice(&(WRAPPED_DATA_KEY_BYTES as u16).to_be_bytes());
            encoded.extend_from_slice(encrypted_data_key);
            encoded
        }
    }
}

pub(crate) fn validate_body(ciphertext: &[u8]) -> Result<(), Error> {
    validate_body_length(ciphertext.len())
}

pub(crate) fn validate_body_length(length: usize) -> Result<(), Error> {
    if !(TAG_BYTES..=MAX_BODY_BYTES).contains(&length) {
        return Err(Error::MalformedEncoding);
    }
    Ok(())
}

pub(crate) fn push_u16_length(target: &mut Vec<u8>, value: &[u8]) {
    let length = u16::try_from(value.len()).expect("validated encoding component fits u16");
    target.extend_from_slice(&length.to_be_bytes());
    target.extend_from_slice(value);
}

pub(crate) struct Decoder<'a> {
    remaining: &'a [u8],
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    pub(crate) fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.take(N)?
            .try_into()
            .map_err(|_| Error::MalformedEncoding)
    }

    pub(crate) fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        if length > self.remaining.len() {
            return Err(Error::MalformedEncoding);
        }
        let (value, remaining) = self.remaining.split_at(length);
        self.remaining = remaining;
        Ok(value)
    }

    pub(crate) fn magic(&mut self, expected: &[u8]) -> Result<(), Error> {
        if self.take(expected.len())? != expected {
            return Err(Error::MalformedEncoding);
        }
        Ok(())
    }

    pub(crate) fn decode_length_prefixed_u16<T>(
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

    pub(crate) fn finish(self) -> Result<(), Error> {
        if !self.remaining.is_empty() {
            return Err(Error::TrailingData);
        }
        Ok(())
    }
}

const _: () = assert!(
    WRAPPED_DATA_KEY_BYTES == SECRET_KEY_BYTES + TAG_BYTES,
    "wrapped data key is ciphertext plus GCM tag"
);
