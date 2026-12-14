use anyhow::{Context, Result, bail, ensure};
use batter_migrations::Catalog;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Component, Path};
use std::process::{Command, Stdio};

fn git(args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .context("running git")?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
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

fn directory(path: &Path) -> Result<String> {
    let top = git(&["rev-parse", "--show-toplevel"])?;
    let root = Path::new(top.trim_end_matches('\n')).canonicalize()?;
    // A historical bundle can be absent from this checkout. Resolve existing
    // ancestors physically before appending the missing components.
    let absolute = std::path::absolute(path)?;
    let mut missing = Vec::new();
    let mut existing = absolute.as_path();
    while !existing.try_exists()? {
        ensure!(!existing.is_symlink(), "dangling link in migration path");
        missing.push(
            existing
                .file_name()
                .context("invalid migration directory")?,
        );
        existing = existing.parent().context("missing directory parent")?;
    }
    let mut resolved = existing.canonicalize()?;
    resolved.extend(missing.into_iter().rev());
    let relative = resolved
        .strip_prefix(&root)
        .context("migration directory outside the worktree")?;
    Ok(relative.to_str().context("non-UTF-8 directory")?.to_owned())
}

pub(crate) fn check_release(path: &Path, revision: &str) -> Result<()> {
    check_ancestor(revision, "HEAD")?;
    let status = git(&[
        "--literal-pathspecs",
        "status",
        "--porcelain",
        "--untracked-files=all",
        "--",
        path.canonicalize()?
            .to_str()
            .context("non-UTF-8 directory")?,
    ])?;
    ensure!(
        status.is_empty(),
        "commit the reader and any migration changes before packing"
    );
    Ok(())
}

pub(crate) fn check_ancestor(revision: &str, target: &str) -> Result<()> {
    let output = Command::new("git")
        .args(["merge-base", "--is-ancestor", revision, &commit(target)?])
        .output()
        .context("running git merge-base")?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(1) => bail!("release {revision} must be an ancestor of {target}"),
        _ => bail!(
            "git merge-base failed for release {revision} and {target} ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

pub(crate) fn check_pack_not_ignored(path: &Path, filename: &str) -> Result<()> {
    let pack = path.canonicalize()?.join("history").join(filename);
    let pack = pack.to_str().context("non-UTF-8 pack path")?;
    let output = Command::new("git")
        .args(["check-ignore", "--", pack])
        .output()
        .context("running git")?;
    match output.status.code() {
        Some(1) => Ok(()),
        Some(0) => bail!("git ignores {pack}; allow history packs before packing"),
        _ => bail!(
            "git check-ignore failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

enum SnapshotMode {
    Any,
    Adopted,
    Archived,
}

pub(crate) fn catalog(path: &Path, revision: &str) -> Result<Catalog> {
    snapshot(path, revision, SnapshotMode::Any)
}

pub(crate) fn adopted_catalog(path: &Path, revision: &str) -> Result<Catalog> {
    snapshot(path, revision, SnapshotMode::Adopted)
}

pub(crate) fn archived(path: &Path, revision: &str) -> Result<Catalog> {
    snapshot(path, revision, SnapshotMode::Archived)
}

fn snapshot(path: &Path, revision: &str, mode: SnapshotMode) -> Result<Catalog> {
    let directory = directory(path)?;
    let tree = format!("{}:{directory}", commit(revision)?);
    let listing = git(&["ls-tree", "--full-tree", "-rz", &tree])?;
    let temp = crate::private_directory("batter-snapshot-").tempdir()?;
    let mut requests = tempfile::tempfile()?;
    let mut paths = Vec::new();
    for line in listing.split_terminator('\0') {
        let (metadata, filename) = line.split_once('\t').context("invalid git tree")?;
        if matches!(mode, SnapshotMode::Archived)
            && !matches!(filename.split('/').next(), Some("history" | "history.json"))
        {
            continue;
        }
        let oid = metadata
            .strip_prefix("100644 blob ")
            .or_else(|| metadata.strip_prefix("100755 blob "))
            .context("migration inputs must be regular files")?;
        let file = Path::new(filename);
        ensure!(
            file.components()
                .all(|part| matches!(part, Component::Normal(_))),
            "invalid git path"
        );
        writeln!(requests, "{oid}")?;
        paths.push((oid, temp.path().join(file)));
    }
    // Read raw Git blobs. Archives and checkouts may substitute attributes or line endings.
    requests.rewind()?;
    let mut child = Command::new("git")
        .args(["cat-file", "--batch"])
        .stdin(requests)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut reader = BufReader::new(child.stdout.take().context("missing git output")?);
    let result: Result<()> = (|| {
        for (oid, path) in paths {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            let len = line
                .trim_end()
                .strip_prefix(&format!("{oid} blob "))
                .context("missing git blob")?
                .parse::<u64>()?;
            fs::create_dir_all(path.parent().context("missing parent")?)?;
            let mut file = fs::File::create_new(path)?;
            let count = std::io::copy(&mut reader.by_ref().take(len), &mut file)?;
            let mut delimiter = [0];
            reader.read_exact(&mut delimiter)?;
            ensure!(count == len && delimiter[0] == b'\n', "truncated git blob");
        }
        Ok(())
    })();
    drop(reader);
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "git cat-file failed");
    match mode {
        SnapshotMode::Archived => Ok(Catalog::archived(temp.path())?),
        SnapshotMode::Adopted => {
            ensure!(
                temp.path().join("history.json").try_exists()?,
                "commit history.json before packing"
            );
            Ok(Catalog::load(temp.path())?)
        }
        SnapshotMode::Any => {
            if temp.path().join("history.json").try_exists()? {
                Ok(Catalog::load(temp.path())?)
            } else {
                Ok(Catalog::plain(temp.path())?)
            }
        }
    }
}
