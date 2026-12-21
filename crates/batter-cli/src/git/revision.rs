use super::{git_in, git_output};
use crate::schema::FileId;
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) struct WatchedPaths {
    pub direct: BTreeSet<PathBuf>,
    pub catalogs: BTreeMap<PathBuf, FileId>,
    pub nested_repositories: BTreeSet<PathBuf>,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Revision {
    Commit { head: String },
    Dirty { head: String, input_digest: String },
    Worktree { input_digest: String },
}

impl Revision {
    pub(crate) fn label(&self, project: &str) -> String {
        match self {
            Self::Commit { head } => format!("{project}@{}", short_prefix(head, 10)),
            Self::Dirty { head, input_digest } => format!(
                "{project}@{}+dirty-{}",
                short_prefix(head, 10),
                short_prefix(input_digest, 12)
            ),
            Self::Worktree { input_digest } => {
                format!("{project}@worktree-{}", short_prefix(input_digest, 12))
            }
        }
    }
}

fn short_prefix(value: &str, max_len: usize) -> &str {
    value.get(..max_len).unwrap_or(value)
}

#[derive(Clone, Copy)]
enum IgnoredMode {
    Matching,
    Traditional,
}

impl IgnoredMode {
    fn flag(self) -> &'static str {
        match self {
            Self::Matching => "--ignored=matching",
            Self::Traditional => "--ignored=traditional",
        }
    }
}

pub(crate) fn revision(root: &Path, watched: &WatchedPaths, digest: &str) -> Result<Revision> {
    let inside = match Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(Revision::Worktree {
                input_digest: digest.to_owned(),
            });
        }
        Err(error) => return Err(error).context("running git"),
    };
    if !inside.status.success() || inside.stdout.trim_ascii() != b"true" {
        return Ok(Revision::Worktree {
            input_digest: digest.to_owned(),
        });
    }
    let head_output = git_output(
        Some(root),
        &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"],
    )?;
    if !head_output.status.success() {
        return Ok(Revision::Worktree {
            input_digest: digest.to_owned(),
        });
    }
    let head = String::from_utf8(head_output.stdout)?.trim().to_owned();
    // Parent git status omits paths inside submodules/nested repos; fall back to the digest label.
    if has_nested_git_repo(root, watched)? {
        return Ok(Revision::Worktree {
            input_digest: digest.to_owned(),
        });
    }
    if status_is_dirty(root, &watched.direct)? || catalogs_are_dirty(root, &watched.catalogs)? {
        Ok(Revision::Dirty {
            head,
            input_digest: digest.to_owned(),
        })
    } else {
        Ok(Revision::Commit { head })
    }
}

fn has_nested_git_repo(root: &Path, watched: &WatchedPaths) -> Result<bool> {
    if !watched.nested_repositories.is_empty() {
        return Ok(true);
    }
    let mut checked = BTreeSet::new();
    for path in watched.direct.iter().chain(watched.catalogs.keys()) {
        for ancestor in path.ancestors() {
            if ancestor.as_os_str().is_empty() || !checked.insert(ancestor) {
                break;
            }
            if git_marker_id(root, ancestor)?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(crate) fn git_marker_id(root: &Path, relative: &Path) -> Result<Option<FileId>> {
    match fs::symlink_metadata(root.join(relative).join(".git")) {
        Ok(metadata) => Ok(Some(FileId::from_metadata(&metadata))),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(error)
            .with_context(|| format!("checking nested git repository at {}", relative.display())),
    }
}

fn git_status<'a>(
    root: &Path,
    paths: impl IntoIterator<Item = &'a Path>,
    ignored: IgnoredMode,
) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "--literal-pathspecs",
            "status",
            "--porcelain=v1",
            "--no-renames",
            "--untracked-files=all",
            ignored.flag(),
            "-z",
            "--",
        ])
        .args(paths)
        .output()
        .context("running git")?;
    ensure!(
        output.status.success(),
        "failed to determine worktree status: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn status_is_dirty(root: &Path, paths: &BTreeSet<PathBuf>) -> Result<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    Ok(!git_status(
        root,
        paths.iter().map(PathBuf::as_path),
        IgnoredMode::Matching,
    )?
    .is_empty())
}

fn catalogs_are_dirty(root: &Path, catalogs: &BTreeMap<PathBuf, FileId>) -> Result<bool> {
    if catalogs.is_empty() {
        return Ok(false);
    }
    let stdout = git_status(
        root,
        catalogs.keys().map(PathBuf::as_path),
        IgnoredMode::Traditional,
    )?;
    if stdout.is_empty() {
        return Ok(false);
    }
    let prefix = git_in(Some(root), &["rev-parse", "--show-prefix"])?;
    let prefix = prefix.trim_end_matches(['\r', '\n']);
    for record in stdout.split(|&byte| byte == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(raw_path) = record.get(3..) else {
            return Ok(true);
        };
        let Ok(repo_path) = std::str::from_utf8(raw_path) else {
            return Ok(true);
        };
        let Some(relative) = repo_path.strip_prefix(prefix) else {
            return Ok(true);
        };
        if catalog_entry_affects_schema(root, relative, catalogs) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn catalog_entry_affects_schema(
    root: &Path,
    relative: &str,
    catalogs: &BTreeMap<PathBuf, FileId>,
) -> bool {
    let trailing_slash = relative.ends_with('/');
    let path = Path::new(relative.trim_end_matches('/'));
    let Some(inside) = strip_catalog_prefix(root, path, catalogs) else {
        return true;
    };
    if trailing_slash || inside.as_os_str().is_empty() {
        return true;
    }
    if inside == Path::new("history.json") {
        return true;
    }
    if let Ok(history_entry) = inside.strip_prefix("history") {
        let mut components = history_entry.components();
        let single = components.next().is_some() && components.next().is_none();
        return !(single && matches!(history_entry.to_str(), Some(".gitkeep" | ".DS_Store")));
    }
    let mut components = inside.components();
    let single = components.next().is_some() && components.next().is_none();
    !single || inside.to_str().is_none_or(|name| name.ends_with(".sql"))
}

fn strip_catalog_prefix<'a>(
    root: &Path,
    path: &'a Path,
    catalogs: &BTreeMap<PathBuf, FileId>,
) -> Option<&'a Path> {
    for catalog in catalogs.keys() {
        if let Ok(inside) = path.strip_prefix(catalog) {
            return Some(inside);
        }
    }
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        let Ok(metadata) = fs::symlink_metadata(root.join(&prefix)) else {
            break;
        };
        let id = FileId::from_metadata(&metadata);
        if catalogs.values().any(|known| *known == id) {
            return path.strip_prefix(&prefix).ok();
        }
    }
    None
}
