use crate::archive::{Inventory, valid_revision};
use crate::error::{IoResult, Result};
use crate::format::{self, MAX_BYTES};
use crate::{Catalog, Direction, Error, Pack, hex};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use tempfile::TempDir;

#[cfg(test)]
mod tests;

/// A release selection bound to the original catalog until publication.
#[must_use = "publish the pack to update the migration directory"]
pub struct PendingPack<'a> {
    original: &'a Catalog,
    pack: Pack,
    bytes: Vec<u8>,
    inventory: Inventory,
    names: BTreeSet<&'a str>,
}

impl Catalog {
    /// Select the exact released files still loose, preserving complete reversible pairs.
    /// Requires an adopted catalog. Call [`PendingPack::publish`] to apply the change.
    pub fn prepare_pack(&self, release: &Self, revision: &str) -> Result<PendingPack<'_>> {
        let mut inventory = self.inventory.clone().ok_or(Error::NotAdopted)?;
        if !valid_revision(revision) {
            return Err(Error::Validation(
                "expected a full release commit hash".into(),
            ));
        }
        let mut entries = BTreeMap::new();
        for released in release.files() {
            let file = self.require(released)?;
            if file.pack.is_some() {
                continue;
            }
            if self.get(file.version, Direction::Down).is_some()
                && release.get(file.version, Direction::Down).is_none()
            {
                return Err(Error::Validation(format!(
                    "release splits reversible version {}",
                    file.version
                )));
            }
            entries.insert(file.name.as_str(), file.sql.as_bytes());
        }
        if entries.is_empty() {
            return Err(Error::Validation(format!(
                "no loose migrations to pack at {revision}"
            )));
        }
        let names: BTreeSet<_> = entries.keys().copied().collect();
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
        inventory.packs.push(pack.clone());
        Ok(PendingPack {
            original: self,
            pack,
            bytes,
            inventory,
            names,
        })
    }
}

impl PendingPack<'_> {
    /// Metadata for checking the intended archive path before publishing.
    pub fn pack(&self) -> &Pack {
        &self.pack
    }

    /// Size of the prepared compressed archive in bytes.
    pub fn compressed_len(&self) -> usize {
        self.bytes.len()
    }

    /// Validate the staged and live catalogs, publish the pack and retire verified loose copies.
    /// On interruption, inspect the bundle and any sibling recovery directory before retrying.
    pub fn publish(self, root: impl AsRef<Path>) -> Result<Pack> {
        let root = root.as_ref();
        let physical = root.canonicalize().at(root)?;
        let parent = physical
            .parent()
            .ok_or_else(|| Error::Validation("missing bundle parent".into()))?;
        let stage = private_directory(parent, ".batter-stage-")?;
        let staged = self.stage(root, stage.path())?;

        // The directory inode survives inventory replacement. Hold its lock
        // across the final stale check, both publications and retirement.
        let directory = fs::File::open(root).at(root)?;
        directory.lock().at(root)?;
        let live = self.original.reload(root)?;
        if live.packs() != self.original.packs() {
            return Err(Error::InventoryChanged);
        }
        live.verify_repack(self.original)?;
        drop(live);
        let recovery = private_directory(parent, ".batter-recovery-")?;
        let history = root.join("history");
        fs::create_dir_all(&history).at(&history)?;
        let path = history.join(self.pack.filename());
        fs::hard_link(
            stage.path().join("history").join(self.pack.filename()),
            &path,
        )
        .at(&path)?;
        sync_directory(&history)?;
        // Readers must see the durable pack and inventory before any loose copy disappears.
        let inventory = root.join("history.json");
        fs::rename(stage.path().join("history.json"), &inventory).at(&inventory)?;
        directory.sync_all().at(root)?;
        self.retire_loose(root, recovery)?;
        directory.sync_all().at(root)?;
        let published = staged.reload(root)?;
        if published.packs() != staged.packs() {
            return Err(Error::InventoryChanged);
        }
        published.verify_repack(self.original)?;
        Ok(self.pack)
    }

    fn stage(&self, root: &Path, next: &Path) -> Result<Catalog> {
        let history = next.join("history");
        fs::create_dir(&history).at(&history)?;
        for previous in self.original.packs() {
            let path = root.join("history").join(previous.filename());
            fs::hard_link(&path, history.join(previous.filename())).at(path)?;
        }
        write_synced(&history.join(self.pack.filename()), &self.bytes)?;
        write_synced(&next.join("history.json"), &self.inventory.bytes()?)?;
        for file in self
            .original
            .files()
            .filter(|f| f.pack.is_none() && !self.names.contains(f.name()))
        {
            let path = next.join(file.name());
            fs::write(&path, file.sql()).at(path)?;
        }
        let staged = self.original.reload(next)?;
        staged.verify_repack(self.original)?;
        Ok(staged)
    }

    fn retire_loose(&self, root: &Path, mut recovery: TempDir) -> Result<()> {
        for file in self
            .original
            .files()
            .filter(|file| self.names.contains(file.name()))
        {
            let source = root.join(file.name());
            let claimed = recovery.path().join(file.name());
            fs::rename(&source, &claimed).at(source)?;
            // Drop must preserve a claimed editor replacement, even on unwinding.
            recovery.disable_cleanup(true);
            discard_verified(&claimed, file.sql()).map_err(|source| Error::Recovery {
                path: claimed,
                source: Box::new(source),
            })?;
            recovery.disable_cleanup(false);
        }
        let path = recovery.path().to_owned();
        recovery.close().at(path)
    }
}

fn discard_verified(claimed: &Path, sql: &str) -> Result<()> {
    if !fs::symlink_metadata(claimed).at(claimed)?.is_file()
        || fs::read(claimed).at(claimed)? != sql.as_bytes()
    {
        return Err(Error::Validation("file changed during packing".into()));
    }
    fs::remove_file(claimed).at(claimed)
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = fs::File::create_new(path).at(path)?;
    file.write_all(bytes).at(path)?;
    file.sync_all().at(path)
}

fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path).at(path)?.sync_all().at(path)
}

fn private_directory(parent: &Path, prefix: &str) -> Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent).at(parent)
}
