use crate::git;
use anyhow::{Context, Result, ensure};
use batter_migrations::{Catalog, Direction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

const CONFIG: &str = "batter.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    schema: Config,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub project: String,
    pub postgres_major: u32,
    pub setup: PathBuf,
    pub setup_revision: String,
    pub inputs: Vec<PathBuf>,
    pub dependencies: Vec<PathBuf>,
    pub ledgers: BTreeMap<String, Ledger>,
    #[serde(default)]
    pub managed: BTreeMap<String, Managed>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ledger {
    pub catalogs: Vec<PathBuf>,
    #[serde(default)]
    pub includes_dependencies: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Managed {
    pub routines: Option<PathBuf>,
    #[serde(default)]
    pub triggers: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize, Eq, PartialEq)]
pub(super) struct Inputs {
    format: u32,
    query_sha256: String,
    config_sha256: String,
    postgres_major: u32,
    setup_revision: String,
    setup_sha256: String,
    dependencies_sha256: String,
    managed_sha256: String,
    pub ledgers: BTreeMap<String, Vec<Migration>>,
}

#[derive(Deserialize, Serialize, Eq, PartialEq)]
pub(super) struct Migration {
    catalog: PathBuf,
    pub version: i64,
    pub down: bool,
    name: String,
    pub sha384: String,
}

pub(super) struct Worktree {
    pub config: Config,
    pub inputs: Inputs,
    pub revision: String,
}

impl Worktree {
    pub fn read() -> Result<Self> {
        let config_bytes =
            fs::read(CONFIG).context("run from the directory containing batter.json")?;
        let config = serde_json::from_slice::<Project>(&config_bytes)
            .context("invalid batter.json")?
            .schema;
        ensure!(
            !config.project.is_empty() && !config.setup_revision.is_empty(),
            "expected project and setup_revision"
        );
        ensure!(
            config.postgres_major >= 18,
            "expected PostgreSQL 18 or newer"
        );
        ensure!(!config.ledgers.is_empty(), "declare at least one ledger");
        ensure!(
            !config.dependencies.is_empty(),
            "declare lockfile or dependency inputs"
        );
        let mut paths = BTreeSet::from([PathBuf::from(CONFIG)]);
        let mut ledgers = BTreeMap::new();
        for (name, ledger) in &config.ledgers {
            let (schema, table) = name
                .split_once('.')
                .context("qualify ledger names with a schema")?;
            ensure!(
                identifier(schema) && identifier(table),
                "invalid ledger name {name}"
            );
            let migrations = ledger.read(&mut paths)?;
            ledgers.insert(name.to_owned(), migrations);
        }
        let setup_sha256 = hash_paths(config.inputs.iter().chain([&config.setup]), &mut paths)?;
        let dependencies_sha256 = hash_paths(config.dependencies.iter(), &mut paths)?;
        let sources = config
            .managed
            .values()
            .flat_map(|objects| objects.routines.iter().chain(&objects.triggers));
        let managed_sha256 = hash_paths(sources, &mut paths)?;
        let inputs = Inputs {
            format: 1,
            query_sha256: digest(include_bytes!("catalog.sql")),
            config_sha256: digest(&config_bytes),
            postgres_major: config.postgres_major,
            setup_revision: config.setup_revision.clone(),
            setup_sha256,
            dependencies_sha256,
            managed_sha256,
            ledgers,
        };
        let revision = git::revision(&paths, &digest(&serde_json::to_vec(&inputs)?))?;
        Ok(Self {
            config,
            inputs,
            revision,
        })
    }
}

impl Ledger {
    fn read(&self, paths: &mut BTreeSet<PathBuf>) -> Result<Vec<Migration>> {
        ensure!(
            !self.catalogs.is_empty() || self.includes_dependencies,
            "each ledger needs at least one catalog or dependency migrations"
        );
        let mut by_version = BTreeMap::new();
        for path in &self.catalogs {
            relative(path)?;
            paths.insert(path.clone());
            let catalog =
                Catalog::load(path).with_context(|| format!("reading {}", path.display()))?;
            for file in catalog.files() {
                let key = (file.version(), file.direction());
                let migration = Migration {
                    catalog: path.clone(),
                    version: file.version(),
                    down: file.direction() == Direction::Down,
                    name: file.name().to_owned(),
                    sha384: file.checksum(),
                };
                ensure!(
                    by_version.insert(key, migration).is_none(),
                    "multiple inputs at version {}",
                    file.version()
                );
            }
        }
        Ok(by_version.into_values().collect())
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        && !value.as_bytes()[0].is_ascii_digit()
}

fn relative(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "use project-relative input paths: {}",
        path.display()
    );
    Ok(())
}

fn hash_paths<'a>(
    paths: impl Iterator<Item = &'a PathBuf>,
    watched: &mut BTreeSet<PathBuf>,
) -> Result<String> {
    let mut hash = Sha256::new();
    for path in paths {
        relative(path)?;
        watched.insert(path.clone());
        add_path(path, &mut hash).with_context(|| format!("reading input {}", path.display()))?;
    }
    Ok(hex(hash.finalize().as_slice()))
}

fn add_path(path: &Path, hash: &mut Sha256) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    frame(
        hash,
        path.to_str().context("non-UTF-8 input path")?.as_bytes(),
    );
    if metadata.is_file() {
        hash.update(b"file");
        frame(hash, &fs::read(path)?);
    } else {
        ensure!(
            metadata.is_dir(),
            "expected a regular file or directory at {}",
            path.display()
        );
        hash.update(b"directory");
        let mut entries = fs::read_dir(path)?
            .map(|item| item.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort();
        for entry in entries {
            add_path(&entry, hash)?;
        }
    }
    Ok(())
}

fn frame(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(value, "{byte:02x}").expect("writing to a string cannot fail");
    }
    value
}
