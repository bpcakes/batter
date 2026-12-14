use std::io;
use std::path::{Path, PathBuf};

pub(crate) type Result<T> = std::result::Result<T, Error>;

/// A migration catalog, archive, or build output failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A publication is in progress or invalidated the snapshot. Reload before retrying.
    #[error("migration inventory changed or is being published. Retry after packing finishes")]
    InventoryChanged,
    /// Only an adopted catalog can publish packs.
    #[cfg(feature = "pack")]
    #[error("packing requires a catalog loaded with history.json")]
    NotAdopted,
    /// A moved loose file could not be safely discarded.
    #[cfg(feature = "pack")]
    #[error("packing stopped, recover the file at {}", path.display())]
    Recovery {
        /// Retained original or editor replacement.
        path: PathBuf,
        /// The verification or removal failure.
        #[source]
        source: Box<Error>,
    },
    /// An invalid input, layout, or release comparison.
    #[error("{0}")]
    Validation(String),
    /// The inventory or archive contents violate the storage contract.
    #[error("{0}")]
    Integrity(String),
    /// The history inventory could not be decoded or serialized.
    #[error("invalid history.json: {0}")]
    Inventory(String),
    /// A pack's compressed bytes do not match its inventory digest.
    #[error("digest mismatch for {0}")]
    DigestMismatch(String),
    /// The compressed archive exceeds the format limit.
    #[error("compressed pack exceeds 64 MiB")]
    CompressedLimit,
    /// The uncompressed tar stream exceeds the format limit.
    #[error("expanded pack exceeds 64 MiB, select an earlier release")]
    ExpandedLimit,
    /// The in-memory archive stream could not be encoded or decoded.
    #[error("invalid migration archive")]
    Archive(#[source] io::Error),
    /// Writing Cargo build script directives failed.
    #[error("writing Cargo build script directives")]
    BuildScript(#[source] io::Error),
    /// A filesystem operation failed.
    #[error("accessing {}", path.display())]
    Io {
        /// The affected file or directory.
        path: PathBuf,
        /// Underlying operating system error.
        #[source]
        source: io::Error,
    },
}

pub(crate) trait IoResult<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T>;
}

impl<T> IoResult<T> for io::Result<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.as_ref().to_owned(),
            source,
        })
    }
}
