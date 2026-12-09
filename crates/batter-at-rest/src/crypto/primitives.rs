use aes_gcm::{Aes256Gcm, KeyInit, aead::AeadInOut};
use hkdf::Hkdf;
use sha2::{Sha256, Sha384};
use zeroize::Zeroizing;

use crate::{
    ContentDescriptor, Context, Error, FORMAT_VERSION_V1, FORMAT_VERSION_V2, KEY_COMMITMENT_BYTES,
    KeyId, NONCE_BYTES, SECRET_KEY_BYTES, TAG_BYTES, WRAPPING_SALT_BYTES,
    format::WRAPPED_DATA_KEY_BYTES, key::SecretKey,
};

const V1_HKDF_SALT: &[u8] = b"at-rest:envelope:v1:wrapping-key:salt";
const V2_WRAPPING_SALT_PREFIX: &[u8] = b"at-rest:envelope:v2:wrapping-key:salt";
const V2_PAYLOAD_SALT_PREFIX: &[u8] = b"at-rest:envelope:v2:payload:salt";
const AAD_MAGIC: &[u8; 4] = b"ATRA";
const HKDF_MAGIC: &[u8; 4] = b"ATRK";
const PAYLOAD_ROLE: u8 = 1;
const WRAPPING_ROLE: u8 = 2;
const HKDF_WRAPPING_ROLE: u8 = 3;
const HKDF_PAYLOAD_KEY_ROLE: u8 = 4;
const HKDF_PAYLOAD_COMMITMENT_ROLE: u8 = 5;

const V2_WRAPPING_HKDF_SALT_BYTES: usize = V2_WRAPPING_SALT_PREFIX.len() + WRAPPING_SALT_BYTES;
const V2_PAYLOAD_HKDF_SALT_BYTES: usize = V2_PAYLOAD_SALT_PREFIX.len() + NONCE_BYTES;

pub(crate) fn derive_v1_wrapping_key(
    master_key: &SecretKey,
    context: &Context,
) -> Result<Zeroizing<[u8; SECRET_KEY_BYTES]>, Error> {
    let hkdf = Hkdf::<Sha256>::new(Some(V1_HKDF_SALT), master_key.as_bytes());
    let mut info = Zeroizing::new(Vec::with_capacity(64));
    info.extend_from_slice(HKDF_MAGIC);
    info.extend_from_slice(&[FORMAT_VERSION_V1, HKDF_WRAPPING_ROLE]);
    push_frame(&mut info, context.namespace());
    push_frame(&mut info, context.purpose());

    let mut key = Zeroizing::new([0_u8; SECRET_KEY_BYTES]);
    hkdf.expand(&info, &mut key[..])
        .map_err(|_| Error::CryptographicFailure)?;
    Ok(key)
}

pub(crate) fn derive_v2_wrapping_key(
    master_key: &SecretKey,
    wrapping_salt: &[u8; WRAPPING_SALT_BYTES],
    context: &Context,
) -> Result<Zeroizing<[u8; SECRET_KEY_BYTES]>, Error> {
    let mut salt = [0_u8; V2_WRAPPING_HKDF_SALT_BYTES];
    salt[..V2_WRAPPING_SALT_PREFIX.len()].copy_from_slice(V2_WRAPPING_SALT_PREFIX);
    salt[V2_WRAPPING_SALT_PREFIX.len()..].copy_from_slice(wrapping_salt);

    let hkdf = Hkdf::<Sha384>::new(Some(&salt), master_key.as_bytes());
    let mut info = Zeroizing::new(Vec::with_capacity(64));
    info.extend_from_slice(HKDF_MAGIC);
    info.extend_from_slice(&[FORMAT_VERSION_V2, HKDF_WRAPPING_ROLE]);
    push_frame(&mut info, context.namespace());
    push_frame(&mut info, context.purpose());

    let mut key = Zeroizing::new([0_u8; SECRET_KEY_BYTES]);
    hkdf.expand(&info, &mut key[..])
        .map_err(|_| Error::CryptographicFailure)?;
    Ok(key)
}

pub(crate) fn derive_v2_payload_keys(
    data_key: &[u8; SECRET_KEY_BYTES],
    payload_nonce: &[u8; NONCE_BYTES],
    context: &Context,
) -> Result<
    (
        Zeroizing<[u8; SECRET_KEY_BYTES]>,
        [u8; KEY_COMMITMENT_BYTES],
    ),
    Error,
> {
    let mut salt = [0_u8; V2_PAYLOAD_HKDF_SALT_BYTES];
    salt[..V2_PAYLOAD_SALT_PREFIX.len()].copy_from_slice(V2_PAYLOAD_SALT_PREFIX);
    salt[V2_PAYLOAD_SALT_PREFIX.len()..].copy_from_slice(payload_nonce);

    let hkdf = Hkdf::<Sha384>::new(Some(&salt), data_key);
    let mut info = Zeroizing::new(Vec::with_capacity(8 + context.encoded().len()));
    info.extend_from_slice(HKDF_MAGIC);
    info.extend_from_slice(&[FORMAT_VERSION_V2, HKDF_PAYLOAD_KEY_ROLE]);
    push_frame(&mut info, context.encoded());

    let mut payload_enc_key = Zeroizing::new([0_u8; SECRET_KEY_BYTES]);
    hkdf.expand(&info, &mut payload_enc_key[..])
        .map_err(|_| Error::CryptographicFailure)?;

    info[5] = HKDF_PAYLOAD_COMMITMENT_ROLE;
    let mut key_commitment = [0_u8; KEY_COMMITMENT_BYTES];
    hkdf.expand(&info, &mut key_commitment[..])
        .map_err(|_| Error::CryptographicFailure)?;

    Ok((payload_enc_key, key_commitment))
}

pub(crate) fn payload_aad(context: &Context, descriptor: &ContentDescriptor) -> Zeroizing<Vec<u8>> {
    let mut aad = Zeroizing::new(Vec::with_capacity(8 + context.encoded().len()));
    aad.extend_from_slice(AAD_MAGIC);
    aad.extend_from_slice(&[PAYLOAD_ROLE, descriptor.format_version().as_u8()]);
    push_frame(&mut aad, context.encoded());
    aad
}

pub(crate) fn v1_wrapping_aad(
    context: &Context,
    descriptor: &ContentDescriptor,
    key_id: &KeyId,
) -> Zeroizing<Vec<u8>> {
    let mut aad = Zeroizing::new(Vec::with_capacity(
        24 + key_id.as_str().len() + context.encoded().len(),
    ));
    aad.extend_from_slice(AAD_MAGIC);
    aad.extend_from_slice(&[WRAPPING_ROLE, FORMAT_VERSION_V1]);
    push_frame(&mut aad, key_id.as_str().as_bytes());
    push_frame(&mut aad, descriptor.payload_nonce());
    push_frame(&mut aad, context.encoded());
    aad
}

pub(crate) fn v2_wrapping_aad(
    context: &Context,
    descriptor: &ContentDescriptor,
    key_id: &KeyId,
    wrapping_salt: &[u8; WRAPPING_SALT_BYTES],
) -> Zeroizing<Vec<u8>> {
    let descriptor_bytes = descriptor.encode();
    let mut aad = Zeroizing::new(Vec::with_capacity(
        14 + key_id.as_str().len()
            + wrapping_salt.len()
            + descriptor_bytes.len()
            + context.encoded().len(),
    ));
    aad.extend_from_slice(AAD_MAGIC);
    aad.extend_from_slice(&[WRAPPING_ROLE, FORMAT_VERSION_V2]);
    push_frame(&mut aad, key_id.as_str().as_bytes());
    push_frame(&mut aad, wrapping_salt);
    push_frame(&mut aad, &descriptor_bytes);
    push_frame(&mut aad, context.encoded());
    aad
}

fn push_frame(target: &mut Vec<u8>, bytes: &[u8]) {
    let length = u16::try_from(bytes.len()).expect("validated AAD component fits u16");
    target.extend_from_slice(&length.to_be_bytes());
    target.extend_from_slice(bytes);
}

fn cipher(key: &[u8; SECRET_KEY_BYTES]) -> Result<Aes256Gcm, Error> {
    Aes256Gcm::new_from_slice(key).map_err(|_| Error::CryptographicFailure)
}

/// Variable-size payload encryption: the ciphertext body and its appended tag
/// are returned in one heap buffer that the caller owns.
pub(crate) fn encrypt_bytes(
    key: &[u8; SECRET_KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, Error> {
    let cipher = cipher(key)?;
    let capacity = plaintext
        .len()
        .checked_add(TAG_BYTES)
        .ok_or(Error::CryptographicFailure)?;
    let mut encrypted = Zeroizing::new(Vec::with_capacity(capacity));
    encrypted.extend_from_slice(plaintext);
    let tag = cipher
        .encrypt_inout_detached(nonce.into(), aad, encrypted.as_mut_slice().into())
        .map_err(|_| Error::CryptographicFailure)?;
    encrypted.extend_from_slice(&tag);
    Ok(std::mem::take(&mut *encrypted))
}

pub(crate) fn decrypt_bytes(
    key: &[u8; SECRET_KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Zeroizing<Vec<u8>>, Error> {
    if ciphertext_and_tag.len() < TAG_BYTES {
        return Err(Error::AuthenticationFailed);
    }
    let split = ciphertext_and_tag.len() - TAG_BYTES;
    let (ciphertext, tag) = ciphertext_and_tag.split_at(split);
    let cipher = cipher(key)?;
    let mut plaintext = Zeroizing::new(ciphertext.to_vec());
    cipher
        .decrypt_inout_detached(
            nonce.into(),
            aad,
            plaintext.as_mut_slice().into(),
            tag.try_into().map_err(|_| Error::AuthenticationFailed)?,
        )
        .map_err(|_| Error::AuthenticationFailed)?;
    Ok(plaintext)
}

/// Fixed-size data-key wrapping: encrypts the 32 key bytes in place within a
/// zeroizing stack scratch buffer and appends the detached tag, producing the
/// same ciphertext-then-tag bytes as [`encrypt_bytes`] without a heap buffer.
pub(crate) fn encrypt_data_key(
    key: &[u8; SECRET_KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    data_key: &[u8; SECRET_KEY_BYTES],
) -> Result<[u8; WRAPPED_DATA_KEY_BYTES], Error> {
    let cipher = cipher(key)?;
    let mut wrapped = Zeroizing::new([0_u8; WRAPPED_DATA_KEY_BYTES]);
    let (body, tag_slot) = wrapped.split_at_mut(SECRET_KEY_BYTES);
    body.copy_from_slice(data_key);
    let tag = cipher
        .encrypt_inout_detached(nonce.into(), aad, body.into())
        .map_err(|_| Error::CryptographicFailure)?;
    tag_slot.copy_from_slice(&tag);
    Ok(*wrapped)
}

/// Fixed-size data-key unwrapping: authenticates and decrypts the 32 wrapped
/// key bytes in place within the zeroizing buffer that is returned, reading the
/// detached tag from the trailing 16 bytes.
pub(crate) fn decrypt_data_key(
    key: &[u8; SECRET_KEY_BYTES],
    nonce: &[u8; NONCE_BYTES],
    aad: &[u8],
    wrapped: &[u8; WRAPPED_DATA_KEY_BYTES],
) -> Result<Zeroizing<[u8; SECRET_KEY_BYTES]>, Error> {
    let (ciphertext, tag) = wrapped.split_at(SECRET_KEY_BYTES);
    let cipher = cipher(key)?;
    let mut data_key = Zeroizing::new([0_u8; SECRET_KEY_BYTES]);
    data_key.copy_from_slice(ciphertext);
    cipher
        .decrypt_inout_detached(
            nonce.into(),
            aad,
            (&mut data_key[..]).into(),
            tag.try_into().map_err(|_| Error::AuthenticationFailed)?,
        )
        .map_err(|_| Error::AuthenticationFailed)?;
    Ok(data_key)
}
