use crate::archive::Inventory;
use crate::directory::Directory;
use crate::error::Result;
use crate::file::{FileMap, insert_file, verify_rollbacks};
use crate::source::BundleSource;
use crate::{Catalog, Direction, File, Pack};
use std::collections::{BTreeMap, BTreeSet};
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

pub(crate) fn load_packs(
    source: &(impl BundleSource + ?Sized),
    previous: Option<&Catalog>,
) -> Result<(Inventory, FileMap)> {
    let inventory = Inventory::load(source)?;
    let mut files = BTreeMap::new();
    let shared = previous.map_or(0, |old| share_prefix(&mut files, old, &inventory));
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

fn share_prefix(files: &mut FileMap, old: &Catalog, inventory: &Inventory) -> usize {
    let shared: BTreeSet<_> = old
        .packs()
        .iter()
        .zip(&inventory.packs)
        .take_while(|(old, new)| old == new)
        .map(|(pack, _)| pack.sha256())
        .collect();
    for (key, file) in &old.files {
        if file.pack().is_some_and(|digest| shared.contains(digest)) {
            files.insert(*key, Arc::clone(file));
        }
    }
    shared.len()
}
