use crate::Error;
use crate::error::{IoResult, Result};
use crate::source::{BundleSource, EntryKind, SourceEntry};
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

// The directory inode survives the publisher's atomic replacement of history.json.
pub(super) struct Directory<'a> {
    root: &'a Path,
    handle: File,
    locked: bool,
}

impl<'a> Directory<'a> {
    pub(super) fn validate_root(root: &Path) -> Result<()> {
        let normalized: PathBuf = root.components().collect();
        if !fs::symlink_metadata(&normalized).at(root)?.is_dir() {
            return Err(Error::Validation("expected a migration directory".into()));
        }
        Ok(())
    }

    fn open(root: &'a Path) -> Result<Self> {
        Self::validate_root(root)?;
        Ok(Self {
            root,
            handle: File::open(root).at(root)?,
            locked: false,
        })
    }

    pub(super) fn reader(root: &'a Path) -> Result<Self> {
        let mut directory = Self::open(root)?;
        match directory.handle.try_lock_shared() {
            Ok(()) => {
                directory.locked = true;
                Ok(directory)
            }
            Err(TryLockError::WouldBlock) => Err(Error::InventoryChanged),
            // Read-only filesystems without locks still get the inventory recheck.
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Unsupported => Ok(directory),
            Err(TryLockError::Error(source)) => Err(Error::Io {
                path: root.to_owned(),
                source,
            }),
        }
    }

    pub(super) fn writer(root: &'a Path) -> Result<Self> {
        let mut directory = Self::open(root)?;
        directory.handle.lock().at(root)?;
        directory.locked = true;
        Ok(directory)
    }

    pub(super) fn is_locked(&self) -> bool {
        self.locked
    }

    pub(super) fn sync(&self) -> Result<()> {
        self.handle.sync_all().at(self.root)
    }
}

impl Drop for Directory<'_> {
    fn drop(&mut self) {
        // A concurrent fork can retain the open file description until exec.
        if self.locked {
            let _ = self.handle.unlock();
        }
    }
}

fn kind_of(file_type: fs::FileType) -> EntryKind {
    if file_type.is_file() {
        EntryKind::File
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::Other
    }
}

fn read_entries(directory: &Path) -> Result<Vec<SourceEntry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(directory).at(directory)? {
        let item = item.at(directory)?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| Error::Validation("non-UTF-8 filename".into()))?;
        let kind = kind_of(item.file_type().at(item.path())?);
        entries.push(SourceEntry { name, kind });
    }
    Ok(entries)
}

impl BundleSource for Directory<'_> {
    fn root_entry_kind(&self, name: &str) -> Result<Option<EntryKind>> {
        let path = self.root.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => Ok(Some(kind_of(metadata.file_type()))),
            Err(source) if source.kind() == ErrorKind::NotFound => Ok(None),
            Err(source) => Err(Error::Io { path, source }),
        }
    }

    fn root_entries(&self) -> Result<Vec<SourceEntry>> {
        read_entries(self.root)
    }

    fn history_entries(&self) -> Result<Vec<SourceEntry>> {
        read_entries(&self.root.join("history"))
    }

    fn read_root_file(&self, name: &str) -> Result<Vec<u8>> {
        let path = self.root.join(name);
        fs::read(&path).at(path)
    }

    fn read_history_file(&self, name: &str, limit: u64) -> Result<Vec<u8>> {
        let path = self.root.join("history").join(name);
        let file = File::open(&path).at(&path)?;
        let size = file.metadata().at(&path)?.len();
        if size > limit {
            return Err(Error::CompressedLimit);
        }
        let mut bytes = Vec::with_capacity(size as usize + 1);
        file.take(limit + 1).read_to_end(&mut bytes).at(&path)?;
        if bytes.len() as u64 > limit {
            return Err(Error::CompressedLimit);
        }
        Ok(bytes)
    }
}

#[cfg(unix)]
#[test]
fn writer_lock_ends_even_if_a_subprocess_inherits_the_handle() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let writer = Directory::writer(dir.path())?;
    let inherited = writer.handle.try_clone()?;
    assert!(matches!(
        Directory::reader(dir.path()),
        Err(Error::InventoryChanged)
    ));
    drop(writer);
    let _reader = Directory::reader(dir.path())?;
    drop(inherited);
    Ok(())
}
