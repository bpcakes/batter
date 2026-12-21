mod primitives;

use zeroize::Zeroizing;

use crate::{
    ContentDescriptor, Context, Envelope, Error, FormatPolicy, Keyring, MAX_PLAINTEXT_BYTES,
    NONCE_BYTES, SECRET_KEY_BYTES, SealedPayload, SealedPayloadRef, WRAPPING_SALT_BYTES,
    WrappedKey, constant_time_eq,
    format::{DescriptorBody, WrappedKeyBody},
};

use primitives::{
    decrypt_bytes, decrypt_data_key, derive_v1_wrapping_key, derive_v2_payload_keys,
    derive_v2_wrapping_key, encrypt_bytes, encrypt_data_key, payload_aad, v1_wrapping_aad,
    v2_wrapping_aad,
};

impl Keyring {
    /// Seals bounded bytes under the current wrapping key, explicit context, and [`FormatPolicy`].
    /// `V2Only` and `MigrateReadV1SealV2` seal v2; `MigrateReadV2SealV1` seals v1.
    pub fn seal(&self, context: &Context, plaintext: &[u8]) -> Result<SealedPayload, Error> {
        let mut random = SystemRandom;
        self.seal_with_random(context, plaintext, &mut random)
    }

    /// Authenticates and opens a borrowed header/body view under `context` and [`FormatPolicy`].
    /// Returns plaintext only after wrapper, v2 key-commitment, and body authentication succeed.
    ///
    /// # Errors
    ///
    /// Under [`FormatPolicy::V2Only`], v1 headers fail with [`Error::LegacyFormatDisabled`]
    /// before key lookup or authentication.
    pub fn open(
        &self,
        context: &Context,
        sealed: SealedPayloadRef<'_>,
    ) -> Result<Zeroizing<Vec<u8>>, Error> {
        let envelope = sealed.envelope();
        let descriptor = envelope.content_descriptor();
        match (descriptor.body(), envelope.wrapped_key().body()) {
            (DescriptorBody::V1 { payload_nonce }, WrappedKeyBody::V1 { .. }) => {
                if self.policy == FormatPolicy::V2Only {
                    return Err(Error::LegacyFormatDisabled);
                }
                let data_key = self.unwrap_v1_data_key(context, envelope)?;
                let aad = payload_aad(context, descriptor);
                decrypt_bytes(&data_key, payload_nonce, &aad, sealed.ciphertext())
            }
            (
                DescriptorBody::V2 {
                    payload_nonce,
                    key_commitment,
                },
                WrappedKeyBody::V2 { .. },
            ) => {
                let data_key = self.unwrap_v2_data_key(context, envelope)?;
                let (payload_enc_key, expected_commitment) =
                    derive_v2_payload_keys(&data_key, payload_nonce, context)?;
                if !constant_time_eq(key_commitment, &expected_commitment) {
                    return Err(Error::AuthenticationFailed);
                }
                let aad = payload_aad(context, descriptor);
                decrypt_bytes(&payload_enc_key, payload_nonce, &aad, sealed.ciphertext())
            }
            _ => Err(Error::VersionMismatch),
        }
    }

    /// Authenticates the wrapper (plus v2 key commitment) and returns its descriptor with a
    /// current-key wrapper (or the exact input if current) without reading the body. Persist with
    /// CAS over the full header/revision while fencing stale policies (and enforcing v1's per-key
    /// wrapper budget when rewrapping v1).
    ///
    /// # Errors
    ///
    /// Policy checks precede key lookup and authentication: v1 headers fail with
    /// [`Error::LegacyFormatDisabled`] (`V2Only`) or [`Error::LegacyFormatRequiresReseal`]
    /// (`MigrateReadV1SealV2`).
    ///
    /// ```
    /// use batter_at_rest::{
    ///     Context, Envelope, FormatPolicy, KeyId, Keyring, SealedPayloadRef, SecretKey,
    /// };
    ///
    /// let old_id = KeyId::new("old")?;
    /// let new_id = KeyId::new("new")?;
    /// let old = Keyring::new(
    ///     old_id.clone(),
    ///     [(old_id.clone(), SecretKey::from_bytes([7; 32]))],
    ///     FormatPolicy::V2Only,
    /// )?;
    /// let rotating = Keyring::new(
    ///     new_id.clone(),
    ///     [
    ///         (old_id, SecretKey::from_bytes([7; 32])),
    ///         (new_id, SecretKey::from_bytes([9; 32])),
    ///     ],
    ///     FormatPolicy::V2Only,
    /// )?;
    /// let context = Context::for_row("example", "record", b"owner", b"item", "bytes-v1")?;
    /// let original = old.seal(&context, b"payload")?;
    /// let replacement = rotating.rewrap_envelope(&context, original.envelope())?;
    /// let persisted_header = replacement.encode();
    /// let stored = Envelope::decode(&persisted_header)?;
    /// let stored_view = SealedPayloadRef::new(&stored, original.ciphertext())?;
    /// assert_eq!(rotating.open(&context, stored_view)?.as_slice(), b"payload");
    /// # Ok::<(), batter_at_rest::Error>(())
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use batter_at_rest::{Context, FormatPolicy, KeyId, Keyring, SecretKey};
    /// let id = KeyId::new("current")?;
    /// let keyring = Keyring::new(
    ///     id.clone(),
    ///     [(id, SecretKey::from_bytes([7; 32]))],
    ///     FormatPolicy::V2Only,
    /// )?;
    /// let context = Context::for_row("example", "record", b"owner", b"item", "bytes-v1")?;
    /// let first = keyring.seal(&context, b"first")?;
    /// let second = keyring.seal(&context, b"second")?;
    /// let replacement = keyring.rewrap_envelope(&context, first.envelope())?;
    /// let _wrong = second.envelope().with_wrapped_key(replacement);
    /// # Ok::<(), batter_at_rest::Error>(())
    /// ```
    pub fn rewrap_envelope(
        &self,
        context: &Context,
        envelope: &Envelope,
    ) -> Result<Envelope, Error> {
        let mut random = SystemRandom;
        self.rewrap_envelope_with_random(context, envelope, &mut random)
    }

    /// Low-level compatibility: authenticates a wrapper (plus v2 commitment) and returns only
    /// current-key replacement metadata without reading any body; prefer [`Keyring::rewrap_envelope`].
    /// Callers must preserve the exact descriptor/body, CAS over the full header, and fence stale policies.
    ///
    /// # Errors
    ///
    /// Policy checks precede key lookup and authentication: v1 headers fail with
    /// [`Error::LegacyFormatDisabled`] (`V2Only`) or [`Error::LegacyFormatRequiresReseal`]
    /// (`MigrateReadV1SealV2`).
    pub fn rewrap(&self, context: &Context, envelope: &Envelope) -> Result<WrappedKey, Error> {
        let mut random = SystemRandom;
        self.rewrap_with_random(context, envelope, &mut random)
    }

    fn rewrap_envelope_with_random<R: RandomSource>(
        &self,
        context: &Context,
        envelope: &Envelope,
        random: &mut R,
    ) -> Result<Envelope, Error> {
        let wrapped_key = self.rewrap_with_random(context, envelope, random)?;
        envelope.with_wrapped_key(wrapped_key)
    }

    fn seal_with_random<R: RandomSource>(
        &self,
        context: &Context,
        plaintext: &[u8],
        random: &mut R,
    ) -> Result<SealedPayload, Error> {
        if plaintext.len() > MAX_PLAINTEXT_BYTES {
            return Err(Error::PlaintextTooLarge);
        }

        match self.policy {
            FormatPolicy::MigrateReadV2SealV1 => {
                self.seal_v1_with_random(context, plaintext, random)
            }
            FormatPolicy::V2Only | FormatPolicy::MigrateReadV1SealV2 => {
                self.seal_v2_with_random(context, plaintext, random)
            }
        }
    }

    fn seal_v1_with_random<R: RandomSource>(
        &self,
        context: &Context,
        plaintext: &[u8],
        random: &mut R,
    ) -> Result<SealedPayload, Error> {
        let data_key = random_secret(random)?;
        let payload_nonce = random_array(random)?;
        let wrapping_nonce = random_array(random)?;
        let descriptor = ContentDescriptor::new_v1(payload_nonce);

        let body = encrypt_bytes(
            &data_key,
            descriptor.payload_nonce(),
            &payload_aad(context, &descriptor),
            plaintext,
        )?;
        let wrapped_key = self.wrap_v1_data_key(context, &descriptor, wrapping_nonce, &data_key)?;
        SealedPayload::from_parts(Envelope::from_parts(descriptor, wrapped_key)?, body)
    }

    fn seal_v2_with_random<R: RandomSource>(
        &self,
        context: &Context,
        plaintext: &[u8],
        random: &mut R,
    ) -> Result<SealedPayload, Error> {
        let data_key = random_secret(random)?;
        let payload_nonce = random_array(random)?;
        let wrapping_salt = random_array(random)?;
        let wrapping_nonce = random_array(random)?;

        let (payload_enc_key, key_commitment) =
            derive_v2_payload_keys(&data_key, &payload_nonce, context)?;
        let descriptor = ContentDescriptor::new_v2(payload_nonce, key_commitment);

        let body = encrypt_bytes(
            &payload_enc_key,
            descriptor.payload_nonce(),
            &payload_aad(context, &descriptor),
            plaintext,
        )?;
        let wrapped_key = self.wrap_v2_data_key(
            context,
            &descriptor,
            wrapping_salt,
            wrapping_nonce,
            &data_key,
        )?;
        SealedPayload::from_parts(Envelope::from_parts(descriptor, wrapped_key)?, body)
    }

    fn rewrap_with_random<R: RandomSource>(
        &self,
        context: &Context,
        envelope: &Envelope,
        random: &mut R,
    ) -> Result<WrappedKey, Error> {
        match (
            envelope.content_descriptor().body(),
            envelope.wrapped_key().body(),
        ) {
            (DescriptorBody::V1 { .. }, WrappedKeyBody::V1 { .. }) => {
                match self.policy {
                    FormatPolicy::V2Only => return Err(Error::LegacyFormatDisabled),
                    FormatPolicy::MigrateReadV1SealV2 => {
                        return Err(Error::LegacyFormatRequiresReseal);
                    }
                    FormatPolicy::MigrateReadV2SealV1 => {}
                }
                let data_key = self.unwrap_v1_data_key(context, envelope)?;
                if envelope.wrapped_key().key_id() == &self.current_id {
                    return Ok(envelope.wrapped_key().clone());
                }
                let wrapping_nonce = random_array(random)?;
                self.wrap_v1_data_key(
                    context,
                    envelope.content_descriptor(),
                    wrapping_nonce,
                    &data_key,
                )
            }
            (
                DescriptorBody::V2 {
                    payload_nonce,
                    key_commitment,
                },
                WrappedKeyBody::V2 { .. },
            ) => {
                let data_key = self.unwrap_v2_data_key(context, envelope)?;
                let (_, expected_commitment) =
                    derive_v2_payload_keys(&data_key, payload_nonce, context)?;
                if !constant_time_eq(key_commitment, &expected_commitment) {
                    return Err(Error::AuthenticationFailed);
                }
                if envelope.wrapped_key().key_id() == &self.current_id {
                    return Ok(envelope.wrapped_key().clone());
                }
                let wrapping_salt = random_array(random)?;
                let wrapping_nonce = random_array(random)?;
                self.wrap_v2_data_key(
                    context,
                    envelope.content_descriptor(),
                    wrapping_salt,
                    wrapping_nonce,
                    &data_key,
                )
            }
            _ => Err(Error::VersionMismatch),
        }
    }

    fn wrap_v1_data_key(
        &self,
        context: &Context,
        descriptor: &ContentDescriptor,
        wrapping_nonce: [u8; NONCE_BYTES],
        data_key: &[u8; SECRET_KEY_BYTES],
    ) -> Result<WrappedKey, Error> {
        let wrapping_key = derive_v1_wrapping_key(self.current_key()?, context)?;
        let aad = v1_wrapping_aad(context, descriptor, &self.current_id);
        let encrypted_data_key = encrypt_data_key(&wrapping_key, &wrapping_nonce, &aad, data_key)?;
        Ok(WrappedKey::new_v1(
            self.current_id.clone(),
            wrapping_nonce,
            encrypted_data_key,
        ))
    }

    fn wrap_v2_data_key(
        &self,
        context: &Context,
        descriptor: &ContentDescriptor,
        wrapping_salt: [u8; WRAPPING_SALT_BYTES],
        wrapping_nonce: [u8; NONCE_BYTES],
        data_key: &[u8; SECRET_KEY_BYTES],
    ) -> Result<WrappedKey, Error> {
        let wrapping_key = derive_v2_wrapping_key(self.current_key()?, &wrapping_salt, context)?;
        let aad = v2_wrapping_aad(context, descriptor, &self.current_id, &wrapping_salt);
        let encrypted_data_key = encrypt_data_key(&wrapping_key, &wrapping_nonce, &aad, data_key)?;
        Ok(WrappedKey::new_v2(
            self.current_id.clone(),
            wrapping_salt,
            wrapping_nonce,
            encrypted_data_key,
        ))
    }

    fn unwrap_v1_data_key(
        &self,
        context: &Context,
        envelope: &Envelope,
    ) -> Result<Zeroizing<[u8; SECRET_KEY_BYTES]>, Error> {
        let WrappedKeyBody::V1 {
            key_id,
            nonce,
            encrypted_data_key,
        } = envelope.wrapped_key().body()
        else {
            return Err(Error::VersionMismatch);
        };
        let master_key = self.key(key_id)?;
        let wrapping_key = derive_v1_wrapping_key(master_key, context)?;
        let aad = v1_wrapping_aad(context, envelope.content_descriptor(), key_id);
        decrypt_data_key(&wrapping_key, nonce, &aad, encrypted_data_key)
    }

    fn unwrap_v2_data_key(
        &self,
        context: &Context,
        envelope: &Envelope,
    ) -> Result<Zeroizing<[u8; SECRET_KEY_BYTES]>, Error> {
        let WrappedKeyBody::V2 {
            key_id,
            salt,
            nonce,
            encrypted_data_key,
        } = envelope.wrapped_key().body()
        else {
            return Err(Error::VersionMismatch);
        };
        let master_key = self.key(key_id)?;
        let wrapping_key = derive_v2_wrapping_key(master_key, salt, context)?;
        let aad = v2_wrapping_aad(context, envelope.content_descriptor(), key_id, salt);
        decrypt_data_key(&wrapping_key, nonce, &aad, encrypted_data_key)
    }
}

trait RandomSource {
    fn fill(&mut self, destination: &mut [u8]) -> Result<(), Error>;
}

struct SystemRandom;

impl RandomSource for SystemRandom {
    fn fill(&mut self, destination: &mut [u8]) -> Result<(), Error> {
        getrandom::fill(destination).map_err(|_| Error::RandomnessUnavailable)
    }
}

fn random_secret<R: RandomSource>(
    random: &mut R,
) -> Result<Zeroizing<[u8; SECRET_KEY_BYTES]>, Error> {
    let mut bytes = Zeroizing::new([0_u8; SECRET_KEY_BYTES]);
    random.fill(&mut bytes[..])?;
    Ok(bytes)
}

fn random_array<R: RandomSource, const N: usize>(random: &mut R) -> Result<[u8; N], Error> {
    let mut bytes = [0_u8; N];
    random.fill(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests;
