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

fn git_in(worktree: Option<&Path>, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_bytes_in(worktree, args)?)?)
}

fn commit_in(worktree: Option<&Path>, revision: &str) -> Result<String> {
    Ok(git_in(
        worktree,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{revision}^{{commit}}"),
        ],
    )?
    .trim()
    .to_owned())
}

pub(crate) fn revision(
    paths: &std::collections::BTreeSet<std::path::PathBuf>,
    digest: &str,
) -> Result<String> {
    let Ok(head) = commit_in(None, "HEAD") else {
        return Ok(format!("worktree-{}", &digest[..12]));
    };
    let status = Command::new("git")
        .args([
            "--literal-pathspecs",
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--",
        ])
        .args(paths)
        .output()?;
    ensure!(
        status.status.success(),
        "failed to determine worktree status"
    );
    if status.stdout.is_empty() {
        Ok(head)
    } else {
        Ok(format!("{head}+dirty-{}", &digest[..12]))
    }
}

pub(crate) struct GitBundle {
    root: PathBuf,
    relative: String,
}

impl GitBundle {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let top = git_in(None, &["rev-parse", "--show-toplevel"])?;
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
        Ok(Self { root, relative })
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn relative(&self) -> &str {
        &self.relative
    }

    pub(super) fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        git_bytes_in(Some(&self.root), args)
    }

    pub(crate) fn commit(&self, revision: &str) -> Result<String> {
        commit_in(Some(&self.root), revision)
    }

    pub(crate) fn check_release(&self, revision: &str) -> Result<String> {
        let head = self.check_ancestor(revision, "HEAD")?;
        let pathspec = if self.relative.is_empty() {
            "."
        } else {
            self.relative.as_str()
        };
        let status = git_in(
            Some(&self.root),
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

    pub(crate) fn check_ancestor(&self, revision: &str, target: &str) -> Result<String> {
        let commit = self.commit(target)?;
        let output = git_output(
            Some(&self.root),
            &["merge-base", "--is-ancestor", revision, &commit],
        )?;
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

    pub(crate) fn check_pack_not_ignored(&self, filename: &str) -> Result<()> {
        let pack = if self.relative.is_empty() {
            format!("history/{filename}")
        } else {
            format!("{}/history/{filename}", self.relative)
        };
        // git check-ignore takes literal pathnames and rejects --literal-pathspecs.
        let output = git_output(Some(&self.root), &["check-ignore", "--", &pack])?;
        match output.status.code() {
            Some(1) => Ok(()),
            Some(0) => bail!("git ignores {pack}; allow history packs before packing"),
            _ => bail!(
                "git check-ignore failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }

    pub(crate) fn archived_catalog(&self, revision: &str) -> Result<ArchivedCatalog> {
        let tree = GitTree::open(self, revision)?;
        let catalog = ArchivedCatalog::load_from(&tree)?;
        tree.finish()?;
        Ok(catalog)
    }

    pub(crate) fn catalog(&self, revision: &str, mode: Snapshot<'_>) -> Result<Catalog> {
        let tree = GitTree::open(self, revision)?;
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
            Snapshot::Compare(current) | Snapshot::BeforePack(current) => {
                current.load_from_reusing_packs(&tree)?
            }
            Snapshot::Inspect => Catalog::load_from(&tree)?,
        };
        tree.finish()?;
        Ok(catalog)
    }
}

pub(crate) enum Snapshot<'a> {
    Inspect,
    Compare(&'a Catalog),
    BeforePack(&'a Catalog),
}
