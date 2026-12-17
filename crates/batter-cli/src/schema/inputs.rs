use super::paths::{
    FileId, HashBudget, MAX_CONFIG_BYTES, PathKind, ProjectPaths, digest, managed_paths,
    read_bounded,
};
use crate::git::{self, Revision, WatchedPaths};
use anyhow::{Context, Result, ensure};
use batter_migrations::{Catalog, Direction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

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
    #[serde(deserialize_with = "super::unique_map")]
    pub ledgers: BTreeMap<String, Ledger>,
    #[serde(default, deserialize_with = "super::unique_map")]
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
#[serde(deny_unknown_fields)]
pub(super) struct Inputs {
    format: u32,
    query_sha256: String,
    config_sha256: String,
    postgres_major: u32,
    setup_revision: String,
    setup_sha256: String,
    dependencies_sha256: String,
    managed_sha256: String,
    #[serde(deserialize_with = "super::unique_map")]
    pub ledgers: BTreeMap<String, Vec<Migration>>,
}

#[derive(Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Migration {
    catalog: PathBuf,
    pub version: i64,
    pub down: bool,
    name: String,
    pub sha384: String,
}

pub(super) struct Worktree {
    pub root: PathBuf,
    pub config: Config,
    pub inputs: Inputs,
    pub revision: Revision,
}

pub(super) struct RefreshWorktree {
    pub worktree: Worktree,
    catalogs: BTreeMap<PathBuf, Catalog>,
}

#[derive(Clone, Copy)]
enum CatalogRetention {
    Drop,
    Keep,
}

impl Worktree {
    pub fn read(root: &Path) -> Result<Self> {
        let (worktree, _) = load(root, None, CatalogRetention::Drop)?;
        Ok(worktree)
    }
}

impl RefreshWorktree {
    pub fn read(root: &Path) -> Result<Self> {
        let (worktree, catalogs) = load(root, None, CatalogRetention::Keep)?;
        Ok(Self { worktree, catalogs })
    }

    pub fn reread_and_drop_catalogs(self) -> Result<(Inputs, Inputs)> {
        let (after, _) = load(
            &self.worktree.root,
            Some(&self.catalogs),
            CatalogRetention::Drop,
        )?;
        Ok((self.worktree.inputs, after.inputs))
    }
}

fn load(
    root: &Path,
    previous: Option<&BTreeMap<PathBuf, Catalog>>,
    retention: CatalogRetention,
) -> Result<(Worktree, BTreeMap<PathBuf, Catalog>)> {
    let project = ProjectPaths::open(root)?;
    let config_path = project
        .validate_input(Path::new(CONFIG), PathKind::File)
        .context("run from the directory containing batter.json or pass --dir")?
        .relative;
    let config_bytes = read_bounded(&root.join(&config_path), MAX_CONFIG_BYTES, CONFIG)
        .context("run from the directory containing batter.json or pass --dir")?;
    let mut config = serde_json::from_slice::<Project>(&config_bytes)
        .context("invalid batter.json")?
        .schema;
    let mut watched = WatchedPaths {
        direct: BTreeSet::from([config_path]),
        catalogs: BTreeMap::new(),
        nested_repositories: BTreeSet::new(),
    };
    validate_config(&project, &mut config, &mut watched)?;
    let LoadedLedgers { ledgers, catalogs } =
        read_ledgers(root, &config.ledgers, previous, retention)?;
    let mut budget = HashBudget::standard();
    let setup_paths: Vec<&Path> = config
        .inputs
        .iter()
        .map(PathBuf::as_path)
        .chain([config.setup.as_path()])
        .collect();
    let dependency_paths: Vec<&Path> = config.dependencies.iter().map(PathBuf::as_path).collect();
    let managed = managed_paths(&config);
    let nested = &mut watched.nested_repositories;
    let setup_sha256 = project.hash_paths(
        b"batter.schema.setup.v1\0",
        setup_paths,
        &mut budget,
        nested,
    )?;
    let dependencies_sha256 = project.hash_paths(
        b"batter.schema.dependencies.v1\0",
        dependency_paths,
        &mut budget,
        nested,
    )?;
    let managed_sha256 =
        project.hash_paths(b"batter.schema.managed.v1\0", managed, &mut budget, nested)?;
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
    let revision = git::revision(root, &watched, &digest(&serde_json::to_vec(&inputs)?))?;
    Ok((
        Worktree {
            root: root.to_path_buf(),
            config,
            inputs,
            revision,
        },
        catalogs,
    ))
}

fn validate_config(
    project: &ProjectPaths<'_>,
    config: &mut Config,
    watched: &mut WatchedPaths,
) -> Result<()> {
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
    config.setup = project
        .validate_input(&config.setup, PathKind::File)?
        .relative;
    watched.direct.insert(config.setup.clone());
    for path in &mut config.inputs {
        *path = project.validate_input(path, PathKind::Any)?.relative;
        watched.direct.insert(path.clone());
    }
    for path in &mut config.dependencies {
        *path = project.validate_input(path, PathKind::Any)?.relative;
        watched.direct.insert(path.clone());
    }
    let mut seen_catalog_ids: BTreeSet<FileId> = BTreeSet::new();
    for (name, ledger) in &mut config.ledgers {
        let (schema, table) = name
            .split_once('.')
            .context("qualify ledger names with a schema")?;
        ensure!(
            identifier(schema) && identifier(table),
            "invalid ledger name {name}"
        );
        ensure!(
            !ledger.catalogs.is_empty() || ledger.includes_dependencies,
            "each ledger needs at least one catalog or dependency migrations"
        );
        for path in &mut ledger.catalogs {
            let validated = project.validate_input(path, PathKind::Directory)?;
            ensure!(
                seen_catalog_ids.insert(validated.id),
                "migration catalog {} is listed more than once",
                validated.relative.display()
            );
            watched
                .catalogs
                .insert(validated.relative.clone(), validated.id);
            *path = validated.relative;
        }
    }
    for (schema, objects) in &mut config.managed {
        ensure!(
            managed_schema(schema),
            "invalid managed schema name {schema}"
        );
        if let Some(routines) = &mut objects.routines {
            *routines = project
                .validate_input(routines, PathKind::Directory)?
                .relative;
            watched.direct.insert(routines.clone());
        }
        for trigger_dir in &mut objects.triggers {
            *trigger_dir = project
                .validate_input(trigger_dir, PathKind::Directory)?
                .relative;
            watched.direct.insert(trigger_dir.clone());
        }
    }
    Ok(())
}

struct LoadedLedgers {
    ledgers: BTreeMap<String, Vec<Migration>>,
    catalogs: BTreeMap<PathBuf, Catalog>,
}

fn read_ledgers(
    root: &Path,
    configured: &BTreeMap<String, Ledger>,
    previous: Option<&BTreeMap<PathBuf, Catalog>>,
    retention: CatalogRetention,
) -> Result<LoadedLedgers> {
    let mut ledgers = BTreeMap::new();
    let mut catalogs = BTreeMap::new();
    for (name, ledger) in configured {
        let mut by_version = BTreeMap::new();
        for path in &ledger.catalogs {
            let full = root.join(path);
            let catalog = match previous.and_then(|cached| cached.get(path)) {
                Some(existing) => existing.load_reusing_packs(&full),
                None => Catalog::load(&full),
            }
            .with_context(|| format!("reading {}", path.display()))?;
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
            if matches!(retention, CatalogRetention::Keep) {
                catalogs.insert(path.clone(), catalog);
            }
        }
        ledgers.insert(name.to_owned(), by_version.into_values().collect());
    }
    Ok(LoadedLedgers { ledgers, catalogs })
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        && !value.as_bytes()[0].is_ascii_digit()
}

fn managed_schema(value: &str) -> bool {
    !value.is_empty() && value.len() <= 63 && !value.contains(['\0', '.', '/', '\\'])
}
