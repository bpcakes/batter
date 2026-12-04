use std::{fmt, sync::Arc};

use ctutils::CtEq;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{Error, MAC_BYTES};

type HmacSha256 = Hmac<Sha256>;

/// Compares two byte strings for equality without short-circuiting on content mismatches.
///
/// Use this function to compare fixed-length, domain-separated digests (such as
/// stored SHA-256 outputs of high-entropy secrets) when no HMAC key is involved.
/// It delegates to the same `ctutils` slice comparison (`ctutils::CtEq`) used by
/// [`MacKey::verify`].
///
/// # Security boundary
///
/// - **Content comparison and target-dependent timing:** When
///   `left.len() == right.len()`, every chunk and remainder byte of both slices
///   is folded into the comparison without algorithmic short-circuiting on an
///   early mismatch. When `left.len() != right.len()`, this function returns
///   `false` on the length check without inspecting content bytes. Underneath
///   `ctutils`, `cmov` uses architecture-specific inline-assembly predication on
///   `aarch64`, `x86`, and `x86_64` to avoid content-dependent timing branches;
///   on other Unix targets (such as `powerpc64le`) and under Miri it uses a
///   portable best-effort backend (with inline-assembly mask helpers only on
///   `arm`, `riscv32`, and `riscv64`) that cannot guarantee branch-free code
///   generation, and final `Choice`-to-`bool` lowering remains subject to the
///   optimizer.
/// - **Not hidden (length):** Input lengths are **not** hidden. Mismatched
///   lengths return `false` immediately on `left.len() != right.len()`, and work
///   for equal-length inputs scales with `left.len()`. Comparing fixed-size
///   digests removes input-length dependence from `constant_time_eq` itself, not
///   from an enclosing request or operation that hashes or MACs a
///   variable-length secret on the observable path (whose hash/MAC computation
///   still takes time proportional to the number of input blocks).
/// - **Not keyed:** No key, hashing, or framing is applied. Prefer
///   [`MacKey::verify`] or [`MacKey::verify_segments`] when verifying keyed
///   authentication tags, and apply explicit domain separation when computing
///   unkeyed digests of high-entropy values.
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
/// Ignoring the boolean outcome fails to compile when `unused_must_use` is
/// denied, preventing callers from mistaking it for [`MacKey::verify`]:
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
/// Passing a string slice (such as hex text instead of decoded digest bytes)
/// fails to compile:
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

/// An opaque, independently owned HMAC-SHA256 key.
///
/// Imported bytes are final key material: construction never applies a hidden
/// derivation or domain prefix. Call [`Self::derive_hkdf`] explicitly when a
/// new key should be derived. The owned bytes are zeroized on final drop;
/// cloning shares the same allocation rather than copying the secret.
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

    /// Copies exact-size, final key material into owned, zeroizing storage.
    ///
    /// The input slice remains the caller's responsibility. No key derivation
    /// is applied.
    pub fn try_from_slice(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != MAC_BYTES {
            return Err(Error::InvalidMacKey);
        }
        let mut owned = Zeroizing::new([0_u8; MAC_BYTES]);
        owned.copy_from_slice(bytes);
        Ok(Self::from_zeroizing(owned))
    }

    /// Derives a new 32-byte HMAC key with standard HKDF-SHA256.
    ///
    /// Returns [`Error::InvalidMacKey`] when `input_key_material` is empty,
    /// preventing an unset or zero-length secret from silently deriving a
    /// deterministic key. Callers remain responsible for provisioning
    /// high-entropy `input_key_material`; non-empty low-entropy inputs cannot
    /// be distinguished locally.
    ///
    /// The `salt` and `info` are used exactly as supplied; this crate adds no
    /// prefix. When deriving multiple keys from the same input key material,
    /// supply distinct domain-separating `info` values. The input key material
    /// remains the caller's responsibility.
    ///
    /// Migration: `MacKey::derive_hkdf` now returns `Result<Self, Error>`
    /// instead of `Self` and rejects empty `input_key_material` with
    /// [`Error::InvalidMacKey`]; handle or propagate the `Result`.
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

    /// Computes HMAC-SHA256 over the exact concatenation of byte segments.
    ///
    /// Segment boundaries are not encoded. A caller authenticating multiple
    /// variable-length fields must supply canonical framing bytes as segments
    /// (for example, big-endian length prefixes) so distinct field boundaries
    /// cannot collide.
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

    /// Verifies an HMAC-SHA256 tag over the exact concatenation of segments.
    ///
    /// Segment boundaries are not encoded; supply the exact same canonical
    /// framing segments used with [`Self::sign_segments`]. Verification uses
    /// the HMAC implementation's constant-time tag check.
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
