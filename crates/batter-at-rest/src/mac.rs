use std::{fmt, sync::Arc};

use ctutils::CtEq;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Sha256, Sha384, Sha512};
use zeroize::Zeroizing;

use crate::{Error, MAC_BYTES, MAC_SHA384_BYTES, MAC_SHA512_BYTES};

/// Compares equal-length byte slices without content-dependent short-circuiting, suitable for
/// fixed-length, domain-separated digests. Returns `false` immediately on length mismatch;
/// lengths are not hidden and timing relies on `ctutils::CtEq`. Prefer [`MacKeySha384::verify`],
/// [`MacKeySha512::verify`], or [`MacKey::verify`] for keyed authentication tags.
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

macro_rules! define_mac_key {
    (
        $(#[$type_doc:meta])*
        pub struct $name:ident,
        digest = $digest:ty,
        bytes = $bytes:ident,
        hmac_label = $hmac_label:literal,
        hkdf_label = $hkdf_label:literal,
        debug_label = $debug_label:literal,
        derive_migration = $derive_migration:literal,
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

            /// Copies exact-size, final key material into owned, zeroizing storage without derivation.
            /// Caller remains responsible for clearing the input slice.
            pub fn try_from_slice(bytes: &[u8]) -> Result<Self, Error> {
                if bytes.len() != $bytes {
                    return Err(Error::InvalidMacKey);
                }
                let mut owned = Zeroizing::new([0_u8; $bytes]);
                owned.copy_from_slice(bytes);
                Ok(Self::from_zeroizing(owned))
            }

            #[doc = concat!(
                "Derives a fixed-size HMAC key with ",
                $hkdf_label,
                " using `salt` and `info` verbatim. Returns [`Error::InvalidMacKey`] if `input_key_material` is empty; supply high-entropy input and distinct `info` per derived key.",
                $derive_migration,
                "\n\n```rust\n",
                "use batter_at_rest::{Error, ", stringify!($name), "};\n\n",
                "let key = ", stringify!($name), "::derive_hkdf(\n",
                "    b\"example-high-entropy-ikm-bytes!!\",\n",
                "    Some(b\"example-salt\"),\n",
                "    b\"example:identity-mac:v1\",\n",
                ")?;\n",
                "let tag = key.sign(b\"message\");\n",
                "key.verify(b\"message\", &tag)?;\n\n",
                "assert_eq!(\n",
                "    ", stringify!($name), "::derive_hkdf(b\"\", None, b\"example:identity-mac:v1\").err(),\n",
                "    Some(Error::InvalidMacKey)\n",
                ");\n",
                "# Ok::<(), Error>(())\n",
                "```"
            )]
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

            #[doc = concat!(
                "Computes ",
                $hmac_label,
                " over the exact concatenation of `segments`. Segment boundaries are not encoded; include canonical framing bytes to prevent collisions.\n\n",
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

            #[doc = concat!(
                "Verifies an ",
                $hmac_label,
                " tag in constant time over the exact concatenation of `segments`. Supply the exact canonical framing segments used with [`Self::sign_segments`]."
            )]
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
    /// An opaque, zeroizing 32-byte HMAC-SHA256 key; clones share the underlying allocation.
    /// Imports raw key material verbatim; prefer [`MacKeySha384`] or [`MacKeySha512`] for new CNSA 2.0 identities.
    pub struct MacKey,
    digest = Sha256,
    bytes = MAC_BYTES,
    hmac_label = "HMAC-SHA256",
    hkdf_label = "HKDF-SHA256",
    debug_label = "MacKey(<redacted>)",
    derive_migration = "\nMigration: returns `Result<Self, Error>` instead of `Self`.",
}

define_mac_key! {
    /// An opaque, zeroizing 48-byte HMAC-SHA384 key aligned with CNSA 1.0/2.0; clones share the allocation.
    /// Imports raw key material verbatim; call [`Self::derive_hkdf`] for key derivation.
    pub struct MacKeySha384,
    digest = Sha384,
    bytes = MAC_SHA384_BYTES,
    hmac_label = "HMAC-SHA384",
    hkdf_label = "HKDF-SHA384",
    debug_label = "MacKeySha384(<redacted>)",
    derive_migration = "",
}

define_mac_key! {
    /// An opaque, zeroizing 64-byte HMAC-SHA512 key aligned with CNSA 2.0; clones share the allocation.
    /// Imports raw key material verbatim; call [`Self::derive_hkdf`] for key derivation.
    pub struct MacKeySha512,
    digest = Sha512,
    bytes = MAC_SHA512_BYTES,
    hmac_label = "HMAC-SHA512",
    hkdf_label = "HKDF-SHA512",
    debug_label = "MacKeySha512(<redacted>)",
    derive_migration = "",
}

#[cfg(test)]
mod tests;
