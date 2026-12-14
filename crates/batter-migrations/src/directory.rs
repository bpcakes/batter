use crate::Error;
use crate::error::{IoResult, Result};
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

// The directory inode survives the publisher's atomic replacement of history.json.
pub(super) struct Directory<'a> {
    root: &'a Path,
    handle: File,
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
        })
    }

    pub(super) fn reader(root: &'a Path) -> Result<Self> {
        let directory = Self::open(root)?;
        match directory.handle.try_lock_shared() {
            Ok(()) => Ok(directory),
            Err(TryLockError::WouldBlock) => Err(Error::InventoryChanged),
            // Read-only filesystems without locks still get the inventory recheck.
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Unsupported => Ok(directory),
            Err(TryLockError::Error(source)) => Err(Error::Io {
                path: root.to_owned(),
                source,
            }),
        }
    }

    pub(super) fn path(&self) -> &Path {
        self.root
    }

    #[cfg(feature = "pack")]
    pub(super) fn writer(root: &'a Path) -> Result<Self> {
        let directory = Self::open(root)?;
        directory.handle.lock().at(root)?;
        Ok(directory)
    }

    #[cfg(feature = "pack")]
    pub(super) fn sync(&self) -> Result<()> {
        self.handle.sync_all().at(self.root)
    }
}
