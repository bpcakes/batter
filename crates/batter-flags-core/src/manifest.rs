mod entry;
mod holds;
mod validate;
mod wire;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

pub use entry::{
    ManifestEntry, ManifestInvariant, ManifestOwners, ManifestRequiredSettings, ManifestRetired,
};
pub use holds::{InvariantHold, InvariantJudgement};

use crate::{
    catalog::Catalog,
    digest::{CatalogDigest, DigestInput, ManifestDigest},
    key::SettingsPrefix,
    vocabulary::{EnvironmentClass, ProcessKind},
};

/// Versioned catalog export with sorted lists and a stable [`ManifestDigest`]. Decoding accepts
/// v1, ignores unknown fields and validates references, policies, fingerprints and the catalog
/// digest.
///
/// ```
/// use batter_flags_core::{CatalogBuilder, CivilDate, Expiry, Manifest, SettingsPrefix, Toggle};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let (mut builder, _, _) = CatalogBuilder::new(SettingsPrefix::new("FLAG_")?, "serving", "hosted")?;
/// let expiry = Expiry::on(CivilDate::new(2027, 3, 31)?);
/// builder.release_flag("new_checkout", Toggle::Off, expiry).declare()?;
/// let catalog = builder.build();
///
/// let manifest = catalog.manifest();
/// let bytes = manifest.to_canonical_json();
/// let decoded: Manifest = serde_json::from_slice(&bytes)?;
/// assert_eq!(decoded, manifest);
/// assert_eq!(decoded.digest(), catalog.manifest_digest());
/// assert_eq!(decoded.flag("new_checkout").unwrap().setting_name().as_str(), "FLAG_NEW_CHECKOUT");
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "validate::WireManifest")]
pub struct Manifest {
    v: Version,
    prefix: SettingsPrefix,
    catalog_digest: CatalogDigest,
    process_kinds: Vec<String>,
    environment_classes: Vec<String>,
    flags: Vec<ManifestEntry>,
    retired: Vec<ManifestRetired>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Version;

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(Manifest::VERSION)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let version = u64::deserialize(deserializer)?;
        if version == Manifest::VERSION {
            Ok(Self)
        } else {
            Err(D::Error::custom(format_args!(
                "manifest version {version} is not supported; this build reads version {}",
                Manifest::VERSION
            )))
        }
    }
}

impl Manifest {
    /// The manifest version, written as the `v` field.
    pub const VERSION: u64 = 1;

    /// The settings prefix.
    pub fn prefix(&self) -> &SettingsPrefix {
        &self.prefix
    }

    /// The catalog digest of the exported catalog.
    pub fn catalog_digest(&self) -> CatalogDigest {
        self.catalog_digest
    }

    /// The declared process-kind names, sorted.
    pub fn process_kinds(&self) -> &[String] {
        &self.process_kinds
    }

    /// The declared environment-class names, sorted.
    pub fn environment_classes(&self) -> &[String] {
        &self.environment_classes
    }

    /// Every declaration, in key order.
    pub fn flags(&self) -> &[ManifestEntry] {
        &self.flags
    }

    /// The declaration with `key`, if any.
    pub fn flag(&self, key: &str) -> Option<&ManifestEntry> {
        self.flags
            .binary_search_by(|entry| entry.key.as_str().cmp(key))
            .ok()
            .map(|index| &self.flags[index])
    }

    /// The retired names with their migration notes, in name order.
    pub fn retired(&self) -> &[ManifestRetired] {
        &self.retired
    }

    /// Compact canonical JSON with fields in declaration order and sorted lists.
    pub fn to_canonical_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a manifest always serializes to JSON")
    }

    /// The digest of the canonical bytes.
    pub fn digest(&self) -> ManifestDigest {
        ManifestDigest::compute(&self.to_canonical_json())
    }

    fn digest_input(&self) -> DigestInput<'_> {
        DigestInput {
            prefix: self.prefix.as_str(),
            process_kinds: self.process_kinds.iter().map(String::as_str).collect(),
            environment_classes: self
                .environment_classes
                .iter()
                .map(String::as_str)
                .collect(),
            retired: self
                .retired
                .iter()
                .map(|retired| retired.name.as_str())
                .collect(),
            entries: self.flags.iter().map(ManifestEntry::digest_view).collect(),
        }
    }
}

impl Catalog {
    /// The versioned JSON export of this catalog (feature `serde`).
    pub fn manifest(&self) -> Manifest {
        Manifest {
            v: Version,
            prefix: self.prefix.clone(),
            catalog_digest: self.digest,
            process_kinds: kind_names(&self.process_kinds),
            environment_classes: sorted(
                self.environment_classes
                    .iter()
                    .map(|class| EnvironmentClass::name(class).to_owned()),
            ),
            flags: self
                .by_key
                .values()
                .map(|&index| ManifestEntry::from_entry(&self.prefix, &self.entries[index]))
                .collect(),
            retired: self
                .retired
                .iter()
                .map(|retired| ManifestRetired {
                    name: retired.name().clone(),
                    migration_note: retired.migration_note().to_owned(),
                })
                .collect(),
        }
    }

    /// Identifies the published manifest. Unlike [`digest`](Self::digest), it includes expiry,
    /// flip discipline and migration notes.
    pub fn manifest_digest(&self) -> ManifestDigest {
        self.manifest().digest()
    }
}

pub(super) fn kind_names(kinds: &[ProcessKind]) -> Vec<String> {
    sorted(kinds.iter().map(|kind| kind.name().to_owned()))
}

pub(super) fn sorted(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut items: Vec<String> = items.collect();
    items.sort_unstable();
    items
}
