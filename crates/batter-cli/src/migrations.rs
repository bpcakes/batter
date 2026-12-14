use crate::git::{GitBundle, Snapshot};
use anyhow::{Context, Result, ensure};
use batter_migrations::{ArchivedCatalog, Catalog, Direction, File, Pack};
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
    #[command(subcommand)]
    command: Action,
}

#[derive(clap::Args, Default)]
struct Inspect {
    #[arg(
        help = "Inspect a Git tree without checking it out (also accepts pre-adoption releases)."
    )]
    #[arg(long)]
    at: Option<String>,
}

#[derive(Subcommand)]
enum Action {
    #[command(about = "Validate a plain bundle and create its tracked empty inventory.")]
    Init,
    #[command(about = "List every original migration file in execution order.")]
    List {
        #[command(flatten)]
        inspect: Inspect,
        #[arg(help = "Include SHA-384 checksums and pack membership in machine-readable output.")]
        #[arg(long)]
        json: bool,
        #[arg(long, help = "Read only the packs, even if loose versions collide")]
        archived: bool,
    },
    #[command(about = "Print one original SQL file verbatim. Defaults to forward.")]
    Show {
        #[command(flatten)]
        inspect: Inspect,
        version: i64,
        #[arg(long, conflicts_with = "down")]
        up: bool,
        #[arg(long)]
        down: bool,
    },
    #[command(about = "Find a literal string in the complete SQL history, including rollbacks.")]
    Search {
        #[command(flatten)]
        inspect: Inspect,
        text: String,
        #[arg(help = "Stop after this many matching lines.")]
        #[arg(long)]
        limit: Option<usize>,
    },
    #[command(about = "Export a flat SQLx directory. The destination must not exist.")]
    Export {
        #[command(flatten)]
        inspect: Inspect,
        destination: PathBuf,
    },
    #[command(about = "Validate all inputs. With --base also prove a storage-only change.")]
    Verify {
        #[command(flatten)]
        inspect: Inspect,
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
        match self.command {
            Action::Init => return Ok(Catalog::init(&self.dir)?),
            Action::List {
                inspect,
                json,
                archived,
            } => {
                let format = if json {
                    ListFormat::Json
                } else {
                    ListFormat::Plain
                };
                if archived {
                    let catalog = match inspect.at.as_deref() {
                        Some(revision) => GitBundle::open(&self.dir)?.archived_catalog(revision)?,
                        None => ArchivedCatalog::load(&self.dir)?,
                    };
                    write_list(catalog.files(), catalog.packs(), format, &mut out)?;
                } else {
                    let catalog = load_catalog(&self.dir, inspect.at.as_deref())?;
                    write_list(catalog.files(), catalog.packs(), format, &mut out)?;
                }
            }
            Action::Show {
                inspect,
                version,
                down,
                ..
            } => {
                let catalog = load_catalog(&self.dir, inspect.at.as_deref())?;
                let direction = if down { Direction::Down } else { Direction::Up };
                let file = catalog
                    .get(version, direction)
                    .with_context(|| format!("no {direction:?} file at version {version}"))?;
                out.write_all(file.sql().as_bytes())?;
            }
            Action::Search {
                inspect,
                text,
                limit,
            } => {
                let catalog = load_catalog(&self.dir, inspect.at.as_deref())?;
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
            Action::Export {
                inspect,
                destination,
            } => {
                let catalog = load_catalog(&self.dir, inspect.at.as_deref())?;
                catalog.export(destination)?;
            }
            Action::Verify { inspect, base } => {
                let git = (inspect.at.is_some() || base.is_some())
                    .then(|| GitBundle::open(&self.dir))
                    .transpose()?;
                let catalog = match (inspect.at.as_deref(), git.as_ref()) {
                    (Some(revision), Some(bundle)) => {
                        bundle.catalog(revision, Snapshot::Inspect)?
                    }
                    _ => Catalog::load(&self.dir)?,
                };
                if let (Some(base), Some(bundle)) = (base.as_deref(), git.as_ref()) {
                    verify_base(
                        &catalog,
                        bundle,
                        base,
                        inspect.at.as_deref().unwrap_or("HEAD"),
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
                let catalog = Catalog::load(&self.dir)?;
                pack(&self.dir, &revision, &catalog, &mut out)?;
            }
        }
        out.flush()?;
        Ok(())
    }
}

fn load_catalog(dir: &Path, at: Option<&str>) -> Result<Catalog> {
    match at {
        Some(revision) => GitBundle::open(dir)?.catalog(revision, Snapshot::Inspect),
        None => Ok(Catalog::load(dir)?),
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

fn verify_base(current: &Catalog, git: &GitBundle, base: &str, at: &str) -> Result<()> {
    let parent = git.catalog(base, Snapshot::Compare(current))?;
    current.verify_repack(&parent)?;
    for (index, pack) in current
        .packs()
        .iter()
        .enumerate()
        .skip(parent.packs().len())
    {
        git.check_ancestor(pack.revision(), at)?;
        let release = git.catalog(pack.revision(), Snapshot::Compare(current))?;
        current.verify_release(index, &release)?;
    }
    Ok(())
}

fn pack(dir: &Path, revision: &str, catalog: &Catalog, mut out: impl Write) -> Result<()> {
    let git = GitBundle::open(dir)?;
    let commit = git.commit(revision)?;
    let head_id = git.check_release(&commit)?;
    let head = git.catalog(&head_id, Snapshot::BeforePack(catalog))?;
    catalog.verify_repack(&head)?;
    ensure!(
        catalog.packs() == head.packs(),
        "commit the current inventory before packing"
    );
    let release = if commit == head_id {
        head
    } else {
        drop(head);
        git.catalog(&commit, Snapshot::Compare(catalog))?
    };
    let pending = catalog.prepare_pack(&release, &commit)?;
    drop(release);
    git.check_pack_not_ignored(&pending.pack().filename())?;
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
