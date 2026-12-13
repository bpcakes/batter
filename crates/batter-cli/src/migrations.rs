use crate::git;
use anyhow::{Context, Result, ensure};
use batter_migrations::{Catalog, Direction, PendingPack};
use clap::Subcommand;
use serde_json::json;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests;

#[derive(clap::Args)]
pub(crate) struct Arguments {
    #[arg(help = "Directory of this SQLx bundle.")]
    #[arg(long, default_value = "migrations", global = true)]
    dir: PathBuf,
    #[arg(
        help = "Inspect a Git tree without checking it out (also accepts pre-adoption releases)."
    )]
    #[arg(long, global = true)]
    at: Option<String>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    #[command(about = "Validate a plain bundle and create its tracked empty inventory.")]
    Init,
    #[command(about = "List every original migration file in execution order.")]
    List {
        #[arg(help = "Include SHA-384 checksums and pack membership in machine-readable output.")]
        #[arg(long)]
        json: bool,
        #[arg(long, help = "Read only the packs, even if loose versions collide")]
        archived: bool,
    },
    #[command(about = "Print one original SQL file verbatim. Defaults to forward.")]
    Show {
        version: i64,
        #[arg(long, conflicts_with = "down")]
        up: bool,
        #[arg(long)]
        down: bool,
    },
    #[command(about = "Find a literal string in the complete SQL history, including rollbacks.")]
    Search {
        text: String,
        #[arg(help = "Stop after this many matching lines.")]
        #[arg(long)]
        limit: Option<usize>,
    },
    #[command(about = "Export a flat SQLx directory. The destination must not exist.")]
    Export { destination: PathBuf },
    #[command(about = "Validate all inputs. With --base also prove a storage-only change.")]
    Verify {
        #[arg(long)]
        base: Option<String>,
    },
    #[command(about = "Replace the exact loose files from a released Git commit with a new pack.")]
    Pack {
        #[arg(long)]
        revision: String,
    },
}

impl Arguments {
    pub(crate) fn execute(self) -> Result<()> {
        if matches!(self.command, Action::Init | Action::Pack { .. }) {
            ensure!(self.at.is_none(), "--at is only for inspection");
        }
        if matches!(self.command, Action::Init) {
            return Catalog::init(&self.dir);
        }
        let archived = matches!(self.command, Action::List { archived: true, .. });
        let catalog = match (self.at.as_deref(), archived) {
            (Some(revision), true) => git::archived(&self.dir, revision)?,
            (Some(revision), false) => git::catalog(&self.dir, revision)?,
            (None, true) => Catalog::archived(&self.dir)?,
            (None, false) => Catalog::load(&self.dir)?,
        };
        let mut out = io::stdout().lock();
        match self.command {
            Action::Init => unreachable!(),
            Action::List { json: true, .. } => {
                let files: Vec<_> = catalog
                    .files()
                    .map(|file| {
                        json!({
                            "name": file.name, "version": file.version, "direction": file.direction,
                            "bytes": file.sql.len(), "sha384": file.checksum(), "pack": file.pack
                        })
                    })
                    .collect();
                serde_json::to_writer(
                    &mut out,
                    &json!({"files": files, "packs": catalog.packs()}),
                )?;
                writeln!(out)?;
            }
            Action::List { json: false, .. } => {
                for file in catalog.files() {
                    writeln!(out, "{}", file.name)?;
                }
            }
            Action::Show { version, down, .. } => {
                let direction = if down { Direction::Down } else { Direction::Up };
                let file = catalog
                    .get(version, direction)
                    .with_context(|| format!("no {direction:?} file at version {version}"))?;
                write_sql(&mut out, &file.sql)?;
            }
            Action::Search { text, limit } => {
                ensure!(!text.is_empty(), "expected non-empty search text");
                let mut remaining = limit.unwrap_or(usize::MAX);
                for file in catalog.files() {
                    for (n, line) in file.sql.lines().enumerate() {
                        if remaining == 0 {
                            return Ok(());
                        }
                        if line.contains(&text) {
                            writeln!(out, "{}:{}:{line}", file.name, n + 1)?;
                            remaining -= 1;
                        }
                    }
                }
            }
            Action::Export { destination } => catalog.export(destination)?,
            Action::Verify { base } => {
                if let Some(base) = base {
                    let parent = git::catalog(&self.dir, &base)?;
                    catalog.verify_repack(&parent)?;
                    for (index, pack) in catalog
                        .packs()
                        .iter()
                        .enumerate()
                        .skip(parent.packs().len())
                    {
                        git::check_ancestor(&pack.revision, self.at.as_deref().unwrap_or("HEAD"))?;
                        let release = git::catalog(&self.dir, &pack.revision)?;
                        catalog.verify_release(index, &release)?;
                    }
                }
                writeln!(
                    out,
                    "Verified {} files in {} packs and loose SQL",
                    catalog.files().len(),
                    catalog.packs().len()
                )?;
            }
            Action::Pack { revision } => {
                let commit = git::commit(&revision)?;
                git::check_release(&self.dir, &commit)?;
                catalog.verify_repack(&git::adopted_catalog(&self.dir, "HEAD")?)?;
                let release = git::catalog(&self.dir, &commit)?;
                let pending = catalog.prepare_pack(&release, &commit)?;
                git::check_pack_not_ignored(&self.dir, &pending.pack.filename())?;
                publish(&self.dir, &catalog, &pending)?;
                writeln!(
                    out,
                    "Packed {} files from {commit} into history/{} ({} bytes)",
                    pending.names.len(),
                    pending.pack.filename(),
                    pending.bytes.len()
                )?;
            }
        }
        Ok(())
    }
}

fn write_sql(mut out: impl Write, sql: &str) -> io::Result<()> {
    out.write_all(sql.as_bytes())?;
    out.flush()
}

fn publish(root: &Path, original: &Catalog, pending: &PendingPack) -> Result<()> {
    let physical = root.canonicalize()?;
    let parent = physical.parent().context("missing bundle parent")?;
    let stage = crate::private_directory(".batter-stage-").tempdir_in(parent)?;
    let next = stage.path();
    let pack_path = Path::new("history").join(pending.pack.filename());
    fs::create_dir(next.join("history"))?;
    for previous in original.packs() {
        let path = Path::new("history").join(previous.filename());
        fs::copy(root.join(&path), next.join(path))?;
    }
    fs::write(next.join(&pack_path), &pending.bytes)?;
    fs::write(next.join("history.json"), &pending.inventory)?;
    for file in original
        .files()
        .filter(|f| f.pack.is_none() && !pending.names.contains(&f.name))
    {
        fs::write(next.join(&file.name), &file.sql)?;
    }
    Catalog::load(next)?.verify_repack(original)?;
    let live = Catalog::load(root)?;
    live.verify_repack(original)?;
    ensure!(
        live.packs() == original.packs(),
        "inventory changed during packing"
    );
    let recovery = crate::private_directory(".batter-recovery-").tempdir_in(parent)?;
    fs::create_dir_all(root.join("history"))?;
    fs::hard_link(next.join(&pack_path), root.join(&pack_path))?;
    // Publish the verified pack before removing any loose copy. Interrupted writes fail closed.
    fs::rename(next.join("history.json"), root.join("history.json"))?;
    retire_loose(root, recovery, original, pending)?;
    Catalog::load(root)?.verify_repack(original)
}

fn retire_loose(
    root: &Path,
    recovery: tempfile::TempDir,
    original: &Catalog,
    pending: &PendingPack,
) -> Result<()> {
    // Cleanup on drop would destroy an editor's replacement on verification failure.
    let recovery = recovery.keep();
    for file in original
        .files()
        .filter(|file| pending.names.contains(&file.name))
    {
        let claimed = recovery.join(&file.name);
        fs::rename(root.join(&file.name), &claimed)
            .with_context(|| format!("moving {} to {}", file.name, claimed.display()))?;
        discard_verified(&claimed, &file.sql).with_context(|| {
            format!("packing stopped, recover the file at {}", claimed.display())
        })?;
    }
    fs::remove_dir(recovery)?;
    Ok(())
}

fn discard_verified(claimed: &Path, sql: &str) -> Result<()> {
    ensure!(
        fs::symlink_metadata(claimed)?.is_file() && fs::read(claimed)? == sql.as_bytes(),
        "file changed during packing"
    );
    fs::remove_file(claimed)?;
    Ok(())
}
