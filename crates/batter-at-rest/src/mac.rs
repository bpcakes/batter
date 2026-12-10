use std::{fmt, sync::Arc};

use ctutils::CtEq;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Sha256, Sha384, Sha512};
use zeroize::Zeroizing;

use crate::{Error, MAC_BYTES, MAC_SHA384_BYTES, MAC_SHA512_BYTES};

/// Compares two byte strings for equality without short-circuiting on content mismatches.
///
/// Use this function to compare fixed-length, domain-separated digests (such as
/// stored SHA-384 or SHA-256 outputs of high-entropy secrets) when no HMAC key
/// is involved. It delegates to the same `ctutils` slice comparison
/// (`ctutils::CtEq`) used by [`MacKey::verify`], [`MacKeySha384::verify`], and
/// [`MacKeySha512::verify`].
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
///   [`MacKeySha384::verify`], [`MacKeySha512::verify`], or [`MacKey::verify`]
///   (and their `verify_segments` counterparts) when verifying keyed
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

macro_rules! define_mac_key {
    (
        $(#[$type_doc:meta])*
        pub struct $name:ident,
        digest = $digest:ty,
        bytes = $bytes:ident,
        hmac_label = $hmac_label:literal,
        hkdf_label = $hkdf_label:literal,
        debug_label = $debug_label:literal,
    ) => {
        $(#[$type_doc])*
        #[derive(Clone)]
        pub struct $name {
            bytes: Arc<Zeroizing<[u8; $bytes]>>,
        }

        impl $name {
            #[doc = concat!("Takes ownership of exact-size, final ", $hmac_label, " key material.")]
            #[must_use]
            pub fn from_bytes(bytes: [u8; $bytes]) -> Self {
                Self::from_zeroizing(Zeroizing::new(bytes))
            }

            /// Copies exact-size, final key material into owned, zeroizing storage.
            ///
            /// The input slice remains the caller's responsibility. No key derivation
            /// is applied.
            pub fn try_from_slice(bytes: &[u8]) -> Result<Self, Error> {
                if bytes.len() != $bytes {
                    return Err(Error::InvalidMacKey);
                }
                let mut owned = Zeroizing::new([0_u8; $bytes]);
                owned.copy_from_slice(bytes);
                Ok(Self::from_zeroizing(owned))
            }

            #[doc = concat!("Derives a new fixed-size HMAC key with standard ", $hkdf_label, ".")]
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
            /// Migration: `derive_hkdf` now returns `Result<Self, Error>` instead of
            /// `Self` and rejects empty `input_key_material` with
            /// [`Error::InvalidMacKey`]; handle or propagate the `Result`.
            pub fn derive_hkdf(
                input_key_material: &[u8],
                salt: Option<&[u8]>,
                info: &[u8],
            ) -> Result<Self, Error> {
                if input_key_material.is_empty() {
                    return Err(Error::InvalidMacKey);
                }
                let hkdf = Hkdf::<$digest>::new(salt, input_key_material);
                let mut bytes = Zeroizing::new([0_u8; $bytes]);
                hkdf.expand(info, &mut bytes[..])
                    .map_err(|_| Error::CryptographicFailure)?;
                Ok(Self::from_zeroizing(bytes))
            }

            #[doc = concat!("Computes ", $hmac_label, " over one byte string.")]
            #[must_use]
            pub fn sign(&self, message: &[u8]) -> [u8; $bytes] {
                self.sign_segments([message])
            }

            #[doc = concat!("Computes ", $hmac_label, " over the exact concatenation of byte segments.")]
            ///
            /// Segment boundaries are not encoded. A caller authenticating multiple
            /// variable-length fields must supply canonical framing bytes as segments
            /// (for example, big-endian length prefixes) so distinct field boundaries
            /// cannot collide.
            ///
            #[doc = concat!(
                "```rust\n",
                "use batter_at_rest::{", stringify!($bytes), ", Error, ", stringify!($name), "};\n\n",
                "let key = ", stringify!($name), "::from_bytes([9_u8; ", stringify!($bytes), "]);\n",
                "let purpose = b\"purpose\";\n",
                "let message = b\"message\";\n",
                "let purpose_len = u32::try_from(purpose.len())?.to_be_bytes();\n",
                "let message_len = u32::try_from(message.len())?.to_be_bytes();\n",
                "let framed = [\n",
                "    purpose_len.as_slice(),\n",
                "    purpose.as_slice(),\n",
                "    message_len.as_slice(),\n",
                "    message.as_slice(),\n",
                "];\n\n",
                "let tag = key.sign_segments(framed);\n",
                "key.verify_segments(framed, &tag)?;\n",
                "assert_eq!(\n",
                "    key.verify_segments(\n",
                "        [\n",
                "            3_u32.to_be_bytes().as_slice(),\n",
                "            b\"pur\",\n",
                "            11_u32.to_be_bytes().as_slice(),\n",
                "            b\"posemessage\",\n",
                "        ],\n",
                "        &tag,\n",
                "    ),\n",
                "    Err(Error::AuthenticationFailed)\n",
                ");\n",
                "# Ok::<(), Box<dyn std::error::Error>>(())\n",
                "```"
            )]
            #[must_use]
            pub fn sign_segments<'a, I>(&self, segments: I) -> [u8; $bytes]
            where
                I: IntoIterator<Item = &'a [u8]>,
            {
                let mut mac = self.computation();
                for segment in segments {
                    mac.update(segment);
                }
                let output = mac.finalize().into_bytes();
                let mut tag = [0_u8; $bytes];
                tag.copy_from_slice(&output);
                tag
            }

            #[doc = concat!("Verifies an ", $hmac_label, " tag for one byte string in constant time.")]
            pub fn verify(&self, message: &[u8], expected: &[u8]) -> Result<(), Error> {
                self.verify_segments([message], expected)
            }

            #[doc = concat!("Verifies an ", $hmac_label, " tag over the exact concatenation of segments.")]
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

            fn computation(&self) -> Hmac<$digest> {
                <Hmac<$digest> as KeyInit>::new_from_slice(self.bytes.as_ref().as_ref())
                    .expect("HMAC accepts keys of any size")
            }

            fn from_zeroizing(bytes: Zeroizing<[u8; $bytes]>) -> Self {
                Self {
                    bytes: Arc::new(bytes),
                }
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str($debug_label)
            }
        }
    };
}

define_mac_key! {
    /// An opaque, independently owned 32-byte HMAC-SHA256 key.
    ///
    /// Prefer [`MacKeySha384`] or [`MacKeySha512`] for new CNSA 2.0-aligned
    /// keyed identities; retain `MacKey` when interoperating with or migrating
    /// existing 32-byte HMAC-SHA256 tags.
    ///
    /// Imported bytes are final key material: construction never applies a
    /// hidden derivation or domain prefix. Call [`Self::derive_hkdf`]
    /// explicitly when a new key should be derived. The owned bytes are
    /// zeroized on final drop; cloning shares the same allocation rather than
    /// copying the secret.
    pub struct MacKey,
    digest = Sha256,
    bytes = MAC_BYTES,
    hmac_label = "HMAC-SHA256",
    hkdf_label = "HKDF-SHA256",
    debug_label = "MacKey(<redacted>)",
}

define_mac_key! {
    /// An opaque, independently owned 48-byte HMAC-SHA384 key aligned with
    /// CNSA 1.0 and CNSA 2.0.
    ///
    /// Imported bytes are final key material: construction never applies a
    /// hidden derivation or domain prefix. Call [`Self::derive_hkdf`]
    /// explicitly when a new key should be derived. The owned bytes are
    /// zeroized on final drop; cloning shares the same allocation rather than
    /// copying the secret.
    pub struct MacKeySha384,
    digest = Sha384,
    bytes = MAC_SHA384_BYTES,
    hmac_label = "HMAC-SHA384",
    hkdf_label = "HKDF-SHA384",
    debug_label = "MacKeySha384(<redacted>)",
}

define_mac_key! {
    /// An opaque, independently owned 64-byte HMAC-SHA512 key aligned with
    /// CNSA 2.0.
    ///
    /// Imported bytes are final key material: construction never applies a
    /// hidden derivation or domain prefix. Call [`Self::derive_hkdf`]
    /// explicitly when a new key should be derived. The owned bytes are
    /// zeroized on final drop; cloning shares the same allocation rather than
    /// copying the secret.
    pub struct MacKeySha512,
    digest = Sha512,
    bytes = MAC_SHA512_BYTES,
    hmac_label = "HMAC-SHA512",
    hkdf_label = "HKDF-SHA512",
    debug_label = "MacKeySha512(<redacted>)",
}

#[cfg(test)]
mod tests;
