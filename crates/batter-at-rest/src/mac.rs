use std::{fmt, sync::Arc};

use ctutils::CtEq;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{Error, MAC_BYTES};

type HmacSha256 = Hmac<Sha256>;

/// Compares equal-length byte slices without content-dependent short-circuiting, suitable for
/// fixed-length, domain-separated digests. Returns `false` immediately on length mismatch;
/// lengths are not hidden and timing relies on `ctutils::CtEq`. Prefer [`MacKey::verify`]
/// or [`MacKey::verify_segments`] for keyed authentication tags.
///
/// ```
/// use batter_at_rest::constant_time_eq;
///
/// let expected = [0x4a_u8; 32];
/// let matching = [0x4a_u8; 32];
/// let mismatch = [0x4b_u8; 32];
///
/// assert!(constant_time_eq(&expected, &matching));
/// assert!(!constant_time_eq(&expected, &mismatch));
/// assert!(!constant_time_eq(&expected, &expected[..31]));
/// ```
///
/// ```compile_fail
/// use batter_at_rest::constant_time_eq;
///
/// #[deny(unused_must_use)]
/// fn invalid(left: &[u8], right: &[u8]) {
///     constant_time_eq(left, right);
/// }
/// ```
///
/// ```compile_fail,E0308
/// use batter_at_rest::constant_time_eq;
///
/// let _ = constant_time_eq("deadbeef", &[0xde, 0xad, 0xbe, 0xef]);
/// ```
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.ct_eq(right).to_bool()
}

/// An opaque, zeroizing HMAC-SHA256 key; clones share the underlying allocation.
/// Imports raw key material verbatim; call [`Self::derive_hkdf`] for key derivation.
#[derive(Clone)]
pub struct MacKey {
    bytes: Arc<Zeroizing<[u8; MAC_BYTES]>>,
}

impl MacKey {
    /// Takes ownership of exact-size, final HMAC-SHA256 key material.
    #[must_use]
    pub fn from_bytes(bytes: [u8; MAC_BYTES]) -> Self {
        Self::from_zeroizing(Zeroizing::new(bytes))
    }

    /// Copies exact-size, final key material into owned, zeroizing storage without derivation.
    /// Caller remains responsible for clearing the input slice.
    pub fn try_from_slice(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != MAC_BYTES {
            return Err(Error::InvalidMacKey);
        }
        let mut owned = Zeroizing::new([0_u8; MAC_BYTES]);
        owned.copy_from_slice(bytes);
        Ok(Self::from_zeroizing(owned))
    }

    /// Derives a 32-byte HMAC key with HKDF-SHA256 using `salt` and `info` verbatim.
    /// Returns [`Error::InvalidMacKey`] if `input_key_material` is empty; callers must supply
    /// high-entropy input and distinct domain-separating `info` values per derived key.
    ///
    /// ```
    /// use batter_at_rest::{Error, MacKey};
    ///
    /// let key = MacKey::derive_hkdf(
    ///     b"example-high-entropy-ikm-bytes!!",
    ///     Some(b"example-salt"),
    ///     b"example:identity-mac:v1",
    /// )?;
    /// let tag = key.sign(b"message");
    /// key.verify(b"message", &tag)?;
    ///
    /// assert_eq!(
    ///     MacKey::derive_hkdf(b"", None, b"example:identity-mac:v1").err(),
    ///     Some(Error::InvalidMacKey)
    /// );
    /// # Ok::<(), Error>(())
    /// ```
    pub fn derive_hkdf(
        input_key_material: &[u8],
        salt: Option<&[u8]>,
        info: &[u8],
    ) -> Result<Self, Error> {
        if input_key_material.is_empty() {
            return Err(Error::InvalidMacKey);
        }
        let hkdf = Hkdf::<Sha256>::new(salt, input_key_material);
        let mut bytes = Zeroizing::new([0_u8; MAC_BYTES]);
        hkdf.expand(info, &mut bytes[..])
            .map_err(|_| Error::CryptographicFailure)?;
        Ok(Self::from_zeroizing(bytes))
    }

    /// Computes HMAC-SHA256 over one byte string.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> [u8; MAC_BYTES] {
        self.sign_segments([message])
    }

    /// Computes HMAC-SHA256 over the exact concatenation of `segments`.
    /// Segment boundaries are not encoded; include canonical framing bytes to prevent collisions.
    ///
    /// ```
    /// use batter_at_rest::{Error, MacKey};
    ///
    /// let key = MacKey::from_bytes([9_u8; 32]);
    /// let purpose = b"purpose";
    /// let message = b"message";
    /// let purpose_len = u32::try_from(purpose.len())?.to_be_bytes();
    /// let message_len = u32::try_from(message.len())?.to_be_bytes();
    /// let framed = [
    ///     purpose_len.as_slice(),
    ///     purpose.as_slice(),
    ///     message_len.as_slice(),
    ///     message.as_slice(),
    /// ];
    ///
    /// let tag = key.sign_segments(framed);
    /// key.verify_segments(framed, &tag)?;
    /// assert_eq!(
    ///     key.verify_segments(
    ///         [
    ///             3_u32.to_be_bytes().as_slice(),
    ///             b"pur",
    ///             11_u32.to_be_bytes().as_slice(),
    ///             b"posemessage",
    ///         ],
    ///         &tag,
    ///     ),
    ///     Err(Error::AuthenticationFailed)
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn sign_segments<'a, I>(&self, segments: I) -> [u8; MAC_BYTES]
    where
        I: IntoIterator<Item = &'a [u8]>,
    {
        let mut mac = self.computation();
        for segment in segments {
            mac.update(segment);
        }
        let output = mac.finalize().into_bytes();
        let mut tag = [0_u8; MAC_BYTES];
        tag.copy_from_slice(&output);
        tag
    }

    /// Verifies an HMAC-SHA256 tag for one byte string in constant time.
    pub fn verify(&self, message: &[u8], expected: &[u8]) -> Result<(), Error> {
        self.verify_segments([message], expected)
    }

    /// Verifies an HMAC-SHA256 tag in constant time over the exact concatenation of `segments`.
    /// Supply the exact canonical framing segments used with [`Self::sign_segments`].
    pub fn verify_segments<'a, I>(&self, segments: I, expected: &[u8]) -> Result<(), Error>
    where
        I: IntoIterator<Item = &'a [u8]>,
    {
        let mut mac = self.computation();
        for segment in segments {
            mac.update(segment);
        }
        mac.verify_slice(expected)
            .map_err(|_| Error::AuthenticationFailed)
    }

    fn computation(&self) -> HmacSha256 {
        <HmacSha256 as KeyInit>::new_from_slice(self.bytes.as_ref().as_ref())
            .expect("HMAC accepts keys of any size")
    }

    fn from_zeroizing(bytes: Zeroizing<[u8; MAC_BYTES]>) -> Self {
        Self {
            bytes: Arc::new(bytes),
        }
    }
}

impl fmt::Debug for MacKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MacKey(<redacted>)")
    }
}

#[cfg(test)]
mod tests;
