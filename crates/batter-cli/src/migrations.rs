use crate::git::{self, Snapshot};
use anyhow::{Context, Result, ensure};
use batter_migrations::{Catalog, Direction, File, Pack};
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
        if let Action::List {
            json,
            archived: true,
        } = self.command
        {
            let catalog = match self.at.as_deref() {
                Some(revision) => git::archived_catalog(&self.dir, revision)?,
                None => Catalog::archived(&self.dir)?,
            };
            let format = if json {
                ListFormat::Json
            } else {
                ListFormat::Plain
            };
            write_list(catalog.files(), catalog.packs(), format, &mut out)?;
            out.flush()?;
            return Ok(());
        }
        let catalog = match self.at.as_deref() {
            Some(revision) => git::catalog(&self.dir, revision, Snapshot::Inspect)?,
            None => Catalog::load(&self.dir)?,
        };
        match self.command {
            Action::Init | Action::List { archived: true, .. } => unreachable!(),
            Action::List { json, .. } => {
                let format = if json {
                    ListFormat::Json
                } else {
                    ListFormat::Plain
                };
                write_list(catalog.files(), catalog.packs(), format, &mut out)?;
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
                pack(&self.dir, &revision, &catalog, &mut out)?;
            }
        }
        out.flush()?;
        Ok(())
    }
}

enum ListFormat {
    Plain,
    Json,
}

fn write_list<'a>(
    files: impl Iterator<Item = &'a File>,
    packs: &[Pack],
    format: ListFormat,
    out: &mut impl Write,
) -> Result<()> {
    match format {
        ListFormat::Json => {
            let files: Vec<_> = files
                .map(|file| {
                    let direction = match file.direction() {
                        Direction::Up => "up",
                        Direction::Down => "down",
                    };
                    json!({
                        "name": file.name(),
                        "version": file.version(),
                        "direction": direction,
                        "bytes": file.sql().len(),
                        "sha384": file.checksum(),
                        "pack": file.pack(),
                    })
                })
                .collect();
            let packs: Vec<_> = packs
                .iter()
                .map(|pack| {
                    json!({
                        "revision": pack.revision(),
                        "sha256": pack.sha256(),
                        "files": pack.files(),
                    })
                })
                .collect();
            serde_json::to_writer(&mut *out, &json!({"files": files, "packs": packs}))?;
            writeln!(out)?;
        }
        ListFormat::Plain => {
            for file in files {
                writeln!(out, "{}", file.name())?;
            }
        }
    }
    Ok(())
}

fn verify_base(current: &Catalog, dir: &Path, base: &str, at: &str) -> Result<()> {
    let parent = git::catalog(dir, base, Snapshot::Compare(current))?;
    current.verify_repack(&parent)?;
    for (index, pack) in current
        .packs()
        .iter()
        .enumerate()
        .skip(parent.packs().len())
    {
        git::check_ancestor(pack.revision(), at)?;
        let release = git::catalog(dir, pack.revision(), Snapshot::Compare(current))?;
        current.verify_release(index, &release)?;
    }
    Ok(())
}

fn pack(dir: &Path, revision: &str, catalog: &Catalog, mut out: impl Write) -> Result<()> {
    let commit = git::commit(revision)?;
    let head_id = git::check_release(dir, &commit)?;
    let head = git::catalog(dir, &head_id, Snapshot::BeforePack(catalog))?;
    catalog.verify_repack(&head)?;
    ensure!(
        catalog.packs() == head.packs(),
        "commit the current inventory before packing"
    );
    let release = if commit == head_id {
        head
    } else {
        drop(head);
        git::catalog(dir, &commit, Snapshot::Compare(catalog))?
    };
    let pending = catalog.prepare_pack(&release, &commit)?;
    drop(release);
    git::check_pack_not_ignored(dir, &pending.pack().filename())?;
    let size = pending.compressed_len();
    let pack = pending.publish(dir)?;
    writeln!(
        out,
        "Packed {} files from {commit} into history/{} ({} bytes)",
        pack.files(),
        pack.filename(),
        size
    )?;
    Ok(())
}
