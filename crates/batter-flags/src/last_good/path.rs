use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{DirectoryError, format::LIMIT};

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

    pub(crate) fn file(&self) -> PathBuf {
        self.directory.join(&self.name)
    }

    pub(crate) fn temporary(&self) -> PathBuf {
        self.directory.join(format!("{}.tmp", self.name))
    }

    // A crashed writer can leave a probe behind. Each attempt needs a distinct name.
    fn probe(&self) -> PathBuf {
        static ATTEMPT: AtomicU64 = AtomicU64::new(0);
        let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        self.directory.join(format!(
            "{}.probe-{}-{nanos}-{attempt}",
            self.name,
            std::process::id()
        ))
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
    /// Checks that the directory exists and that this process can create
    /// and remove a file in it, then reads the last-good file if it is a
    /// regular file. This blocks; call it from a blocking initializer.
    pub fn open(path: SnapshotFilePath) -> Result<Self, DirectoryError> {
        let metadata = std::fs::metadata(path.directory()).map_err(|_| DirectoryError::Missing)?;
        if !metadata.is_dir() {
            return Err(DirectoryError::NotADirectory);
        }
        // Permission bits say nothing about ownership, ACLs or a read-only
        // mount, so prove the operations a persist needs.
        prove_writable(&path)?;
        let initial = read_bounded(&path.file());
        Ok(Self { path, initial })
    }

    pub(crate) fn path(&self) -> &SnapshotFilePath {
        &self.path
    }

    pub(crate) fn initial(&self) -> &Initial {
        &self.initial
    }
}

fn prove_writable(path: &SnapshotFilePath) -> Result<(), DirectoryError> {
    for _ in 0..PROBE_ATTEMPTS {
        let probe = path.probe();
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&probe);
        match created {
            Ok(file) => {
                drop(file);
                return std::fs::remove_file(&probe).map_err(|_| DirectoryError::NotWritable);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(DirectoryError::NotWritable),
        }
    }
    Err(DirectoryError::NotWritable)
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

// Open nonblocking before checking the file type. A substituted FIFO could otherwise hang
// startup.
pub(crate) fn read_bounded(path: &Path) -> Initial {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Initial::Absent,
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
