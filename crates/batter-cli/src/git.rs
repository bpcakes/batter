mod tree;

use anyhow::{Context, Result, bail, ensure};
use batter_migrations::{ArchivedCatalog, Catalog};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use tree::GitTree;

fn git_output(worktree: Option<&Path>, args: &[&str]) -> Result<Output> {
    let mut command = Command::new("git");
    if let Some(root) = worktree {
        command.current_dir(root);
    }
    command.args(args).output().context("running git")
}

fn git_bytes(args: &[&str]) -> Result<Vec<u8>> {
    git_bytes_in(None, args)
}

fn git_bytes_in(worktree: Option<&Path>, args: &[&str]) -> Result<Vec<u8>> {
    let output = git_output(worktree, args)?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn git(args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_bytes(args)?)?)
}

fn git_in(worktree: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_bytes_in(Some(worktree), args)?)?)
}

pub(crate) fn commit(revision: &str) -> Result<String> {
    Ok(git(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{revision}^{{commit}}"),
    ])?
    .trim()
    .to_owned())
}

struct WorktreePath {
    root: PathBuf,
    relative: String,
}

fn worktree_path(path: &Path) -> Result<WorktreePath> {
    let top = git(&["rev-parse", "--show-toplevel"])?;
    let root = Path::new(top.trim_end_matches('\n')).canonicalize()?;
    // A historical path may have disappeared. Resolve host aliases like
    // /var on macOS, but never let checkout links redirect a Git tree lookup.
    let mut resolved = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        if part == Component::ParentDir {
            resolved.pop();
        } else {
            resolved.push(part);
            if resolved.is_symlink() {
                ensure!(
                    !resolved.starts_with(&root),
                    "symbolic link in migration path: {}",
                    resolved.display()
                );
                resolved = resolved.canonicalize()?;
            }
        }
    }
    let relative = resolved
        .strip_prefix(&root)
        .context("migration directory outside the worktree")?;
    let relative = relative.to_str().context("non-UTF-8 directory")?.to_owned();
    Ok(WorktreePath { root, relative })
}

fn directory(path: &Path) -> Result<String> {
    Ok(worktree_path(path)?.relative)
}

pub(crate) fn check_release(path: &Path, revision: &str) -> Result<String> {
    let head = check_ancestor(revision, "HEAD")?;
    let target = worktree_path(path)?;
    let pathspec = if target.relative.is_empty() {
        "."
    } else {
        target.relative.as_str()
    };
    let status = git_in(
        &target.root,
        &[
            "--literal-pathspecs",
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            pathspec,
        ],
    )?;
    ensure!(
        status.is_empty(),
        "commit the reader and any migration changes before packing"
    );
    Ok(head)
}

pub(crate) fn check_ancestor(revision: &str, target: &str) -> Result<String> {
    let commit = commit(target)?;
    let output = git_output(None, &["merge-base", "--is-ancestor", revision, &commit])?;
    match output.status.code() {
        Some(0) => Ok(commit),
        Some(1) => bail!("release {revision} must be an ancestor of {target}"),
        _ => bail!(
            "git merge-base failed for release {revision} and {target} ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

pub(crate) fn check_pack_not_ignored(path: &Path, filename: &str) -> Result<()> {
    let target = worktree_path(path)?;
    let pack = if target.relative.is_empty() {
        format!("history/{filename}")
    } else {
        format!("{}/history/{filename}", target.relative)
    };
    // git check-ignore takes literal pathnames and rejects --literal-pathspecs.
    let output = git_output(Some(&target.root), &["check-ignore", "--", &pack])?;
    match output.status.code() {
        Some(1) => Ok(()),
        Some(0) => bail!("git ignores {pack}; allow history packs before packing"),
        _ => bail!(
            "git check-ignore failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

pub(crate) enum Snapshot<'a> {
    Inspect,
    Compare(&'a Catalog),
    BeforePack(&'a Catalog),
}

pub(crate) fn archived_catalog(path: &Path, revision: &str) -> Result<ArchivedCatalog> {
    let tree = GitTree::open(path, revision)?;
    let catalog = ArchivedCatalog::load_from(&tree)?;
    tree.finish()?;
    Ok(catalog)
}

pub(crate) fn catalog(path: &Path, revision: &str, mode: Snapshot<'_>) -> Result<Catalog> {
    let tree = GitTree::open(path, revision)?;
    if !tree.has_root_entry("history.json") {
        ensure!(
            !matches!(mode, Snapshot::BeforePack(_)),
            "commit history.json before packing"
        );
        let catalog = Catalog::plain_from(&tree)?;
        tree.finish()?;
        return Ok(catalog);
    }
    let catalog = match mode {
        Snapshot::Compare(current) | Snapshot::BeforePack(current) => current.reload_from(&tree)?,
        Snapshot::Inspect => Catalog::load_from(&tree)?,
    };
    tree.finish()?;
    Ok(catalog)
}
