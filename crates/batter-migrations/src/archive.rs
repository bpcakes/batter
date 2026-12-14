use crate::Error;
use crate::error::Result;
use crate::file::{FileMap, hex, insert_file};
use crate::format::{self, MAX_BYTES};
use crate::source::{BundleSource, EntryKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub(super) struct Inventory {
    pub(super) packs: Vec<Pack>,
}

/// A content-addressed, released subset of the logical directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pack {
    pub(super) revision: String,
    pub(super) sha256: String,
    pub(super) files: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InventoryRecord {
    format: u32,
    packs: Vec<PackRecord>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PackRecord {
    revision: String,
    sha256: String,
    files: usize,
}

impl Inventory {
    pub(super) fn load(source: &(impl BundleSource + ?Sized)) -> Result<Self> {
        match source.root_entry_kind("history.json")? {
            None => {
                return Err(Error::Validation(
                    "missing history.json; restore it or initialize the loose bundle".into(),
                ));
            }
            Some(EntryKind::File) => {}
            Some(_) => {
                return Err(Error::Integrity(
                    "history.json must be a regular file".into(),
                ));
            }
        }
        let raw = source.read_root_file("history.json")?;
        let record: InventoryRecord =
            serde_json::from_slice(&raw).map_err(|error| Error::Inventory(error.to_string()))?;
        if record.format != 1 {
            return Err(Error::Integrity(
                "unsupported migration inventory format".into(),
            ));
        }
        let mut packs = Vec::with_capacity(record.packs.len());
        let mut expected = BTreeSet::new();
        for item in record.packs {
            if !(valid_revision(&item.revision) && is_digest(&item.sha256, 64) && item.files > 0) {
                return Err(Error::Integrity(
                    "invalid pack metadata in history.json".into(),
                ));
            }
            let pack = Pack {
                revision: item.revision,
                sha256: item.sha256,
                files: item.files,
            };
            if !expected.insert(pack.filename()) {
                return Err(Error::Integrity("duplicate archive in history.json".into()));
            }
            packs.push(pack);
        }
        match source.root_entry_kind("history")? {
            None if expected.is_empty() => return Ok(Self { packs }),
            None => {
                return Err(Error::Integrity(format!(
                    "missing history packs: {expected:?}"
                )));
            }
            Some(EntryKind::Directory) => {}
            Some(_) => return Err(Error::Integrity("expected history directory".into())),
        }
        for entry in source.history_entries()? {
            let is_file = entry.kind == EntryKind::File;
            if is_file && matches!(entry.name.as_str(), ".gitkeep" | ".DS_Store") {
                continue;
            }
            if !(is_file && expected.remove(&entry.name)) {
                return Err(Error::Integrity(format!(
                    "unexpected history entry {:?}",
                    entry.name
                )));
            }
        }
        if !expected.is_empty() {
            return Err(Error::Integrity(format!(
                "missing history packs: {expected:?}"
            )));
        }
        Ok(Self { packs })
    }

    pub(super) fn bytes(&self) -> Result<Vec<u8>> {
        let record = InventoryRecord {
            format: 1,
            packs: self
                .packs
                .iter()
                .map(|pack| PackRecord {
                    revision: pack.revision.clone(),
                    sha256: pack.sha256.clone(),
                    files: pack.files,
                })
                .collect(),
        };
        let mut bytes = serde_json::to_vec_pretty(&record)
            .map_err(|error| Error::Inventory(error.to_string()))?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

impl Pack {
    /// Full release commit ID.
    pub fn revision(&self) -> &str {
        &self.revision
    }

    /// Lowercase SHA-256 of the compressed bytes.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Number of original SQL files, including rollbacks.
    pub fn files(&self) -> usize {
        self.files
    }

    /// Filename within the history directory.
    pub fn filename(&self) -> String {
        format!("{}.tar.zst", self.sha256)
    }

    pub(super) fn verified_bytes(&self, source: &(impl BundleSource + ?Sized)) -> Result<Vec<u8>> {
        let filename = self.filename();
        let bytes = source.read_history_file(&filename, MAX_BYTES)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Error::CompressedLimit);
        }
        if hex(&Sha256::digest(&bytes)) != self.sha256 {
            return Err(Error::DigestMismatch(filename));
        }
        Ok(bytes)
    }

    pub(super) fn decode(&self, bytes: &[u8]) -> Result<BTreeMap<String, String>> {
        let mut decoder = zstd::Decoder::with_buffer(bytes).map_err(Error::Archive)?;
        decoder.window_log_max(26).map_err(Error::Archive)?;
        let files = format::decode(decoder)?;
        if files.len() != self.files {
            return Err(Error::Integrity(format!(
                "member count mismatch for {}",
                self.filename()
            )));
        }
        Ok(files)
    }
}

fn is_digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

pub(super) fn valid_revision(value: &str) -> bool {
    is_digest(value, 40) || is_digest(value, 64)
}

pub(crate) fn load_packs(
    source: &(impl BundleSource + ?Sized),
    previous: Option<(&[Pack], &FileMap)>,
) -> Result<(Inventory, FileMap)> {
    let inventory = Inventory::load(source)?;
    let mut files = BTreeMap::new();
    let shared = previous.map_or(0, |(packs, old_files)| {
        share_prefix(&mut files, packs, old_files, &inventory)
    });
    for (index, pack) in inventory.packs.iter().enumerate() {
        let bytes = pack.verified_bytes(source)?;
        if index < shared {
            continue;
        }
        for (name, sql) in pack.decode(&bytes)? {
            insert_file(&mut files, name, sql, Some(pack.sha256.clone()))?;
        }
    }
    Ok((inventory, files))
}

fn share_prefix(
    files: &mut FileMap,
    previous_packs: &[Pack],
    previous_files: &FileMap,
    inventory: &Inventory,
) -> usize {
    let shared: BTreeSet<_> = previous_packs
        .iter()
        .zip(&inventory.packs)
        .take_while(|(old, new)| old == new)
        .map(|(pack, _)| pack.sha256())
        .collect();
    for (key, file) in previous_files {
        if file.pack().is_some_and(|digest| shared.contains(digest)) {
            files.insert(*key, Arc::clone(file));
        }
    }
    shared.len()
}
