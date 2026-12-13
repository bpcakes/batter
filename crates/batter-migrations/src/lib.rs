//! Resolve one SQLx migration bundle from loose files and immutable history packs.

mod archive;
mod build;
#[cfg(test)]
mod tests;

pub use archive::{Pack, PendingPack};
pub use build::embed;

use anyhow::{Context, Result, bail, ensure};
use archive::Inventory;
use sha2::{Digest, Sha384};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

enum Layout {
    Plain,
    Initializing,
    Adopted,
    Archived,
}

/// Which half of a migration to inspect.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// A simple or reversible forward file.
    Up,
    /// A reversible rollback file.
    Down,
}

/// A validated SQL file, including its original spelling and transaction marker.
#[derive(Debug)]
pub struct File {
    /// Original filename relative to the SQLx directory.
    pub name: String,
    /// SQLx's numeric identity, independent of zero padding.
    pub version: i64,
    /// SQLx execution direction.
    pub direction: Direction,
    /// Unmodified UTF-8 input to SQLx.
    pub sql: String,
    /// SHA-256 of the containing pack, absent for loose files.
    pub pack: Option<String>,
}

impl File {
    /// The stock SQLx checksum, before any consumer-specific normalization.
    pub fn checksum(&self) -> String {
        hex(&Sha384::digest(self.sql.as_bytes()))
    }
}

/// A complete bundle in numeric version order, with up before down.
#[derive(Debug, Default)]
pub struct Catalog {
    inventory: Option<Inventory>,
    files: BTreeMap<(i64, Direction), File>,
}

impl Catalog {
    /// Validate a plain directory and create its required, initially empty history inventory.
    pub fn init(root: impl AsRef<Path>) -> Result<()> {
        let root = root.as_ref();
        Self::read(root, Layout::Initializing)?;
        use std::io::Write;
        fs::File::create_new(root.join("history.json"))?
            .write_all(&Inventory::default().bytes()?)?;
        Ok(())
    }

    /// Resolve an adopted bundle. Even an empty history requires a tracked inventory.
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Adopted)
    }

    /// Resolve only the archived files so a version allocator can diagnose conflicting loose names.
    pub fn archived(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Archived)
    }

    /// Read a pre-adoption release, ignoring regular non-SQL metadata but refusing history paths.
    pub fn plain(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Plain)
    }

    fn read(root: &Path, layout: Layout) -> Result<Self> {
        let normalized: PathBuf = root.components().collect();
        ensure!(
            fs::symlink_metadata(&normalized)?.is_dir(),
            "expected a migration directory"
        );
        let mut catalog = Self::default();
        if matches!(layout, Layout::Adopted | Layout::Archived) {
            let inventory = Inventory::load(root)?;
            for pack in &inventory.packs {
                for (name, sql) in pack.read(root)? {
                    Self::insert(&mut catalog.files, name, sql, Some(pack.sha256.clone()))?;
                }
            }
            catalog.inventory = Some(inventory);
        }
        if !matches!(layout, Layout::Archived) {
            catalog.read_loose(root, layout)?;
        }
        for file in catalog
            .files
            .values()
            .filter(|f| f.direction == Direction::Down)
        {
            let up = file
                .name
                .strip_suffix(".down.sql")
                .context("missing down suffix")?
                .to_owned()
                + ".up.sql";
            ensure!(
                catalog
                    .files
                    .get(&(file.version, Direction::Up))
                    .is_some_and(|other| other.name == up && other.pack == file.pack),
                "orphan or split rollback {} (expected {up} in the same source)",
                file.name
            );
        }
        Ok(catalog)
    }

    fn read_loose(&mut self, root: &Path, layout: Layout) -> Result<()> {
        for item in fs::read_dir(root)? {
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("non-UTF-8 filename"))?;
            if matches!(name.as_str(), "history" | "history.json") {
                ensure!(
                    self.inventory.is_some(),
                    "unexpected {name} in plain bundle"
                );
                continue;
            }
            ensure!(
                item.file_type()?.is_file(),
                "expected a regular file: {name}"
            );
            if matches!(name.as_str(), ".gitkeep" | ".DS_Store")
                || name.ends_with(".md")
                || (matches!(layout, Layout::Plain) && !name.ends_with(".sql"))
            {
                continue;
            }
            let sql = fs::read_to_string(item.path()).with_context(|| format!("reading {name}"))?;
            Self::insert(&mut self.files, name, sql, None)?;
        }
        // A pack can replace the inventory and retire loose files between the two reads.
        if let Some(before) = &self.inventory {
            ensure!(
                before.packs == Inventory::load(root)?.packs,
                "migration inventory changed during resolution, retry"
            );
        }
        Ok(())
    }

    fn insert(
        files: &mut BTreeMap<(i64, Direction), File>,
        name: String,
        sql: String,
        pack: Option<String>,
    ) -> Result<()> {
        let (version, direction) = parse_name(&name)?;
        if let Some(other) = files.get(&(version, direction)) {
            bail!(
                "duplicate migration version {version}: {} and {name}",
                other.name
            );
        }
        files.insert(
            (version, direction),
            File {
                name,
                version,
                direction,
                sql,
                pack,
            },
        );
        Ok(())
    }

    /// Iterate over the logical SQLx directory.
    pub fn files(&self) -> impl ExactSizeIterator<Item = &File> {
        self.files.values()
    }

    /// Look up the forward or rollback file by version.
    pub fn get(&self, version: i64, direction: Direction) -> Option<&File> {
        self.files.get(&(version, direction))
    }

    /// The append-only inventory in publication order.
    pub fn packs(&self) -> &[Pack] {
        self.inventory.as_ref().map_or(&[], |i| i.packs.as_slice())
    }

    /// Reconstruct the flat directory in a new location. Never reuse an existing directory.
    pub fn export(&self, destination: impl AsRef<Path>) -> Result<()> {
        let destination = destination.as_ref();
        fs::create_dir(destination)
            .with_context(|| format!("creating {}", destination.display()))?;
        for file in self.files() {
            fs::write(destination.join(&file.name), &file.sql)?;
        }
        Ok(())
    }

    /// Check a storage-only change. All logical files and prior packs must survive unchanged.
    pub fn verify_repack(&self, base: &Self) -> Result<()> {
        ensure!(
            base.inventory.is_none() || self.inventory.is_some(),
            "cannot remove history.json from an adopted bundle"
        );
        ensure!(
            self.packs().starts_with(base.packs()),
            "history inventory is not append-only"
        );
        for old in base.files() {
            self.require(old)?;
        }
        ensure!(
            self.files.len() == base.files.len(),
            "new migrations mixed with packing"
        );
        Ok(())
    }

    /// Check that a pack contains every file from its release except those in earlier packs.
    pub fn verify_release(&self, index: usize, release: &Self) -> Result<()> {
        let pack = self.packs().get(index).context("unknown pack")?;
        let earlier = &self.packs()[..index];
        let mut matched = 0;
        for expected in release.files() {
            let file = self.require(expected)?;
            if earlier
                .iter()
                .any(|old| file.pack.as_ref() == Some(&old.sha256))
            {
                continue;
            }
            ensure!(
                file.pack.as_ref() == Some(&pack.sha256),
                "{} is missing from release pack {}",
                file.name,
                pack.revision
            );
            matched += 1;
        }
        ensure!(
            pack.files == matched,
            "pack contains files absent from release {}",
            pack.revision
        );
        Ok(())
    }

    fn require(&self, expected: &File) -> Result<&File> {
        let file = self
            .get(expected.version, expected.direction)
            .with_context(|| format!("missing {}", expected.name))?;
        ensure!(
            file.name == expected.name && file.sql == expected.sql,
            "migration {} changed or was renamed to {}",
            expected.name,
            file.name
        );
        Ok(file)
    }

    /// Select precisely the released files still loose, preserving complete reversible pairs.
    pub fn prepare_pack(&self, release: &Self, revision: &str) -> Result<PendingPack> {
        let mut entries = BTreeMap::new();
        for released in release.files() {
            let file = self.require(released)?;
            if file.pack.is_some() {
                continue;
            }
            if self.get(file.version, Direction::Down).is_some()
                && release.get(file.version, Direction::Down).is_none()
            {
                bail!("release splits reversible version {}", file.version);
            }
            entries.insert(file.name.as_str(), file.sql.as_bytes());
        }
        self.inventory
            .as_ref()
            .unwrap_or(&Inventory::default())
            .append(revision, entries)
    }
}

fn parse_name(name: &str) -> Result<(i64, Direction)> {
    let (version, description) = name
        .split_once('_')
        .with_context(|| format!("invalid migration {name}"))?;
    ensure!(
        version.bytes().all(|ch| ch.is_ascii_digit())
            && description.ends_with(".sql")
            && description
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch)),
        "invalid migration filename {name}"
    );
    let version = version
        .parse::<i64>()
        .with_context(|| format!("invalid version in {name}"))?;
    Ok((
        version,
        if name.ends_with(".down.sql") {
            Direction::Down
        } else {
            Direction::Up
        },
    ))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing to a string cannot fail");
    }
    result
}
