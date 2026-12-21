use super::inputs::{Config, Inputs, RefreshWorktree, Worktree};
use super::objects::{RelationKind, Routine, Table, parse_qualified_name, parse_routine_signature};
use super::paths::{INDEX_DIR, INDEX_FILE, check_target_no_symlinks, read_bounded};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const LOCK: &str = "target/batter/schema.lock";
pub(super) const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    inputs: Inputs,
    postgres: Postgres,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerRow {
    version: i64,
    checksum: String,
    success: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Postgres {
    postgres_major: u32,
    #[serde(deserialize_with = "super::unique_map")]
    ledgers: BTreeMap<String, Vec<LedgerRow>>,
    #[serde(deserialize_with = "super::unique_map")]
    pub tables: BTreeMap<String, Table>,
    #[serde(deserialize_with = "super::unique_map")]
    pub routines: BTreeMap<String, Routine>,
}

impl Postgres {
    pub fn refresh(
        before: RefreshWorktree,
        env: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self> {
        Self::refresh_bounded(before, env, MAX_INDEX_BYTES)
    }

    #[cfg(test)]
    pub(super) fn refresh_with_limit(
        before: RefreshWorktree,
        env: impl IntoIterator<Item = (OsString, OsString)>,
        limit: u64,
    ) -> Result<Self> {
        Self::refresh_bounded(before, env, limit)
    }

    fn refresh_bounded(
        before: RefreshWorktree,
        env: impl IntoIterator<Item = (OsString, OsString)>,
        limit: u64,
    ) -> Result<Self> {
        let postgres = setup(&before.worktree.root, &before.worktree.config, env, limit)?;
        postgres.validate(&before.worktree.config, &before.worktree.inputs)?;
        let root = before.worktree.root.clone();
        let _lock = acquire_publish_lock(&root)?;
        let (expected, after) = before.reread_and_drop_catalogs()?;
        ensure!(
            expected == after,
            "schema inputs changed during refresh; retry"
        );
        let index = Index {
            inputs: after,
            postgres,
        };
        persist_index(&root, &index, limit)?;
        Ok(index.postgres)
    }

    pub fn open(worktree: &Worktree) -> Result<Self> {
        let relative = Path::new(INDEX_FILE);
        check_target_no_symlinks(&worktree.root, relative)?;
        let bytes = read_bounded(
            &worktree.root.join(relative),
            MAX_INDEX_BYTES,
            "schema index",
        )?;
        let index: Index = serde_json::from_slice(&bytes).context("unreadable schema index")?;
        ensure!(worktree.inputs == index.inputs, "schema index is stale");
        index
            .postgres
            .validate(&worktree.config, &worktree.inputs)?;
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

    fn validate(&self, config: &Config, inputs: &Inputs) -> Result<()> {
        ensure!(
            config.postgres_major == self.postgres_major,
            "setup used PostgreSQL {}, expected {}",
            self.postgres_major,
            config.postgres_major
        );
        self.validate_ledgers(config, inputs)?;
        self.validate_tables()?;
        self.validate_routines()
    }

    fn validate_ledgers(&self, config: &Config, inputs: &Inputs) -> Result<()> {
        ensure!(
            self.ledgers.len() == inputs.ledgers.len(),
            "unexpected ledger count"
        );
        for (name, migrations) in &inputs.ledgers {
            let rows = self
                .ledgers
                .get(name)
                .with_context(|| format!("missing ledger {name}"))?;
            let mut applied = BTreeMap::new();
            for row in rows {
                ensure!(
                    row.success
                        && row.checksum.len() == 96
                        && row
                            .checksum
                            .bytes()
                            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')),
                    "invalid or unsuccessful migration {} in {name}",
                    row.version
                );
                ensure!(
                    applied.insert(row.version, &row.checksum).is_none(),
                    "duplicate version {} in {name}",
                    row.version
                );
            }
            for file in migrations.iter().filter(|f| !f.down) {
                ensure!(
                    applied.remove(&file.version) == Some(&file.sha384),
                    "missing or changed migration {} in {name}",
                    file.version
                );
            }
            if config.ledgers[name].includes_dependencies {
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

    fn validate_tables(&self) -> Result<()> {
        for (key, table) in &self.tables {
            let (schema, name) =
                parse_qualified_name(key).with_context(|| format!("invalid relation key {key}"))?;
            ensure!(
                schema == table.schema && name == table.name,
                "relation key {key} disagrees with {}.{}",
                table.schema,
                table.name
            );
            if table.kind.is_view() {
                ensure!(
                    table.definition.is_some(),
                    "missing view definition for {key}"
                );
            } else {
                ensure!(
                    table.definition.is_none(),
                    "unexpected view definition on non-view {key}"
                );
            }
            if table.kind != RelationKind::PartitionedTable {
                ensure!(
                    table.partition_by.is_none(),
                    "unexpected partition key on {key}"
                );
            }
            for column in &table.columns {
                ensure!(
                    column.not_null || column.not_null_valid,
                    "invalid nullability metadata on {key}"
                );
            }
            let mut triggers = BTreeSet::new();
            for trigger in &table.triggers {
                ensure!(
                    !trigger.name.is_empty() && triggers.insert(trigger.name.as_str()),
                    "invalid or duplicate trigger {} on {key}",
                    trigger.name
                );
            }
        }
        Ok(())
    }

    fn validate_routines(&self) -> Result<()> {
        let mut identities = BTreeSet::new();
        for (key, routine) in &self.routines {
            let (key_schema, key_name, key_args) = parse_routine_signature(key)
                .with_context(|| format!("invalid routine signature {key}"))?;
            ensure!(
                key_schema == routine.schema
                    && key_name == routine.name
                    && key_args.len() == routine.args.len(),
                "routine signature {key} disagrees with metadata"
            );
            let (id_schema, id_name, id_args) = parse_routine_signature(&routine.identity)
                .with_context(|| format!("invalid routine identity {}", routine.identity))?;
            ensure!(
                id_schema == routine.schema
                    && id_name == routine.name
                    && id_args.len() == routine.args.len()
                    && id_args.iter().zip(&routine.args).all(|(a, b)| *a == b),
                "routine identity {} disagrees with metadata",
                routine.identity
            );
            ensure!(
                identities.insert(routine.identity.as_str()),
                "duplicate routine identity {}",
                routine.identity
            );
        }
        Ok(())
    }
}

fn acquire_publish_lock(root: &Path) -> Result<File> {
    check_target_no_symlinks(root, Path::new(INDEX_DIR))?;
    fs::create_dir_all(root.join(INDEX_DIR))?;
    check_target_no_symlinks(root, Path::new(LOCK))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(LOCK))?;
    lock.lock().context("locking schema index for refresh")?;
    Ok(lock)
}

struct BoundedWriter<W> {
    inner: W,
    written: u64,
    limit: u64,
    exceeded: bool,
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self.written.checked_add(buf.len() as u64);
        if next.is_none_or(|total| total > self.limit) {
            self.exceeded = true;
            return Err(io::Error::other("schema index size limit exceeded"));
        }
        let count = self.inner.write(buf)?;
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn persist_index(root: &Path, index: &Index, limit: u64) -> Result<()> {
    check_target_no_symlinks(root, Path::new(INDEX_FILE))?;
    let mut temp = tempfile::NamedTempFile::new_in(root.join(INDEX_DIR))?;
    let exceeded = {
        let mut writer = BoundedWriter {
            inner: BufWriter::new(temp.as_file_mut()),
            written: 0,
            limit,
            exceeded: false,
        };
        let result = serde_json::to_writer(&mut writer, index)
            .map_err(io::Error::from)
            .and_then(|()| writer.flush());
        if writer.exceeded {
            true
        } else {
            result?;
            false
        }
    };
    ensure!(!exceeded, "{}", size_limit_message("schema index", limit));
    ensure!(
        temp.as_file().metadata()?.len() <= limit,
        "{}",
        size_limit_message("schema index", limit)
    );
    temp.as_file().sync_all()?;
    check_target_no_symlinks(root, Path::new(INDEX_FILE))?;
    temp.persist(root.join(INDEX_FILE))?;
    Ok(())
}

fn size_limit_message(label: &str, limit: u64) -> String {
    if limit >= 1024 * 1024 {
        format!("{label} exceeds {} MiB", limit / (1024 * 1024))
    } else {
        format!("{label} exceeds {limit} bytes")
    }
}

fn setup(
    root: &Path,
    config: &Config,
    env: impl IntoIterator<Item = (OsString, OsString)>,
    limit: u64,
) -> Result<Postgres> {
    let ledgers = config
        .ledgers
        .keys()
        .map(|name| {
            // Input validation restricts each part to simple, lowercase SQL identifiers.
            let qualified = name.replace('.', "\".\"");
            format!(
                "SELECT '{name}'::pg_catalog.text, ARRAY(SELECT json_build_object('version', version, 'checksum', encode(checksum, 'hex'), 'success', success) FROM ONLY \"{qualified}\" ORDER BY version)"
            )
        })
        .collect::<Vec<_>>()
        .join("\nUNION ALL\n");
    let sql = include_str!("catalog.sql").replace("/* LEDGERS */", &ledgers);
    let mut query = tempfile::tempfile()?;
    query.write_all(sql.as_bytes())?;
    query.rewind()?;
    let executable = std::path::absolute(root)?.join(&config.setup);
    let mut command = Command::new(&executable);
    command.current_dir(root).env_clear();
    for (name, value) in env {
        let key = name.to_string_lossy();
        if !key.starts_with("PG") && !key.ends_with("DATABASE_URL") {
            command.env(name, value);
        }
    }
    let mut child = command
        .stdin(query)
        .env("SQLX_OFFLINE", "true")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("running disposable setup {}", config.setup.display()))?;
    let stdout = read_child_stdout(&mut child, limit)?;
    let status = child.wait()?;
    ensure!(status.success(), "schema setup failed with {status}");
    serde_json::from_slice(&stdout)
        .context("setup must execute the catalog query and write only its JSON result to stdout")
}

fn read_child_stdout(child: &mut std::process::Child, limit: u64) -> Result<Vec<u8>> {
    let mut stream = child.stdout.take().context("missing setup stdout")?;
    let mut bytes = Vec::new();
    if let Err(error) = stream.by_ref().take(limit + 1).read_to_end(&mut bytes) {
        let _ = io::copy(&mut stream, &mut io::sink());
        drop(stream);
        let _ = child.wait();
        return Err(error).context("reading setup output");
    }
    if bytes.len() as u64 > limit {
        // Drain excess stdout without retaining it so wrapper EXIT traps finish
        // tearing down disposable PostgreSQL instances before we return an error.
        let _ = io::copy(&mut stream, &mut io::sink());
        drop(stream);
        let _ = child.wait();
        bail!("{}", size_limit_message("schema setup output", limit));
    }
    Ok(bytes)
}
