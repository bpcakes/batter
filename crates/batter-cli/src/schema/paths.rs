use super::inputs::Config;
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

pub(super) const INDEX_DIR: &str = "target/batter";
pub(super) const INDEX_FILE: &str = "target/batter/schema.json";
pub(super) const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;
pub(super) const MAX_INPUT_ENTRIES: usize = 100_000;
const MAX_INPUT_DEPTH: usize = 64;
const STREAM_BUFFER_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    pub(crate) fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PathKind {
    Any,
    File,
    Directory,
}

pub(super) struct ValidatedPath {
    pub relative: PathBuf,
    pub id: FileId,
}

pub(super) struct ProjectPaths<'a> {
    root: &'a Path,
    target_id: Option<FileId>,
    index_dir_id: Option<FileId>,
    index_file_id: Option<FileId>,
}

impl<'a> ProjectPaths<'a> {
    pub fn open(root: &'a Path) -> Result<Self> {
        ensure!(
            root.is_dir(),
            "schema project directory does not exist: {}",
            root.display()
        );
        check_target_no_symlinks(root, Path::new(INDEX_FILE))?;
        Ok(Self {
            root,
            target_id: existing_id(root, Path::new("target"))?,
            index_dir_id: existing_id(root, Path::new(INDEX_DIR))?,
            index_file_id: existing_id(root, Path::new(INDEX_FILE))?,
        })
    }

    pub fn validate_input(&self, path: &Path, expected: PathKind) -> Result<ValidatedPath> {
        let normalized = normalize_relative(path)?;
        let mut current = self.root.to_path_buf();
        let mut last = None;
        for component in normalized.components() {
            let parent = current.clone();
            current.push(component);
            let metadata = fs::symlink_metadata(&current)
                .with_context(|| format!("reading input {}", normalized.display()))?;
            ensure!(
                !metadata.file_type().is_symlink(),
                "symbolic link in schema input path: {}",
                normalized.display()
            );
            let id = FileId::from_metadata(&metadata);
            self.reject_index_alias(&normalized, id)?;
            ensure!(
                has_entry(&parent, component.as_os_str())
                    .with_context(|| format!("reading input {}", normalized.display()))?,
                "schema input {} must use the exact on-disk name of each path component",
                normalized.display()
            );
            last = Some((metadata, id));
        }
        let (metadata, id) =
            last.with_context(|| format!("empty input path: {}", normalized.display()))?;
        ensure!(
            self.target_id != Some(id),
            "schema input {} overlaps the generated index under {INDEX_DIR}",
            normalized.display()
        );
        match expected {
            PathKind::File => ensure!(
                metadata.is_file(),
                "expected a regular file at {}",
                normalized.display()
            ),
            PathKind::Directory => ensure!(
                metadata.is_dir(),
                "expected a directory at {}",
                normalized.display()
            ),
            PathKind::Any => ensure!(
                metadata.is_file() || metadata.is_dir(),
                "expected a regular file or directory at {}",
                normalized.display()
            ),
        }
        Ok(ValidatedPath {
            relative: normalized,
            id,
        })
    }

    pub fn hash_paths<'p>(
        &self,
        domain: &[u8],
        paths: impl IntoIterator<Item = &'p Path>,
        budget: &mut HashBudget,
        nested_repositories: &mut BTreeSet<PathBuf>,
    ) -> Result<String> {
        let mut hash = Sha256::new();
        hash.update(domain);
        let paths: Vec<_> = paths.into_iter().collect();
        hash.update((paths.len() as u64).to_le_bytes());
        for path in paths {
            self.hash_entry(path, 0, &mut hash, budget, nested_repositories)
                .with_context(|| format!("reading input {}", path.display()))?;
        }
        Ok(hex(hash.finalize().as_slice()))
    }

    fn reject_index_alias(&self, relative: &Path, id: FileId) -> Result<()> {
        ensure!(
            self.index_dir_id != Some(id) && self.index_file_id != Some(id),
            "schema input {} overlaps the generated index under {INDEX_DIR}",
            relative.display()
        );
        Ok(())
    }

    fn hash_entry(
        &self,
        relative: &Path,
        depth: usize,
        hash: &mut Sha256,
        budget: &mut HashBudget,
        nested_repositories: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        ensure!(
            depth <= MAX_INPUT_DEPTH,
            "schema input directory depth exceeds {MAX_INPUT_DEPTH}"
        );
        budget.take_entry()?;
        let full = self.root.join(relative);
        let metadata = fs::symlink_metadata(&full)?;
        let id = FileId::from_metadata(&metadata);
        self.reject_index_alias(relative, id)?;
        frame(
            hash,
            relative
                .to_str()
                .context("non-UTF-8 input path")?
                .as_bytes(),
        );
        if metadata.is_file() {
            let executable = u8::from((metadata.permissions().mode() & 0o100) != 0);
            hash_file(&full, metadata.len(), executable, hash, budget)?;
        } else {
            ensure!(
                metadata.is_dir(),
                "expected a regular file or directory at {}",
                relative.display()
            );
            hash.update(b"directory");
            let git_marker = crate::git::git_marker_id(self.root, relative)?;
            if git_marker.is_some() {
                nested_repositories.insert(relative.to_path_buf());
            }
            let mut children = Vec::new();
            for item in fs::read_dir(&full)? {
                let entry = item?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("non-UTF-8 input path"))?;
                // Repository metadata is not schema input; the directory is labelled as nested.
                if is_git_marker(&full, &name, git_marker)? {
                    continue;
                }
                ensure!(
                    children.len() < budget.remaining_entries,
                    "schema input entry count exceeds budget"
                );
                children.push(name);
            }
            children.sort();
            hash.update((children.len() as u64).to_le_bytes());
            for child in children {
                self.hash_entry(
                    &relative.join(child),
                    depth + 1,
                    hash,
                    budget,
                    nested_repositories,
                )?;
            }
        }
        Ok(())
    }
}

pub(super) struct HashBudget {
    remaining_bytes: u64,
    remaining_entries: usize,
}

impl HashBudget {
    pub fn standard() -> Self {
        Self::new(MAX_INPUT_BYTES, MAX_INPUT_ENTRIES)
    }

    pub fn new(remaining_bytes: u64, remaining_entries: usize) -> Self {
        Self {
            remaining_bytes,
            remaining_entries,
        }
    }

    fn take_entry(&mut self) -> Result<()> {
        self.remaining_entries = self
            .remaining_entries
            .checked_sub(1)
            .context("schema input entry count exceeds budget")?;
        Ok(())
    }

    fn take_bytes(&mut self, count: u64) -> Result<()> {
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(count)
            .context("schema input bytes exceed budget")?;
        Ok(())
    }
}

fn existing_id(root: &Path, relative: &Path) -> Result<Option<FileId>> {
    match fs::symlink_metadata(root.join(relative)) {
        Ok(metadata) => Ok(Some(FileId::from_metadata(&metadata))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("checking schema index path {}", relative.display()))
        }
    }
}

fn is_git_marker(dir: &Path, name: &str, marker: Option<FileId>) -> Result<bool> {
    let Some(marker) = marker else {
        return Ok(false);
    };
    if !name.eq_ignore_ascii_case(".git") {
        return Ok(false);
    }
    Ok(FileId::from_metadata(&fs::symlink_metadata(dir.join(name))?) == marker)
}

pub(super) fn normalize_relative(path: &Path) -> Result<PathBuf> {
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "use project-relative input paths: {}",
        path.display()
    );
    let normalized: PathBuf = path.components().collect();
    ensure!(
        normalized.to_str().is_some(),
        "non-UTF-8 input path: {}",
        path.display()
    );
    let index_dir = Path::new(INDEX_DIR);
    ensure!(
        !index_dir.starts_with(&normalized) && !normalized.starts_with(index_dir),
        "schema input {} overlaps the generated index under {INDEX_DIR}",
        normalized.display()
    );
    Ok(normalized)
}

// Case-insensitive filesystems resolve another spelling, but Git pathspecs and
// case-sensitive checkouts do not, so labels need the stored name.
fn has_entry(dir: &Path, name: &OsStr) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        if entry?.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn check_target_no_symlinks(root: &Path, relative: &Path) -> Result<()> {
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                ensure!(
                    !metadata.file_type().is_symlink(),
                    "symbolic link in schema index path: {}",
                    relative.display()
                );
                if index + 1 < components.len() {
                    ensure!(
                        metadata.is_dir(),
                        "expected a directory in schema index path: {}",
                        relative.display()
                    );
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("checking schema index path {}", relative.display()));
            }
        }
    }
    Ok(())
}

pub(super) fn read_bounded(path: &Path, limit: u64, label: &str) -> Result<Vec<u8>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => bail!("{label} is missing"),
        Err(error) => return Err(error).with_context(|| format!("reading {label}")),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {label}"))?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{label} exceeds {} MiB",
        limit / (1024 * 1024)
    );
    Ok(bytes)
}

fn hash_file(
    full: &Path,
    expected_len: u64,
    executable: u8,
    hash: &mut Sha256,
    budget: &mut HashBudget,
) -> Result<()> {
    budget.take_bytes(expected_len)?;
    hash.update(b"file");
    hash.update([executable]);
    hash.update(expected_len.to_le_bytes());
    let mut file = File::open(full)?;
    let mut buffer = [0_u8; STREAM_BUFFER_BYTES];
    let mut total = 0_u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .context("schema input file size overflow")?;
        ensure!(total <= expected_len, "schema input changed while reading");
        hash.update(&buffer[..count]);
    }
    ensure!(total == expected_len, "schema input changed while reading");
    Ok(())
}

pub(super) fn managed_paths(config: &Config) -> Vec<&Path> {
    config
        .managed
        .values()
        .flat_map(|objects| {
            objects
                .routines
                .as_deref()
                .into_iter()
                .chain(objects.triggers.iter().map(PathBuf::as_path))
        })
        .collect()
}

fn frame(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

pub(super) fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(value, "{byte:02x}").expect("writing to a string cannot fail");
    }
    value
}
