use std::fmt;

use sha2::{Digest, Sha256};

use crate::{
    declaration::{Absence, InvariantRule, Kind, SafeState, StaleRule},
    value::ValueType,
    version::Version,
};

pub(crate) const CATALOG_LABEL: &str = "batter.flags.catalog.v1";
pub(crate) const DECLARATION_LABEL: &str = "batter.flags.declaration.v1";
pub(crate) const REVISION_LABEL: &str = "batter.flags.revision.v1";
pub(crate) const SNAPSHOT_LABEL: &str = "batter.flags.snapshot.v1";
#[cfg(feature = "serde")]
pub(crate) const MANIFEST_LABEL: &str = "batter.flags.manifest.v1";

// V1 prefixes fields with big-endian u64 lengths and lists with counts. The label is the first
// field, so different digest domains cannot share a framing.
pub(crate) struct Framing {
    hasher: Sha256,
}

impl Framing {
    pub(crate) fn new(label: &str) -> Self {
        let mut framing = Self {
            hasher: Sha256::new(),
        };
        framing.field(label.as_bytes());
        framing
    }

    pub(crate) fn field(&mut self, bytes: &[u8]) {
        self.hasher.update((bytes.len() as u64).to_be_bytes());
        self.hasher.update(bytes);
    }

    pub(crate) fn count(&mut self, count: usize) {
        self.hasher.update((count as u64).to_be_bytes());
    }

    pub(crate) fn list<'a>(&mut self, items: impl ExactSizeIterator<Item = &'a str>) {
        self.count(items.len());
        for item in items {
            self.field(item.as_bytes());
        }
    }

    pub(crate) fn sorted_list<'a>(&mut self, items: impl Iterator<Item = &'a str>) {
        let mut sorted: Vec<&str> = items.collect();
        sorted.sort_unstable();
        self.list(sorted.into_iter());
    }

    pub(crate) fn optional(&mut self, item: Option<&str>) {
        match item {
            None => self.count(0),
            Some(item) => {
                self.count(1);
                self.field(item.as_bytes());
            }
        }
    }

    pub(crate) fn finish(self) -> [u8; 32] {
        self.hasher.finalize().into()
    }
}

macro_rules! digest_type {
    ($name:ident, $label:expr, $description:literal) => {
        #[doc = $description]
        /// SHA-256 digest with domain label
        #[doc = concat!("`", $label, "`. Displays as 64 lower-case hex digits.")]
        #[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name([u8; 32]);

        impl $name {
            pub(crate) fn from_framing(framing: Framing) -> Self {
                Self(framing.finish())
            }

            /// The raw digest bytes.
            pub fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }

            /// The digest as 64 lower-case hex digits.
            pub fn to_hex(&self) -> String {
                self.to_string()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                for byte in self.0 {
                    write!(formatter, "{byte:02x}")?;
                }
                Ok(())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "{}({self})", stringify!($name))
            }
        }

        impl std::str::FromStr for $name {
            type Err = DigestParseError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                parse_hex(text).map(Self)
            }
        }

        #[cfg(feature = "serde")]
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        #[cfg(feature = "serde")]
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

/// Text that is not a digest: 64 lower-case hex digits.
#[derive(Clone, Copy, Debug, thiserror::Error, Eq, PartialEq)]
#[error("a digest is written as 64 lower-case hex digits")]
pub struct DigestParseError;

fn parse_hex(text: &str) -> Result<[u8; 32], DigestParseError> {
    fn nibble(digit: u8) -> Result<u8, DigestParseError> {
        match digit {
            b'0'..=b'9' => Ok(digit - b'0'),
            b'a'..=b'f' => Ok(digit - b'a' + 10),
            _ => Err(DigestParseError),
        }
    }
    let digits = text.as_bytes();
    if digits.len() != 64 {
        return Err(DigestParseError);
    }
    let mut bytes = [0_u8; 32];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Ok(bytes)
}

digest_type!(
    CatalogDigest,
    "batter.flags.catalog.v1",
    "The digest of everything resolution and evaluation depend on in a catalog; the `feature_flag.set.id` of its evaluations."
);
digest_type!(
    DeclarationFingerprint,
    "batter.flags.declaration.v1",
    "The digest of one declaration's key, kind, value-type tag and sorted variants, carried by its handle."
);
digest_type!(
    Revision,
    "batter.flags.revision.v1",
    "The stable, order-insensitive revision of what a process resolved: the digest of every declaration's key and resolved variant."
);
digest_type!(
    SnapshotDigest,
    "batter.flags.snapshot.v1",
    "The digest of a candidate exactly as read, held rows included: its version and every row's key, kind, value type, updated version and state text."
);
#[cfg(feature = "serde")]
digest_type!(
    ManifestDigest,
    "batter.flags.manifest.v1",
    "The digest of a catalog's canonical manifest bytes; the identity of a published catalog."
);

impl DeclarationFingerprint {
    pub(crate) fn compute(key: &str, kind: &str, value_type: &str, variants: &[&str]) -> Self {
        let mut framing = Framing::new(DECLARATION_LABEL);
        framing.field(key.as_bytes());
        framing.field(kind.as_bytes());
        framing.field(value_type.as_bytes());
        let mut sorted: Vec<&str> = variants.to_vec();
        sorted.sort_unstable();
        framing.list(sorted.iter().copied());
        Self::from_framing(framing)
    }
}

pub(crate) struct DigestInput<'a> {
    pub(crate) prefix: &'a str,
    pub(crate) process_kinds: Vec<&'a str>,
    pub(crate) environment_classes: Vec<&'a str>,
    pub(crate) retired: Vec<&'a str>,
    pub(crate) entries: Vec<EntryView<'a>>,
}

pub(crate) struct EntryView<'a> {
    pub(crate) key: &'a str,
    pub(crate) kind: Kind,
    pub(crate) value_type: ValueType,
    pub(crate) variants: Vec<&'a str>,
    pub(crate) default_variant: Option<&'a str>,
    pub(crate) absence: Absence,
    // None means all process kinds, which differs from an empty owner list.
    pub(crate) owners: Option<Vec<&'a str>>,
    pub(crate) pinned_by: Vec<&'a str>,
    pub(crate) only_in: Option<&'a str>,
    pub(crate) safe_state: Option<SafeState>,
    pub(crate) stale_rule: Option<StaleRule>,
    pub(crate) governed_by: Option<&'a str>,
    pub(crate) requires_settings: Vec<(&'a str, Vec<&'a str>)>,
    // Canonical order is rule, variant, other key, other variant.
    pub(crate) invariants: Vec<(InvariantRule, &'a str, &'a str, &'a str)>,
}

impl CatalogDigest {
    pub(crate) fn compute(mut input: DigestInput<'_>) -> Self {
        let mut framing = Framing::new(CATALOG_LABEL);
        framing.field(input.prefix.as_bytes());
        framing.sorted_list(input.process_kinds.into_iter());
        framing.sorted_list(input.environment_classes.into_iter());
        framing.sorted_list(input.retired.into_iter());
        input.entries.sort_unstable_by_key(|entry| entry.key);
        framing.count(input.entries.len());
        for entry in input.entries {
            frame_entry(&mut framing, entry);
        }
        Self::from_framing(framing)
    }
}

fn frame_entry(framing: &mut Framing, mut entry: EntryView<'_>) {
    framing.field(entry.key.as_bytes());
    framing.field(entry.kind.as_str().as_bytes());
    framing.field(entry.value_type.as_str().as_bytes());
    framing.sorted_list(entry.variants.into_iter());
    framing.optional(entry.default_variant);
    framing.field(entry.absence.as_str().as_bytes());
    match entry.owners {
        None => framing.field(b"all"),
        Some(kinds) => {
            framing.field(b"only");
            framing.sorted_list(kinds.into_iter());
        }
    }
    framing.sorted_list(entry.pinned_by.into_iter());
    framing.optional(entry.only_in);
    framing.optional(entry.safe_state.map(SafeState::as_str));
    framing.optional(entry.stale_rule.map(StaleRule::as_str));
    framing.optional(entry.governed_by);
    entry
        .requires_settings
        .sort_unstable_by_key(|(variant, _)| *variant);
    framing.count(entry.requires_settings.len());
    for (variant, names) in entry.requires_settings {
        framing.field(variant.as_bytes());
        framing.sorted_list(names.into_iter());
    }
    entry.invariants.sort_unstable();
    framing.count(entry.invariants.len());
    for (rule, variant, other, other_variant) in entry.invariants {
        framing.field(rule.as_str().as_bytes());
        framing.field(variant.as_bytes());
        framing.field(other.as_bytes());
        framing.field(other_variant.as_bytes());
    }
}

impl Revision {
    pub(crate) fn compute(mut pairs: Vec<(&str, &str)>) -> Self {
        pairs.sort_unstable();
        let mut framing = Framing::new(REVISION_LABEL);
        framing.count(pairs.len());
        for (key, variant) in pairs {
            framing.field(key.as_bytes());
            framing.field(variant.as_bytes());
        }
        Self::from_framing(framing)
    }
}

pub(crate) struct DigestRow<'a> {
    pub(crate) key: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) value_type: &'a str,
    pub(crate) updated: Version,
    pub(crate) state: &'a str,
}

impl SnapshotDigest {
    pub(crate) fn compute(version: Version, mut rows: Vec<DigestRow<'_>>) -> Self {
        rows.sort_unstable_by(|left, right| left.key.cmp(right.key));
        let mut framing = Framing::new(SNAPSHOT_LABEL);
        framing.field(&version.get().to_be_bytes());
        framing.count(rows.len());
        for row in rows {
            framing.field(row.key.as_bytes());
            framing.field(row.kind.as_bytes());
            framing.field(row.value_type.as_bytes());
            framing.field(&row.updated.get().to_be_bytes());
            framing.field(row.state.as_bytes());
        }
        Self::from_framing(framing)
    }
}

#[cfg(feature = "serde")]
impl ManifestDigest {
    pub(crate) fn compute(canonical: &[u8]) -> Self {
        let mut framing = Framing::new(MANIFEST_LABEL);
        framing.field(canonical);
        Self::from_framing(framing)
    }
}

impl DeclarationFingerprint {
    /// A fingerprint as a store or file recorded it, for comparison with the
    /// running declaration's. A fingerprint grants nothing: a row carrying a
    /// fingerprint that does not match is held, never applied.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_boundaries_change_the_digest() {
        let mut joined = Framing::new("test");
        joined.field(b"abc");
        let mut split = Framing::new("test");
        split.field(b"ab");
        split.field(b"c");
        assert_ne!(joined.finish(), split.finish());
    }

    #[test]
    fn fingerprints_sort_variants_and_render_hex() {
        let fingerprint = DeclarationFingerprint::compute("k", "release", "enum", &["b", "a"]);
        let sorted = DeclarationFingerprint::compute("k", "release", "enum", &["a", "b"]);
        assert_eq!(fingerprint, sorted);
        let hex = fingerprint.to_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(
            format!("{fingerprint:?}"),
            format!("DeclarationFingerprint({hex})")
        );
        assert_eq!(hex.parse::<DeclarationFingerprint>(), Ok(fingerprint));
    }

    #[test]
    fn digests_parse_only_lower_case_hex() {
        assert_eq!("".parse::<CatalogDigest>(), Err(DigestParseError));
        assert_eq!(
            "0".repeat(63).parse::<CatalogDigest>(),
            Err(DigestParseError)
        );
        assert_eq!(
            "A".repeat(64).parse::<CatalogDigest>(),
            Err(DigestParseError)
        );
        assert_eq!(
            "g".repeat(64).parse::<CatalogDigest>(),
            Err(DigestParseError)
        );
        let parsed: CatalogDigest = "0f".repeat(32).parse().unwrap();
        assert_eq!(parsed.as_bytes(), &[0x0f; 32]);
    }
}
