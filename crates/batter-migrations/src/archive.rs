use crate::{hex, parse_name};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

const MAX_BYTES: u64 = 64 * 1024 * 1024;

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
    /// Full release commit ID.
    pub revision: String,
    /// Lowercase SHA-256 of the compressed bytes.
    pub sha256: String,
    /// Number of original SQL files, including rollbacks.
    pub files: usize,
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
        ensure!(
            fs::symlink_metadata(&path)
                .context("missing history.json; restore it or initialize the loose bundle")?
                .is_file(),
            "history.json must be a regular file"
        );
        let value: Self =
            serde_json::from_slice(&fs::read(path)?).context("invalid history.json")?;
        ensure!(value.format == 1, "unsupported migration inventory format");
        let mut expected = BTreeSet::new();
        for pack in &value.packs {
            ensure!(
                valid_revision(&pack.revision) && is_digest(&pack.sha256, 64) && pack.files > 0,
                "invalid pack metadata in history.json"
            );
            ensure!(
                expected.insert(pack.filename()),
                "duplicate archive in history.json"
            );
        }
        let history = root.join("history");
        if !history.try_exists()? && !history.is_symlink() && expected.is_empty() {
            return Ok(value);
        }
        ensure!(
            fs::symlink_metadata(&history)
                .context("missing history directory")?
                .is_dir(),
            "expected history directory"
        );
        for item in fs::read_dir(history)? {
            let item = item?;
            let name = item.file_name();
            ensure!(
                item.file_type()?.is_file() && expected.remove(name.to_string_lossy().as_ref()),
                "unexpected history entry {name:?}"
            );
        }
        ensure!(expected.is_empty(), "missing history packs: {expected:?}");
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
        ensure!(
            valid_revision(revision),
            "expected a full release commit hash"
        );
        ensure!(
            !entries.is_empty(),
            "no loose migrations to pack at {revision}"
        );
        let names: BTreeSet<_> = entries.keys().map(|name| (*name).to_owned()).collect();
        let raw = tar_bytes(entries)?;
        ensure!(
            raw.len() as u64 <= MAX_BYTES,
            "pack exceeds 64 MiB; select an earlier release"
        );
        let bytes = zstd::bulk::compress(&raw, 19)?;
        ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "compressed pack exceeds 64 MiB"
        );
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
    /// Filename within the history directory.
    pub fn filename(&self) -> String {
        format!("{}.tar.zst", self.sha256)
    }

    pub(super) fn read(&self, root: &Path) -> Result<BTreeMap<String, String>> {
        let path = root.join("history").join(self.filename());
        ensure!(
            fs::metadata(&path)?.len() <= MAX_BYTES,
            "oversized pack {}",
            path.display()
        );
        let bytes = fs::read(&path)?;
        ensure!(
            hex(&Sha256::digest(&bytes)) == self.sha256,
            "digest mismatch for {}",
            self.filename()
        );
        let mut decoder = zstd::Decoder::new(bytes.as_slice())?;
        decoder.window_log_max(26)?;
        let mut raw = Vec::new();
        decoder.take(MAX_BYTES + 1).read_to_end(&mut raw)?;
        ensure!(
            raw.len() as u64 <= MAX_BYTES,
            "expanded pack exceeds 64 MiB"
        );
        let mut archive = tar::Archive::new(raw.as_slice());
        let mut files = BTreeMap::new();
        for member in archive.entries()? {
            let member = member?;
            ensure!(
                member.header().entry_type().is_file(),
                "non-file archive entry"
            );
            let name = std::str::from_utf8(&member.path_bytes())?.to_owned();
            parse_name(&name)?;
            let mut sql = String::new();
            member.take(MAX_BYTES + 1).read_to_string(&mut sql)?;
            ensure!(
                files.insert(name, sql).is_none(),
                "duplicate archive member"
            );
        }
        ensure!(
            files.len() == self.files,
            "member count mismatch for {}",
            self.filename()
        );
        // Tar readers can silently ignore trailing members, path aliases and extended headers.
        let canonical = tar_bytes(
            files
                .iter()
                .map(|(name, sql)| (name.as_str(), sql.as_bytes())),
        )?;
        ensure!(
            canonical == raw,
            "non-canonical archive {}",
            self.filename()
        );
        Ok(files)
    }
}

fn tar_bytes<'a>(files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        header.set_mtime(0);
        builder.append_data(&mut header, name, data)?;
    }
    Ok(builder.into_inner()?)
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
