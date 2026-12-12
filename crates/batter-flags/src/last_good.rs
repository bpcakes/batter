pub(crate) mod format;
mod path;
mod persist;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use batter_flags_core::{
    DeclarationFingerprint, FlagKey, Version,
    low_level::{Base, CandidateRow, Provenance, Snapshot, SnapshotRejection},
};

use self::format::EntryValue;
pub(crate) use self::path::Initial;
#[cfg(test)]
pub(crate) use self::path::read_bounded;
pub use self::path::{SnapshotDirectory, SnapshotFilePath};
pub(crate) use self::persist::{Persister, StatusReader};

/// Why a snapshot directory cannot be used. Startup fails on these.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum DirectoryError {
    /// The directory path is relative.
    #[error("the last-good directory must be an absolute path")]
    NotAbsolute,
    /// The file name is outside its grammar.
    #[error("the last-good file name must be 1 to 64 ASCII letters, digits, `.`, `_` or `-`")]
    InvalidName,
    /// The directory does not exist or cannot be read.
    #[error("the last-good directory does not exist or cannot be read")]
    Missing,
    /// The path is not a directory.
    #[error("the last-good path is not a directory")]
    NotADirectory,
    /// This process cannot create and remove a file in the directory.
    #[error("the last-good directory is not writable by this process")]
    NotWritable,
}

/// Why the file found at startup published nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum FileProblem {
    /// The file could not be read.
    #[error("the last-good file could not be read")]
    Unreadable,
    /// The file is larger than 1 MiB.
    #[error("the last-good file is larger than its limit")]
    TooLarge,
    /// The file ends before its structure does.
    #[error("the last-good file is truncated")]
    Truncated,
    /// Bytes follow the trailer.
    #[error("the last-good file has trailing bytes")]
    TrailingBytes,
    /// The trailer does not match the content.
    #[error("the last-good file does not match its checksum")]
    Tampered,
    /// The magic or a field is malformed.
    #[error("the last-good file is malformed")]
    Malformed,
    /// The file uses a format version this build does not read.
    #[error("the last-good file uses an unsupported format version")]
    UnsupportedVersion,
    /// The file was written for another settings prefix or process kind.
    #[error("the last-good file was written for another process scope")]
    Foreign,
    /// The entries are structurally invalid.
    #[error("the last-good file's entries are invalid")]
    Rejected(SnapshotRejection),
}

/// Why a persist did not write. It never changes a run's outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum PersistFailure {
    /// Another persist, in this process or another, holds the file.
    #[error("another writer holds the last-good file")]
    Busy,
    /// The persist did not finish within its sub-deadline.
    #[error("the last-good persist ran out of time")]
    Deadline,
    /// The file system refused a step before the rename; the file on disk
    /// is unchanged.
    #[error("the last-good persist failed")]
    Io,
    /// The file was replaced, but syncing its directory failed, so the new
    /// file may not survive a power loss. The write is retried.
    #[error("the last-good file was replaced but its durability is unconfirmed")]
    NotDurable,
    /// The snapshot does not fit the file's limit.
    #[error("the snapshot is too large for the last-good file")]
    TooLarge,
}

/// Persistence state captured under one lock. A failure remains visible only while its
/// publication is still waiting for a write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LastGoodStatus {
    /// No snapshot directory was configured.
    Disabled,
    /// Nothing waits to be written. `written` is the version this process
    /// last wrote, if it wrote one.
    UpToDate {
        /// The version this process last wrote.
        written: Option<Version>,
    },
    /// A publication waits to be written by a later run.
    Waiting {
        /// The waiting publication's version.
        version: Version,
        /// The version this process last wrote.
        written: Option<Version>,
        /// Why the last attempt to write it failed, if one did.
        last_failure: Option<PersistFailure>,
    },
    /// A write is in flight, possibly one a run's deadline abandoned that is
    /// still finishing in the background.
    Writing {
        /// The version being written.
        version: Version,
        /// The version this process last wrote.
        written: Option<Version>,
    },
    /// The latest publication does not fit the file, so it is not retried;
    /// a newer publication replaces it.
    TooLarge {
        /// The publication's version.
        version: Version,
        /// The version this process last wrote.
        written: Option<Version>,
    },
}

/// What the last-good file did at startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupFile {
    /// No directory was configured.
    Disabled,
    /// The directory holds no file: nothing was published from it.
    Missing,
    /// The file was published before the driver started.
    Published {
        /// The file's version.
        version: Version,
    },
    /// A file was found but could not be used, so nothing was published.
    Unusable(FileProblem),
}

pub(crate) fn scope_label(base: &Base) -> String {
    format!(
        "{}:{}",
        base.catalog().prefix().as_str(),
        base.process_kind().name()
    )
}

pub(crate) struct FileRead {
    pub(crate) version: Version,
    pub(crate) rows: Vec<CandidateRow>,
}

pub(crate) fn read_file(base: &Base, bytes: &[u8]) -> Result<FileRead, FileProblem> {
    let file = format::decode(bytes)?;
    if file.scope != scope_label(base) {
        return Err(FileProblem::Foreign);
    }
    let mut keys = HashSet::with_capacity(file.entries.len());
    if let Some(row) = file
        .entries
        .iter()
        .position(|entry| !keys.insert(entry.key.as_str()))
    {
        return Err(FileProblem::Rejected(SnapshotRejection::DuplicateKey {
            row,
        }));
    }
    let rows = file.entries.iter().filter_map(|entry| match &entry.value {
        EntryValue::Absent => None,
        EntryValue::State(state) => Some(
            CandidateRow::new(
                &entry.key,
                &entry.kind,
                &entry.value_type,
                Version::new(entry.updated_version),
                state,
            )
            .written_for(DeclarationFingerprint::from_bytes(entry.fingerprint)),
        ),
    });
    Ok(FileRead {
        version: Version::new(file.version),
        rows: rows.collect(),
    })
}

pub(crate) fn file_of(
    base: &Base,
    snapshot: &Snapshot,
    rows: &[CandidateRow],
) -> Option<format::FileSnapshot> {
    match snapshot.provenance() {
        Provenance::ControlPlane => {}
        Provenance::LastGoodFile => return None,
    }
    let catalog = base.catalog();
    let owned: HashSet<FlagKey> = catalog.owned_by(base.process_kind()).ok()?.collect();
    let held: HashSet<&str> = snapshot
        .held(batter_flags_core::Freshness::Fresh)
        .map(|(key, _)| key.as_str())
        .collect();
    // Carry engaged switches only. Replaying a held release after restart could defeat a
    // switch’s safe state.
    let carried: HashMap<_, _> = snapshot
        .carried()
        .filter(|carried| {
            carried.provenance() == Provenance::ControlPlane && carried.state().is_engaged()
        })
        .map(|kept| (kept.key().as_str(), kept))
        .collect();
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(declared) = catalog.declaration(row.key()) else {
            continue;
        };
        if !owned.contains(declared.key()) {
            continue;
        }
        let entry = |updated: Version, value: EntryValue| format::FileEntry {
            key: row.key().to_owned(),
            kind: declared.kind().as_str().to_owned(),
            value_type: declared.value_type().as_str().to_owned(),
            fingerprint: *declared.fingerprint().as_bytes(),
            updated_version: updated.get(),
            value,
        };
        if !held.contains(row.key()) {
            entries.push(entry(
                row.updated_version(),
                EntryValue::State(row.state_text().to_owned()),
            ));
        } else if let Some(kept) = carried.get(row.key()) {
            entries.push(entry(
                kept.since(),
                EntryValue::State(format!(
                    "{{\"encoding\":1,\"switch\":\"{}\"}}",
                    kept.state().as_str()
                )),
            ));
        } else {
            entries.push(entry(row.updated_version(), EntryValue::Absent));
        }
    }
    Some(format::FileSnapshot {
        scope: scope_label(base),
        catalog_digest: *catalog.digest().as_bytes(),
        manifest_digest: *catalog.manifest_digest().as_bytes(),
        version: snapshot.version().get(),
        entries,
    })
}

#[derive(Clone, Debug)]
pub(crate) enum LastGood {
    Off,
    File(Arc<SnapshotDirectory>),
}

#[cfg(test)]
mod tests;
