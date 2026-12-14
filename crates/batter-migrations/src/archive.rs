use crate::error::{IoResult, Result};
use crate::format::{self, MAX_BYTES};
use crate::{Error, hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Inventory {
    format: u32,
    pub(super) packs: Vec<Pack>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            format: 1,
            packs: Vec::new(),
        }
    }
}

/// A content-addressed, released subset of the logical directory.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pack {
    pub(super) revision: String,
    pub(super) sha256: String,
    pub(super) files: usize,
}

/// An inventory update to publish before removing the selected loose files.
pub struct PendingPack {
    /// Metadata for the new archive.
    pub pack: Pack,
    /// Compressed tar stream.
    pub bytes: Vec<u8>,
    /// Complete replacement for history.json.
    pub inventory: Vec<u8>,
    /// Loose files represented by the new archive.
    pub names: BTreeSet<String>,
}

impl Inventory {
    pub(super) fn load(root: &Path) -> Result<Self> {
        let path = root.join("history.json");
        if !path.try_exists().at(&path)? && !path.is_symlink() {
            return Err(Error::Validation(
                "missing history.json; restore it or initialize the loose bundle".into(),
            ));
        }
        if !fs::symlink_metadata(&path).at(&path)?.is_file() {
            return Err(Error::Integrity(
                "history.json must be a regular file".into(),
            ));
        }
        let value: Self = serde_json::from_slice(&fs::read(&path).at(&path)?)?;
        if value.format != 1 {
            return Err(Error::Integrity(
                "unsupported migration inventory format".into(),
            ));
        }
        let mut expected = BTreeSet::new();
        for pack in &value.packs {
            if !(valid_revision(&pack.revision) && is_digest(&pack.sha256, 64) && pack.files > 0) {
                return Err(Error::Integrity(
                    "invalid pack metadata in history.json".into(),
                ));
            }
            if !expected.insert(pack.filename()) {
                return Err(Error::Integrity("duplicate archive in history.json".into()));
            }
        }
        let history = root.join("history");
        if !history.try_exists().at(&history)? && !history.is_symlink() && expected.is_empty() {
            return Ok(value);
        }
        if !fs::symlink_metadata(&history).at(&history)?.is_dir() {
            return Err(Error::Integrity("expected history directory".into()));
        }
        for item in fs::read_dir(&history).at(&history)? {
            let item = item.at(&history)?;
            let name = item.file_name();
            if !(item.file_type().at(item.path())?.is_file()
                && expected.remove(name.to_string_lossy().as_ref()))
            {
                return Err(Error::Integrity(format!(
                    "unexpected history entry {name:?}"
                )));
            }
        }
        if !expected.is_empty() {
            return Err(Error::Integrity(format!(
                "missing history packs: {expected:?}"
            )));
        }
        Ok(value)
    }

    pub(super) fn bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub(super) fn append(
        &self,
        revision: &str,
        entries: BTreeMap<&str, &[u8]>,
    ) -> Result<PendingPack> {
        if !valid_revision(revision) {
            return Err(Error::Validation(
                "expected a full release commit hash".into(),
            ));
        }
        if entries.is_empty() {
            return Err(Error::Validation(format!(
                "no loose migrations to pack at {revision}"
            )));
        }
        let names: BTreeSet<_> = entries.keys().map(|name| (*name).to_owned()).collect();
        let raw = format::encode(entries)?;
        let bytes = zstd::bulk::compress(&raw, 19).map_err(Error::Archive)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Error::CompressedLimit);
        }
        let pack = Pack {
            revision: revision.to_owned(),
            sha256: hex(&Sha256::digest(&bytes)),
            files: names.len(),
        };
        let mut next = Self {
            format: self.format,
            packs: self.packs.clone(),
        };
        next.packs.push(pack.clone());
        Ok(PendingPack {
            pack,
            bytes,
            inventory: next.bytes()?,
            names,
        })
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

    pub(super) fn read(&self, root: &Path) -> Result<BTreeMap<String, String>> {
        let path = root.join("history").join(self.filename());
        let file = fs::File::open(&path).at(&path)?;
        let size = file.metadata().at(&path)?.len();
        if size > MAX_BYTES {
            return Err(Error::CompressedLimit);
        }
        let mut bytes = Vec::with_capacity(size as usize + 1);
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes).at(&path)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Error::CompressedLimit);
        }
        if hex(&Sha256::digest(&bytes)) != self.sha256 {
            return Err(Error::DigestMismatch(self.filename()));
        }
        let mut decoder = zstd::Decoder::with_buffer(bytes.as_slice()).map_err(Error::Archive)?;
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

fn valid_revision(value: &str) -> bool {
    is_digest(value, 40) || is_digest(value, 64)
}
