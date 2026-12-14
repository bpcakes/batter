//! Resolve one SQLx migration bundle from loose files and immutable history packs.

mod archive;
mod build;
mod directory;
mod error;
mod format;
#[cfg(feature = "pack")]
mod pack;
#[cfg(all(test, feature = "pack"))]
mod tests;

pub use archive::Pack;
pub use build::embed;
pub use error::Error;
#[cfg(feature = "pack")]
pub use pack::PendingPack;

use archive::Inventory;
use directory::Directory;
use error::{IoResult, Result};
use sha2::{Digest, Sha384};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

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
    name: String,
    version: i64,
    direction: Direction,
    sql: String,
    pack: Option<String>,
}

impl File {
    /// Original filename relative to the SQLx directory.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// SQLx's numeric identity, independent of zero padding.
    pub fn version(&self) -> i64 {
        self.version
    }

    /// SQLx execution direction.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Unmodified UTF-8 input to SQLx.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// SHA-256 of the containing pack, absent for loose files.
    pub fn pack(&self) -> Option<&str> {
        self.pack.as_deref()
    }

    /// The stock SQLx checksum, before any consumer-specific normalization.
    pub fn checksum(&self) -> String {
        hex(&Sha384::digest(self.sql.as_bytes()))
    }
}

/// A complete bundle in numeric version order, with up before down.
#[derive(Debug, Default)]
pub struct Catalog {
    inventory: Option<Inventory>,
    files: BTreeMap<(i64, Direction), Arc<File>>,
}

impl Catalog {
    /// Validate a plain directory and create its required, initially empty history inventory.
    pub fn init(root: impl AsRef<Path>) -> Result<()> {
        let root = root.as_ref();
        Self::read(root, Layout::Initializing, None)?;
        use std::io::Write;
        let path = root.join("history.json");
        fs::File::create_new(&path)
            .at(&path)?
            .write_all(&Inventory::default().bytes()?)
            .at(path)?;
        Ok(())
    }

    /// Resolve an adopted bundle. Even an empty history requires a tracked inventory.
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Adopted, None)
    }

    /// Resolve only the archived files so a version allocator can diagnose conflicting loose names.
    pub fn archived(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Archived, None)
    }

    /// Read a pre-adoption release, ignoring regular non-SQL metadata but refusing history paths.
    pub fn plain(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Plain, None)
    }

    /// Load another adopted snapshot, rechecking every digest and sharing the
    /// validated SQL of identical packs with this catalog.
    pub fn reload(&self, root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Adopted, Some(self))
    }

    fn read(root: &Path, layout: Layout, previous: Option<&Self>) -> Result<Self> {
        Self::resolve(&Directory::reader(root)?, layout, previous)
    }

    fn resolve(directory: &Directory<'_>, layout: Layout, previous: Option<&Self>) -> Result<Self> {
        let root = directory.path();
        let mut catalog = Self::default();
        if matches!(layout, Layout::Adopted | Layout::Archived) {
            let inventory = Inventory::load(root)?;
            let shared = previous.map_or(0, |old| catalog.share_prefix(old, &inventory));
            for (index, pack) in inventory.packs.iter().enumerate() {
                let bytes = pack.verified_bytes(root)?;
                if index < shared {
                    continue;
                }
                for (name, sql) in pack.decode(&bytes)? {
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
                .ok_or_else(|| Error::Validation("missing down suffix".into()))?
                .to_owned()
                + ".up.sql";
            if !catalog
                .files
                .get(&(file.version, Direction::Up))
                .is_some_and(|other| other.name == up && other.pack == file.pack)
            {
                return Err(Error::Validation(format!(
                    "orphan or split rollback {} (expected {up} in the same source)",
                    file.name
                )));
            }
        }
        Ok(catalog)
    }

    fn share_prefix(&mut self, old: &Self, inventory: &Inventory) -> usize {
        let shared: BTreeSet<_> = old
            .packs()
            .iter()
            .zip(&inventory.packs)
            .take_while(|(old, new)| old == new)
            .map(|(pack, _)| pack.sha256())
            .collect();
        for (key, file) in &old.files {
            if file.pack().is_some_and(|digest| shared.contains(digest)) {
                self.files.insert(*key, Arc::clone(file));
            }
        }
        shared.len()
    }

    fn read_loose(&mut self, root: &Path, layout: Layout) -> Result<()> {
        let scan = self.scan_loose(root, layout);
        // A pack can replace the inventory and retire loose files even during a failed scan.
        if let Some(before) = &self.inventory
            && before.packs != Inventory::load(root)?.packs
        {
            return Err(Error::InventoryChanged);
        }
        scan
    }

    fn scan_loose(&mut self, root: &Path, layout: Layout) -> Result<()> {
        for item in fs::read_dir(root).at(root)? {
            let item = item.at(root)?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| Error::Validation("non-UTF-8 filename".into()))?;
            if matches!(name.as_str(), "history" | "history.json") {
                if self.inventory.is_none() {
                    return Err(Error::Validation(format!(
                        "unexpected {name} in plain bundle"
                    )));
                }
                continue;
            }
            if !item.file_type().at(item.path())?.is_file() {
                return Err(Error::Validation(format!(
                    "expected a regular file: {name}"
                )));
            }
            if matches!(name.as_str(), ".gitkeep" | ".DS_Store")
                || name.ends_with(".md")
                || (matches!(layout, Layout::Plain) && !name.ends_with(".sql"))
            {
                continue;
            }
            let path = item.path();
            let bytes = fs::read(&path).at(path)?;
            let sql = String::from_utf8(bytes)
                .map_err(|_| Error::Validation(format!("invalid UTF-8 in {name}")))?;
            Self::insert(&mut self.files, name, sql, None)?;
        }
        Ok(())
    }

    fn insert(
        files: &mut BTreeMap<(i64, Direction), Arc<File>>,
        name: String,
        sql: String,
        pack: Option<String>,
    ) -> Result<()> {
        let (version, direction) = parse_name(&name)?;
        if let Some(other) = files.get(&(version, direction)) {
            return Err(Error::Validation(format!(
                "duplicate migration version {version}: {} and {name}",
                other.name
            )));
        }
        files.insert(
            (version, direction),
            Arc::new(File {
                name,
                version,
                direction,
                sql,
                pack,
            }),
        );
        Ok(())
    }

    /// Iterate over the logical SQLx directory.
    pub fn files(&self) -> impl ExactSizeIterator<Item = &File> {
        self.files.values().map(Arc::as_ref)
    }

    /// Look up the forward or rollback file by version.
    pub fn get(&self, version: i64, direction: Direction) -> Option<&File> {
        self.files.get(&(version, direction)).map(Arc::as_ref)
    }

    /// The append-only inventory in publication order.
    pub fn packs(&self) -> &[Pack] {
        self.inventory.as_ref().map_or(&[], |i| i.packs.as_slice())
    }

    /// Reconstruct the flat directory in a new location. Never reuse an existing directory.
    pub fn export(&self, destination: impl AsRef<Path>) -> Result<()> {
        let destination = destination.as_ref();
        fs::create_dir(destination).at(destination)?;
        for file in self.files() {
            let path = destination.join(&file.name);
            fs::write(&path, &file.sql).at(path)?;
        }
        Ok(())
    }

    /// Check a storage-only change. All logical files and prior packs must survive unchanged.
    pub fn verify_repack(&self, base: &Self) -> Result<()> {
        if base.inventory.is_some() && self.inventory.is_none() {
            return Err(Error::Validation(
                "cannot remove history.json from an adopted bundle".into(),
            ));
        }
        if !self.packs().starts_with(base.packs()) {
            return Err(Error::Validation(
                "history inventory is not append-only".into(),
            ));
        }
        for old in base.files() {
            self.require(old)?;
        }
        if self.files.len() != base.files.len() {
            return Err(Error::Validation(
                "new migrations mixed with packing".into(),
            ));
        }
        Ok(())
    }

    /// Check that a pack contains every file from its release except those in earlier packs.
    pub fn verify_release(&self, index: usize, release: &Self) -> Result<()> {
        let pack = self
            .packs()
            .get(index)
            .ok_or_else(|| Error::Validation("unknown pack".into()))?;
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
            if file.pack.as_ref() != Some(&pack.sha256) {
                return Err(Error::Validation(format!(
                    "{} is missing from release pack {}",
                    file.name, pack.revision
                )));
            }
            matched += 1;
        }
        if pack.files != matched {
            return Err(Error::Validation(format!(
                "pack contains files absent from release {}",
                pack.revision
            )));
        }
        Ok(())
    }

    fn require(&self, expected: &File) -> Result<&File> {
        let file = self
            .get(expected.version, expected.direction)
            .ok_or_else(|| Error::Validation(format!("missing {}", expected.name)))?;
        if file.name != expected.name || file.sql != expected.sql {
            return Err(Error::Validation(format!(
                "migration {} changed or was renamed to {}",
                expected.name, file.name
            )));
        }
        Ok(file)
    }
}

fn parse_name(name: &str) -> Result<(i64, Direction)> {
    let (version, description) = name
        .split_once('_')
        .ok_or_else(|| Error::Validation(format!("invalid migration {name}")))?;
    if !(version.bytes().all(|ch| ch.is_ascii_digit())
        && description.ends_with(".sql")
        && description
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch)))
    {
        return Err(Error::Validation(format!(
            "invalid migration filename {name}"
        )));
    }
    let version = version
        .parse::<i64>()
        .map_err(|_| Error::Validation(format!("invalid version in {name}")))?;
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
