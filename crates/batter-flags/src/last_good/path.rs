use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use rustix::{
    fs::{AtFlags, Mode, OFlags, open, openat, renameat, unlinkat},
    io::Errno,
};

use super::{DirectoryError, PersistFailure, format::LIMIT};

const SUFFIX: &str = ".bfsn";

/// The last-good file's location: an absolute directory and a plain file
/// name of 6 to 64 ASCII letters, digits, `.`, `_` or `-`, not starting with
/// `.` and ending with `.bfsn`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotFilePath {
    directory: PathBuf,
    name: String,
}

impl SnapshotFilePath {
    /// Validates the location. Nothing is touched on disk.
    pub fn new(directory: impl Into<PathBuf>, name: &str) -> Result<Self, DirectoryError> {
        let directory = directory.into();
        if !directory.is_absolute() {
            return Err(DirectoryError::NotAbsolute);
        }
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"._-".contains(&byte);
        if name.len() <= SUFFIX.len()
            || name.len() > 64
            || name.starts_with('.')
            || !name.ends_with(SUFFIX)
            || !name.bytes().all(allowed)
        {
            return Err(DirectoryError::InvalidName);
        }
        Ok(Self {
            directory,
            name: name.to_owned(),
        })
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    #[cfg(test)]
    pub(crate) fn file(&self) -> PathBuf {
        self.directory.join(&self.name)
    }

    // A crashed writer can leave a probe behind. Each attempt needs a distinct name.
    fn probe(&self) -> String {
        static ATTEMPT: AtomicU64 = AtomicU64::new(0);
        let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!(
            "{}.probe-{}-{nanos}-{attempt}",
            self.name,
            std::process::id()
        )
    }
}

const PROBE_ATTEMPTS: usize = 4;

pub(crate) enum Initial {
    Absent,
    Read { bytes: Vec<u8>, file: File },
    Unreadable,
}

impl Initial {
    // Keep the startup descriptor open to prevent inode reuse. Compare the bytes as well to
    // detect in-place edits.
    pub(super) fn still_names(&self, file: &File, bytes: &[u8]) -> std::io::Result<bool> {
        let Self::Read {
            bytes: initial,
            file: startup,
        } = self
        else {
            return Ok(false);
        };
        if bytes != initial {
            return Ok(false);
        }
        let then = startup.metadata()?;
        let now = file.metadata()?;
        Ok((then.dev(), then.ino()) == (now.dev(), now.ino()))
    }
}

/// Opened last-good directory and its startup contents. An unusable directory fails
/// initialization. A missing, damaged or foreign file does not. Formatting omits file contents.
///
/// ```no_run
/// use batter_flags::control_plane::{SnapshotDirectory, SnapshotFilePath};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let path = SnapshotFilePath::new("/var/lib/service/flags", "last-good.bfsn")?;
/// let directory = SnapshotDirectory::open(path)?;
/// # let _ = directory;
/// # Ok(())
/// # }
/// ```
pub struct SnapshotDirectory {
    path: SnapshotFilePath,
    initial: Initial,
}

impl SnapshotDirectory {
    /// Opens the directory for reading, proves it can create and remove a file,
    /// then reads the last-good file if regular. Call this from a blocking initializer.
    pub fn open(path: SnapshotFilePath) -> Result<Self, DirectoryError> {
        let directory = OpenDirectory::open(&path)?;
        directory.prove_writable()?;
        let initial = directory.read();
        Ok(Self { path, initial })
    }

    pub(crate) fn path(&self) -> &SnapshotFilePath {
        &self.path
    }

    pub(crate) fn initial(&self) -> &Initial {
        &self.initial
    }
}

impl std::fmt::Debug for SnapshotDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let initial = match &self.initial {
            Initial::Absent => "absent".to_owned(),
            Initial::Read { bytes, .. } => format!("{} bytes", bytes.len()),
            Initial::Unreadable => "unreadable".to_owned(),
        };
        f.debug_struct("SnapshotDirectory")
            .field("path", &self.path)
            .field("initial", &initial)
            .finish()
    }
}

struct OpenDirectory<'a> {
    file: File,
    path: &'a SnapshotFilePath,
}

impl<'a> OpenDirectory<'a> {
    fn open(path: &'a SnapshotFilePath) -> Result<Self, DirectoryError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let file = open(path.directory(), flags, Mode::empty()).map_err(|error| match error {
            Errno::NOTDIR => DirectoryError::NotADirectory,
            _ => DirectoryError::Missing,
        })?;
        Ok(Self {
            file: file.into(),
            path,
        })
    }

    fn create(&self, name: &str) -> rustix::io::Result<File> {
        openat(
            &self.file,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(File::from)
    }

    fn remove(&self, name: &str) -> rustix::io::Result<()> {
        unlinkat(&self.file, name, AtFlags::empty())
    }

    fn prove_writable(&self) -> Result<(), DirectoryError> {
        for _ in 0..PROBE_ATTEMPTS {
            let probe = self.path.probe();
            match self.create(&probe) {
                Ok(file) => {
                    drop(file);
                    return self.remove(&probe).map_err(|_| DirectoryError::NotWritable);
                }
                Err(Errno::EXIST) => {}
                Err(_) => return Err(DirectoryError::NotWritable),
            }
        }
        Err(DirectoryError::NotWritable)
    }

    fn read(&self) -> Initial {
        // A FIFO can stall the open itself, before the file type is known.
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let file = match openat(&self.file, self.path.name.as_str(), flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Initial::Absent,
            Err(_) => return Initial::Unreadable,
        };
        match file.metadata() {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) | Err(_) => return Initial::Unreadable,
        }
        let mut bytes = Vec::new();
        match (&file).take(LIMIT as u64 + 1).read_to_end(&mut bytes) {
            Ok(_) => Initial::Read { bytes, file },
            Err(_) => Initial::Unreadable,
        }
    }
}

// A parent symlink can change after the version check. Lock, inspect, replace and
// sync through the same descriptor for the whole attempt.
pub(super) struct LockedDirectory<'a>(OpenDirectory<'a>);

impl<'a> LockedDirectory<'a> {
    pub(super) fn acquire(path: &'a SnapshotFilePath) -> Result<(Self, Initial), PersistFailure> {
        let directory = OpenDirectory::open(path).map_err(|_| PersistFailure::Io)?;
        match directory.file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(PersistFailure::Busy),
            Err(std::fs::TryLockError::Error(_)) => return Err(PersistFailure::Io),
        }
        let current = directory.read();
        Ok((Self(directory), current))
    }

    pub(super) fn replace(self, bytes: &[u8]) -> Result<(), PersistFailure> {
        let directory = &self.0;
        let name = directory.path.name.as_str();
        let temporary = format!("{name}.tmp");
        match directory.remove(&temporary) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(_) => return Err(PersistFailure::Io),
        }
        let mut file = directory
            .create(&temporary)
            .map_err(|_| PersistFailure::Io)?;
        file.write_all(bytes).map_err(|_| PersistFailure::Io)?;
        file.sync_all().map_err(|_| PersistFailure::Io)?;
        drop(file);
        renameat(&directory.file, temporary.as_str(), &directory.file, name)
            .map_err(|_| PersistFailure::Io)?;
        self.sync()
    }

    pub(super) fn sync(self) -> Result<(), PersistFailure> {
        self.0
            .file
            .sync_all()
            .map_err(|_| PersistFailure::NotDurable)
    }
}
