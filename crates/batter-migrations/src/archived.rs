use crate::archive::{Inventory, Pack, load_packs};
use crate::directory::Directory;
use crate::error::Result;
use crate::file::{Direction, File, FileMap, verify_rollbacks};
use crate::source::BundleSource;
use std::path::Path;
use std::sync::Arc;

/// Archived files from an adopted bundle, without scanning loose SQL.
#[derive(Debug)]
pub struct ArchivedCatalog {
    inventory: Inventory,
    files: FileMap,
}

impl ArchivedCatalog {
    /// Resolve only the archived files so a version allocator can diagnose conflicting loose names.
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        let directory = Directory::reader(root.as_ref())?;
        Self::load_from(&directory)
    }

    /// Resolve only the archived files from a custom bundle source.
    pub fn load_from(source: &(impl BundleSource + ?Sized)) -> Result<Self> {
        let (inventory, files) = load_packs(source, None)?;
        verify_rollbacks(&files)?;
        Ok(Self { inventory, files })
    }

    /// Iterate over the archived files in numeric version order, with up before down.
    pub fn files(&self) -> impl ExactSizeIterator<Item = &File> {
        self.files.values().map(Arc::as_ref)
    }

    /// Look up an archived forward or rollback file by version.
    pub fn get(&self, version: i64, direction: Direction) -> Option<&File> {
        self.files.get(&(version, direction)).map(Arc::as_ref)
    }

    /// The append-only inventory in publication order.
    pub fn packs(&self) -> &[Pack] {
        self.inventory.packs.as_slice()
    }
}
