use super::inputs::{Config, Inputs, Worktree};
use super::objects::{Routine, Table};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufWriter, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const DIRECTORY: &str = "target/batter";
const FILE: &str = "target/batter/schema.json";

#[derive(Serialize, Deserialize)]
struct Index {
    source_revision: String,
    inputs: Inputs,
    postgres: Postgres,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Postgres {
    postgres_major: u32,
    ledgers: BTreeMap<String, Vec<(i64, String, bool)>>,
    pub tables: BTreeMap<String, Table>,
    pub routines: BTreeMap<String, Routine>,
}

impl Postgres {
    pub fn refresh(
        before: Worktree,
        keys: impl Iterator<Item = std::ffi::OsString>,
    ) -> Result<Self> {
        let postgres = setup(&before.config, keys)?;
        postgres.validate(&before)?;
        let after = Worktree::read()?;
        ensure!(
            before.inputs == after.inputs,
            "schema inputs changed during refresh; retry"
        );
        let index = Index {
            source_revision: before.revision,
            inputs: before.inputs,
            postgres,
        };
        fs::create_dir_all(DIRECTORY)?;
        let mut temp = tempfile::NamedTempFile::new_in(DIRECTORY)?;
        {
            let mut writer = BufWriter::new(temp.as_file_mut());
            serde_json::to_writer(&mut writer, &index)?;
            writer.flush()?;
        }
        temp.persist(FILE)?;
        Ok(index.postgres)
    }

    pub fn open(worktree: &Worktree) -> Result<Self> {
        let index: Index =
            serde_json::from_slice(&fs::read(FILE).context("schema index is missing")?)
                .context("unreadable schema index")?;
        ensure!(worktree.inputs == index.inputs, "schema index is stale");
        index.postgres.validate(worktree)?;
        Ok(index.postgres)
    }

    pub fn summary(&self) -> String {
        format!(
            "PostgreSQL {} • {} ledger{} • {} relations • {} routines",
            self.postgres_major,
            self.ledgers.len(),
            if self.ledgers.len() == 1 { "" } else { "s" },
            self.tables.len(),
            self.routines.len()
        )
    }

    fn validate(&self, worktree: &Worktree) -> Result<()> {
        ensure!(
            worktree.config.postgres_major == self.postgres_major,
            "setup used PostgreSQL {}, expected {}",
            self.postgres_major,
            worktree.config.postgres_major
        );
        ensure!(
            self.ledgers.len() == worktree.inputs.ledgers.len(),
            "unexpected ledger count"
        );
        for (name, migrations) in &worktree.inputs.ledgers {
            let rows = self
                .ledgers
                .get(name)
                .with_context(|| format!("missing ledger {name}"))?;
            let mut applied = BTreeMap::new();
            for (version, checksum, success) in rows {
                ensure!(
                    *success
                        && checksum.len() == 96
                        && checksum.bytes().all(|c| c.is_ascii_hexdigit()),
                    "invalid or unsuccessful migration {version} in {name}"
                );
                ensure!(
                    applied.insert(*version, checksum).is_none(),
                    "duplicate version {version} in {name}"
                );
            }
            for file in migrations.iter().filter(|f| !f.down) {
                ensure!(
                    applied.remove(&file.version) == Some(&file.sha384),
                    "missing or changed migration {} in {name}",
                    file.version
                );
            }
            if worktree.config.ledgers[name].includes_dependencies {
                ensure!(
                    !applied.is_empty(),
                    "expected dependency migrations in {name}"
                );
            } else {
                ensure!(
                    applied.is_empty(),
                    "unexpected applied migrations in {name}"
                );
            }
        }
        Ok(())
    }
}

fn setup(config: &Config, keys: impl Iterator<Item = std::ffi::OsString>) -> Result<Postgres> {
    let ledgers = config.ledgers.keys().map(|name| {
        // Input validation restricts each part to simple, lowercase SQL identifiers.
        let qualified = name.replace('.', "\".\"");
        format!("'{name}', ARRAY(SELECT json_build_array(version, encode(checksum, 'hex'), success) FROM \"{qualified}\" ORDER BY version)")
    }).collect::<Vec<_>>().join(",\n");
    let sql = include_str!("catalog.sql").replace("/* LEDGERS */", &ledgers);
    let mut query = tempfile::tempfile()?;
    query.write_all(sql.as_bytes())?;
    query.rewind()?;
    let mut command = Command::new(Path::new(".").join(&config.setup));
    for name in keys {
        let key = name.to_string_lossy();
        if key.starts_with("PG") || key.ends_with("DATABASE_URL") {
            command.env_remove(name);
        }
    }
    let output = command
        .stdin(query)
        .env("SQLX_OFFLINE", "true")
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("running disposable setup {}", config.setup.display()))?;
    ensure!(
        output.status.success(),
        "schema setup failed with {}",
        output.status
    );
    serde_json::from_slice(&output.stdout)
        .context("setup must execute the catalog query and write only its JSON result to stdout")
}
