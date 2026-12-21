use crate::error::Result;

/// Classification of an entry directly inside a bundle directory or `history/`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A subdirectory.
    Directory,
    /// A symbolic link or other non-regular entry.
    Other,
}

/// One direct entry in a bundle root or its `history/` subdirectory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceEntry {
    /// Entry filename relative to its enclosing directory.
    pub name: String,
    /// Entry type without following symbolic links.
    pub kind: EntryKind,
}

impl SourceEntry {
    /// Create a direct entry descriptor.
    pub fn new(name: impl Into<String>, kind: EntryKind) -> Self {
        Self {
            name: name.into(),
            kind,
        }
    }
}

/// Read-only access to one migration bundle, such as a directory or Git tree.
pub trait BundleSource {
    /// Inspect a direct root entry without following symbolic links, or `None` if absent.
    fn root_entry_kind(&self, name: &str) -> Result<Option<EntryKind>>;

    /// List direct entries in the bundle root without following symbolic links.
    fn root_entries(&self) -> Result<Vec<SourceEntry>>;

    /// List direct entries in `history/` without following symbolic links.
    fn history_entries(&self) -> Result<Vec<SourceEntry>>;

    /// Read a direct regular file in the bundle root.
    fn read_root_file(&self, name: &str) -> Result<Vec<u8>>;

    /// Read a regular file inside `history/`, returning [`crate::Error::CompressedLimit`] if over `limit`.
    fn read_history_file(&self, name: &str, limit: u64) -> Result<Vec<u8>>;
}
