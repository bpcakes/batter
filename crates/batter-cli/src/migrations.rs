use crate::git;
use anyhow::{Context, Result, ensure};
use batter_migrations::{Catalog, Direction};
use clap::Subcommand;
use serde_json::json;
use std::io::Write;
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
    pub(crate) fn execute(self, mut out: impl Write) -> Result<()> {
        if matches!(self.command, Action::Init | Action::Pack { .. }) {
            ensure!(self.at.is_none(), "--at is only for inspection");
        }
        if matches!(self.command, Action::Init) {
            return Ok(Catalog::init(&self.dir)?);
        }
        let archived = matches!(self.command, Action::List { archived: true, .. });
        let catalog = match (self.at.as_deref(), archived) {
            (Some(revision), true) => git::archived(&self.dir, revision)?,
            (Some(revision), false) => git::catalog(&self.dir, revision)?,
            (None, true) => Catalog::archived(&self.dir)?,
            (None, false) => Catalog::load(&self.dir)?,
        };
        match self.command {
            Action::Init => unreachable!(),
            Action::List { json: true, .. } => {
                let files: Vec<_> = catalog
                    .files()
                    .map(|file| {
                        json!({
                            "name": file.name(), "version": file.version(), "direction": file.direction(),
                            "bytes": file.sql().len(), "sha384": file.checksum(), "pack": file.pack()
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
                    writeln!(out, "{}", file.name())?;
                }
            }
            Action::Show { version, down, .. } => {
                let direction = if down { Direction::Down } else { Direction::Up };
                let file = catalog
                    .get(version, direction)
                    .with_context(|| format!("no {direction:?} file at version {version}"))?;
                out.write_all(file.sql().as_bytes())?;
            }
            Action::Search { text, limit } => {
                ensure!(!text.is_empty(), "expected non-empty search text");
                let mut remaining = limit.unwrap_or(usize::MAX);
                'files: for file in catalog.files() {
                    for (n, line) in file.sql().lines().enumerate() {
                        if remaining == 0 {
                            break 'files;
                        }
                        if line.contains(&text) {
                            writeln!(out, "{}:{}:{line}", file.name(), n + 1)?;
                            remaining -= 1;
                        }
                    }
                }
            }
            Action::Export { destination } => catalog.export(destination)?,
            Action::Verify { base } => {
                if let Some(base) = base {
                    verify_base(
                        &catalog,
                        &self.dir,
                        &base,
                        self.at.as_deref().unwrap_or("HEAD"),
                    )?;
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
                git::check_pack_not_ignored(&self.dir, &pending.pack().filename())?;
                let size = pending.compressed_len();
                let pack = pending.publish(&self.dir)?;
                writeln!(
                    out,
                    "Packed {} files from {commit} into history/{} ({} bytes)",
                    pack.files(),
                    pack.filename(),
                    size
                )?;
            }
        }
        out.flush()?;
        Ok(())
    }
}

fn verify_base(current: &Catalog, dir: &Path, base: &str, at: &str) -> Result<()> {
    let parent = git::catalog(dir, base)?;
    current.verify_repack(&parent)?;
    for (index, pack) in current
        .packs()
        .iter()
        .enumerate()
        .skip(parent.packs().len())
    {
        git::check_ancestor(pack.revision(), at)?;
        let release = git::catalog(dir, pack.revision())?;
        current.verify_release(index, &release)?;
    }
    Ok(())
}
