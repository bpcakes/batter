mod index;
mod inputs;
mod objects;
mod paths;
mod render;
#[cfg(test)]
mod tests;

pub(crate) use paths::FileId;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use index::Postgres;
use inputs::{RefreshWorktree, Worktree};
use objects::{Routine, normalize_signature};
use render::{Format, write_routine, write_search, write_summary, write_tables, write_view};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

#[derive(clap::Args)]
pub(crate) struct Arguments {
    #[arg(
        long,
        default_value = ".",
        global = true,
        help = "Directory containing batter.json"
    )]
    dir: PathBuf,
    #[arg(long, global = true, help = "Print JSON, one result per line")]
    json: bool,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    #[command(
        about = "Run the configured disposable setup and atomically refresh the offline index"
    )]
    Refresh,
    #[command(about = "Validate local inputs and report index coverage")]
    Status,
    #[command(about = "Show current columns and primary key for a qualified relation")]
    Table {
        #[arg(required = true, value_name = "SCHEMA.TABLE")]
        names: Vec<String>,
        #[command(flatten)]
        details: Details,
    },
    #[command(about = "Show a routine body by its qualified signature")]
    Routine { signature: String },
    #[command(about = "Show a view or materialized view definition")]
    View { name: String },
    #[command(about = "Find qualified relation names and routine signatures")]
    Search {
        text: String,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
}

#[derive(clap::Args, Default)]
struct Details {
    #[arg(long)]
    constraints: bool,
    #[arg(long, help = "Include incoming and outgoing foreign keys")]
    references: bool,
    #[arg(long)]
    indexes: bool,
    #[arg(long)]
    triggers: bool,
    #[arg(long)]
    policies: bool,
}

impl Arguments {
    pub(crate) fn execute(
        self,
        env: impl IntoIterator<Item = (OsString, OsString)>,
        mut out: impl Write,
    ) -> Result<()> {
        let format = if self.json {
            Format::Json
        } else {
            Format::Plain
        };
        if matches!(self.action, Action::Refresh) {
            let before = RefreshWorktree::read(&self.dir)?;
            let source = before
                .worktree
                .revision
                .label(&before.worktree.config.project);
            let postgres = Postgres::refresh(before, env)?;
            write_summary(&mut out, format, &source, &postgres)?;
            out.flush()?;
            return Ok(());
        }
        let worktree = Worktree::read(&self.dir)?;
        let source = worktree.revision.label(&worktree.config.project);
        let postgres = Postgres::open(&worktree)
            .context("run batter schema refresh to rebuild the local index")?;
        match &self.action {
            Action::Refresh => unreachable!(),
            Action::Status => write_summary(&mut out, format, &source, &postgres)?,
            Action::Table { names, details } => {
                write_tables(
                    &mut out, format, &source, &worktree, &postgres, names, details,
                )?;
            }
            Action::Routine { signature } => {
                let (name, routine) = resolve_routine(&postgres, signature)?;
                write_routine(&mut out, format, &source, &worktree, name, routine)?;
            }
            Action::View { name } => {
                write_view(&mut out, format, &source, &postgres, name)?;
            }
            Action::Search { text, limit } => {
                write_search(&mut out, format, &source, &postgres, text, *limit)?;
            }
        }
        out.flush()?;
        Ok(())
    }
}

fn resolve_routine<'a>(postgres: &'a Postgres, signature: &str) -> Result<(&'a str, &'a Routine)> {
    let key = normalize_signature(signature);
    if let Some((name, routine)) = postgres.routines.get_key_value(&key) {
        return Ok((name.as_str(), routine));
    }
    if let Some((name, routine)) = postgres
        .routines
        .iter()
        .find(|(_, value)| value.identity == key)
    {
        return Ok((name.as_str(), routine));
    }
    let unquoted: Vec<_> = postgres
        .routines
        .iter()
        .filter(|(_, value)| value.unquoted_identity() == key)
        .collect();
    if let [(name, routine)] = unquoted.as_slice() {
        return Ok((name.as_str(), routine));
    }
    bail!("unknown signature {signature}; use batter schema search");
}

fn unique_map<'de, D, V>(deserializer: D) -> std::result::Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: serde::Deserialize<'de>,
{
    struct Visitor<V>(std::marker::PhantomData<V>);

    impl<'de, V: serde::Deserialize<'de>> serde::de::Visitor<'de> for Visitor<V> {
        type Value = BTreeMap<String, V>;

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("a JSON object with unique keys")
        }

        fn visit_map<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut map = BTreeMap::new();
            while let Some((key, value)) = access.next_entry::<String, V>()? {
                if map.insert(key.clone(), value).is_some() {
                    return Err(serde::de::Error::custom(format!("duplicate key {key}")));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(Visitor(std::marker::PhantomData))
}
