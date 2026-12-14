use super::GitBundle;
use anyhow::{Context, Result, bail, ensure};
use batter_migrations::{BundleSource, EntryKind, Error, SourceEntry};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};

enum GitNode {
    File(String),
    Dir(BTreeMap<String, GitNode>),
    Other,
}

impl GitNode {
    fn kind(&self) -> EntryKind {
        match self {
            Self::File(_) => EntryKind::File,
            Self::Dir(_) => EntryKind::Directory,
            Self::Other => EntryKind::Other,
        }
    }
}

pub(super) struct GitTree<'a> {
    worktree: &'a Path,
    root: BTreeMap<String, GitNode>,
    non_utf8_root: bool,
    non_utf8_history: bool,
    batch: RefCell<Option<CatFile>>,
}

impl<'a> GitTree<'a> {
    pub(super) fn open(bundle: &'a GitBundle, revision: &str) -> Result<Self> {
        let tree_spec = format!("{}:{}", bundle.commit(revision)?, bundle.relative());
        let listing = bundle.git_bytes(&["ls-tree", "--full-tree", "-rz", &tree_spec])?;
        let mut tree = Self {
            worktree: bundle.root(),
            root: BTreeMap::new(),
            non_utf8_root: false,
            non_utf8_history: false,
            batch: RefCell::new(None),
        };
        for raw_entry in listing.split(|&byte| byte == 0) {
            if raw_entry.is_empty() {
                continue;
            }
            let split = raw_entry
                .iter()
                .position(|&byte| byte == b'\t')
                .context("invalid git tree")?;
            let metadata = std::str::from_utf8(&raw_entry[..split]).context("invalid git tree")?;
            let raw_name = &raw_entry[split + 1..];
            let Ok(filename) = std::str::from_utf8(raw_name) else {
                if raw_name.starts_with(b"history/") {
                    tree.non_utf8_history = true;
                    // Record the directory even when it holds only non-UTF-8 entries so
                    // empty inventories and plain bundles still see it.
                    tree.root
                        .entry("history".to_owned())
                        .or_insert_with(|| GitNode::Dir(BTreeMap::new()));
                } else {
                    tree.non_utf8_root = true;
                }
                continue;
            };
            let node = match metadata
                .strip_prefix("100644 blob ")
                .or_else(|| metadata.strip_prefix("100755 blob "))
            {
                Some(oid) => GitNode::File(oid.to_owned()),
                None => GitNode::Other,
            };
            insert_node(&mut tree.root, filename, node)?;
        }
        Ok(tree)
    }

    pub(super) fn has_root_entry(&self, name: &str) -> bool {
        self.root.contains_key(name)
    }

    fn read_blob(&self, name: &str, oid: &str, limit: Option<u64>) -> Result<Vec<u8>, Error> {
        let mut guard = self.batch.borrow_mut();
        if guard.is_none() {
            *guard = Some(CatFile::spawn(self.worktree, name)?);
        }
        guard
            .as_mut()
            .expect("cat-file process initialized")
            .read_blob(name, oid, limit)
    }

    pub(super) fn finish(self) -> Result<()> {
        if let Some(batch) = self.batch.into_inner() {
            batch.finish()?;
        }
        Ok(())
    }
}

fn insert_node(root: &mut BTreeMap<String, GitNode>, path: &str, leaf: GitNode) -> Result<()> {
    let segments: Vec<_> = path.split('/').collect();
    ensure!(
        !segments.is_empty()
            && segments
                .iter()
                .all(|part| !part.is_empty() && !matches!(*part, "." | "..")),
        "invalid git path"
    );
    let mut current = root;
    for dir in &segments[..segments.len() - 1] {
        let entry = current
            .entry((*dir).to_owned())
            .or_insert_with(|| GitNode::Dir(BTreeMap::new()));
        match entry {
            GitNode::Dir(children) => current = children,
            _ => bail!("invalid git tree"),
        }
    }
    let name = segments[segments.len() - 1].to_owned();
    ensure!(current.insert(name, leaf).is_none(), "duplicate git path");
    Ok(())
}

impl BundleSource for GitTree<'_> {
    fn root_entry_kind(&self, name: &str) -> Result<Option<EntryKind>, Error> {
        Ok(self.root.get(name).map(GitNode::kind))
    }

    fn root_entries(&self) -> Result<Vec<SourceEntry>, Error> {
        if self.non_utf8_root {
            return Err(Error::Validation("non-UTF-8 filename".into()));
        }
        Ok(self
            .root
            .iter()
            .map(|(name, node)| SourceEntry::new(name.clone(), node.kind()))
            .collect())
    }

    fn history_entries(&self) -> Result<Vec<SourceEntry>, Error> {
        if self.non_utf8_history {
            return Err(Error::Validation("non-UTF-8 filename".into()));
        }
        let Some(GitNode::Dir(entries)) = self.root.get("history") else {
            return Err(Error::Integrity("expected history directory".into()));
        };
        Ok(entries
            .iter()
            .map(|(name, node)| SourceEntry::new(name.clone(), node.kind()))
            .collect())
    }

    fn read_root_file(&self, name: &str) -> Result<Vec<u8>, Error> {
        let Some(GitNode::File(oid)) = self.root.get(name) else {
            return Err(io_other(name, "missing git blob"));
        };
        self.read_blob(name, oid, None)
    }

    fn read_history_file(&self, name: &str, limit: u64) -> Result<Vec<u8>, Error> {
        let Some(GitNode::Dir(entries)) = self.root.get("history") else {
            return Err(Error::Integrity("expected history directory".into()));
        };
        let Some(GitNode::File(oid)) = entries.get(name) else {
            return Err(io_other(name, "missing git blob"));
        };
        self.read_blob(name, oid, Some(limit))
    }
}

// Read raw Git blobs directly from git cat-file --batch. Archives and checkouts
// may substitute attributes or line endings, and tempdirs leak host-FS quirks.
struct CatFile {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: Option<ChildStderr>,
    kill_on_drop: bool,
    reaped: bool,
}

impl CatFile {
    fn spawn(worktree: &Path, name: &str) -> Result<Self, Error> {
        let mut child = Command::new("git")
            .current_dir(worktree)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| io_error(name, source))?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| io_other(name, "missing git stdout"))?,
        );
        let stderr = child.stderr.take();
        Ok(Self {
            child,
            stdin,
            stdout,
            stderr,
            kill_on_drop: false,
            reaped: false,
        })
    }

    fn read_blob(&mut self, name: &str, oid: &str, limit: Option<u64>) -> Result<Vec<u8>, Error> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io_other(name, "git cat-file input closed"))?;
        writeln!(stdin, "{oid}").map_err(|source| {
            self.kill_on_drop = true;
            io_error(name, source)
        })?;
        stdin.flush().map_err(|source| {
            self.kill_on_drop = true;
            io_error(name, source)
        })?;
        let mut line = String::new();
        self.stdout.read_line(&mut line).map_err(|source| {
            self.kill_on_drop = true;
            io_error(name, source)
        })?;
        let Some(len) = line
            .trim_end()
            .strip_prefix(&format!("{oid} blob "))
            .and_then(|value| value.parse::<u64>().ok())
        else {
            self.kill_on_drop = true;
            return Err(io_other(name, "missing git blob"));
        };
        if let Some(max) = limit
            && len > max
        {
            self.kill_on_drop = true;
            return Err(Error::CompressedLimit);
        }
        let size = usize::try_from(len).map_err(|_| {
            self.kill_on_drop = true;
            Error::CompressedLimit
        })?;
        let mut bytes = vec![0; size];
        self.stdout.read_exact(&mut bytes).map_err(|source| {
            self.kill_on_drop = true;
            io_error(name, source)
        })?;
        let mut delimiter = [0];
        self.stdout.read_exact(&mut delimiter).map_err(|source| {
            self.kill_on_drop = true;
            io_error(name, source)
        })?;
        if delimiter[0] != b'\n' {
            self.kill_on_drop = true;
            return Err(io_other(name, "truncated git blob"));
        }
        Ok(bytes)
    }

    fn finish(mut self) -> Result<()> {
        drop(self.stdin.take());
        let mut stderr = String::new();
        if let Some(mut stream) = self.stderr.take() {
            let _ = stream.read_to_string(&mut stderr);
        }
        let status = self.child.wait()?;
        self.reaped = true;
        ensure!(status.success(), "git cat-file failed: {}", stderr.trim());
        Ok(())
    }
}

impl Drop for CatFile {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        drop(self.stdin.take());
        if self.kill_on_drop {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn io_error(name: &str, source: io::Error) -> Error {
    Error::Io {
        path: PathBuf::from(name),
        source,
    }
}

fn io_other(name: &str, message: &str) -> Error {
    io_error(name, io::Error::other(message))
}
