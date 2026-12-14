//! Resolve one SQLx migration bundle from loose files and immutable history packs.

mod archive;
mod archived;
mod build;
mod directory;
mod error;
mod file;
mod format;
#[cfg(feature = "pack")]
mod pack;
mod source;
#[cfg(all(test, feature = "pack"))]
mod tests;

pub use archive::Pack;
pub use archived::ArchivedCatalog;
pub use build::Embedder;
pub use error::Error;
pub use file::{Direction, File};
#[cfg(feature = "pack")]
pub use pack::PendingPack;
pub use source::{BundleSource, EntryKind, SourceEntry};

use archive::Inventory;
use archived::load_packs;
use directory::Directory;
use error::{IoResult, Result};
use file::{FileMap, hex, insert_file, parse_name, verify_rollbacks};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Layout {
    Plain,
    Initializing,
    Adopted,
}

#[derive(Clone, Copy)]
enum Consistency {
    Static,
    RecheckInventory,
}

/// A complete bundle in numeric version order, with up before down.
#[derive(Debug)]
pub struct Catalog {
    inventory: Option<Inventory>,
    files: FileMap,
}

impl Catalog {
    /// Validate a plain directory and create its required, initially empty history inventory.
    pub fn init(root: impl AsRef<Path>) -> Result<()> {
        let root = root.as_ref();
        let directory = Directory::writer(root)?;
        Self::resolve(&directory, Layout::Initializing, None)?;
        use std::io::Write;
        let bytes = Inventory::default().bytes()?;
        let path = root.join("history.json");
        let mut file = fs::File::create_new(&path).at(&path)?;
        let written = file
            .write_all(&bytes)
            .and_then(|()| file.sync_all())
            .at(&path);
        if let Err(error) = written {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        directory.sync()
    }

    /// Resolve an adopted bundle. Even an empty history requires a tracked inventory.
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Adopted, None)
    }

    /// Resolve an adopted bundle from a custom source.
    pub fn load_from(source: &(impl BundleSource + ?Sized)) -> Result<Self> {
        Self::resolve_source(source, Layout::Adopted, None, Consistency::Static)
    }

    /// Resolve only the archived files so a version allocator can diagnose conflicting loose names.
    pub fn archived(root: impl AsRef<Path>) -> Result<ArchivedCatalog> {
        ArchivedCatalog::load(root)
    }

    /// Read a pre-adoption release, ignoring regular non-SQL metadata but refusing history paths.
    pub fn plain(root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Plain, None)
    }

    /// Read a pre-adoption release from a custom source, ignoring regular non-SQL metadata.
    pub fn plain_from(source: &(impl BundleSource + ?Sized)) -> Result<Self> {
        Self::resolve_source(source, Layout::Plain, None, Consistency::Static)
    }

    /// Load another adopted snapshot, rechecking every digest and sharing the
    /// validated SQL of identical packs with this catalog.
    pub fn reload(&self, root: impl AsRef<Path>) -> Result<Self> {
        Self::read(root.as_ref(), Layout::Adopted, Some(self))
    }

    /// Load another adopted snapshot from a custom source, sharing verified pack members.
    pub fn reload_from(&self, source: &(impl BundleSource + ?Sized)) -> Result<Self> {
        Self::resolve_source(source, Layout::Adopted, Some(self), Consistency::Static)
    }

    fn read(root: &Path, layout: Layout, previous: Option<&Self>) -> Result<Self> {
        Self::resolve(&Directory::reader(root)?, layout, previous)
    }

    fn resolve(directory: &Directory<'_>, layout: Layout, previous: Option<&Self>) -> Result<Self> {
        Self::resolve_source(directory, layout, previous, Consistency::RecheckInventory)
    }

    fn resolve_source(
        source: &(impl BundleSource + ?Sized),
        layout: Layout,
        previous: Option<&Self>,
        consistency: Consistency,
    ) -> Result<Self> {
        let mut catalog = if matches!(layout, Layout::Adopted) {
            let (inventory, files) = load_packs(source, previous)?;
            Self {
                inventory: Some(inventory),
                files,
            }
        } else {
            Self {
                inventory: None,
                files: BTreeMap::new(),
            }
        };
        catalog.read_loose(source, layout, consistency)?;
        verify_rollbacks(&catalog.files)?;
        Ok(catalog)
    }

    fn read_loose(
        &mut self,
        source: &(impl BundleSource + ?Sized),
        layout: Layout,
        consistency: Consistency,
    ) -> Result<()> {
        let scan = self.scan_loose(source, layout);
        // A pack can replace the inventory and retire loose files even during a failed scan.
        if matches!(consistency, Consistency::RecheckInventory)
            && let Some(before) = &self.inventory
            && before.packs != Inventory::load(source)?.packs
        {
            return Err(Error::InventoryChanged);
        }
        scan
    }

    fn scan_loose(&mut self, source: &(impl BundleSource + ?Sized), layout: Layout) -> Result<()> {
        for entry in source.root_entries()? {
            let name = entry.name;
            if matches!(name.as_str(), "history" | "history.json") {
                if self.inventory.is_none() {
                    return Err(Error::Validation(format!(
                        "unexpected {name} in plain bundle"
                    )));
                }
                continue;
            }
            if entry.kind != EntryKind::File {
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
            let bytes = source.read_root_file(&name)?;
            let sql = String::from_utf8(bytes)
                .map_err(|_| Error::Validation(format!("invalid UTF-8 in {name}")))?;
            insert_file(&mut self.files, name, sql, None)?;
        }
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
