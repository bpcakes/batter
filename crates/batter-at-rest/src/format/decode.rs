use std::str;

use super::{
    ContentDescriptor, DescriptorBody, FormatVersion, WRAPPED_DATA_KEY_BYTES, WrappedKey,
    WrappedKeyBody,
};
use crate::{
    Error, KEY_COMMITMENT_BYTES, MAX_BODY_BYTES, NONCE_BYTES, TAG_BYTES, WRAPPING_SALT_BYTES,
    key::KeyId,
};

pub(super) fn decode_descriptor(bytes: &[u8]) -> Result<ContentDescriptor, Error> {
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

pub(super) fn decode_wrapped_key(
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

pub(super) fn validate_body(ciphertext: &[u8]) -> Result<(), Error> {
    validate_body_length(ciphertext.len())
}

pub(super) fn validate_body_length(length: usize) -> Result<(), Error> {
    if !(TAG_BYTES..=MAX_BODY_BYTES).contains(&length) {
        return Err(Error::MalformedEncoding);
    }
    Ok(())
}

pub(super) struct Decoder<'a> {
    remaining: &'a [u8],
}

impl<'a> Decoder<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    pub(super) fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    pub(super) fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    pub(super) fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.take(N)?
            .try_into()
            .map_err(|_| Error::MalformedEncoding)
    }

    pub(super) fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        if length > self.remaining.len() {
            return Err(Error::MalformedEncoding);
        }
        let (value, remaining) = self.remaining.split_at(length);
        self.remaining = remaining;
        Ok(value)
    }

    pub(super) fn magic(&mut self, expected: &[u8]) -> Result<(), Error> {
        if self.take(expected.len())? != expected {
            return Err(Error::MalformedEncoding);
        }
        Ok(())
    }

    pub(super) fn decode_length_prefixed_u16<T>(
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

    pub(super) fn finish(self) -> Result<(), Error> {
        if !self.remaining.is_empty() {
            return Err(Error::TrailingData);
        }
        Ok(())
    }
}
