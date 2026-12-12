mod index;
mod inputs;
mod objects;

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use index::Postgres;
use inputs::{Config, Worktree};
use objects::Table;
use serde_json::{Value, json};
use std::io::{self, Write};

#[derive(clap::Args)]
pub(crate) struct Arguments {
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

#[derive(clap::Args)]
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
    pub(crate) fn execute(self, keys: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
        let worktree = Worktree::read()?;
        let source = source(&worktree);
        let mut out = io::stdout().lock();
        if matches!(self.action, Action::Refresh) {
            let postgres = Postgres::refresh(worktree, keys)?;
            return self.summary(&mut out, &source, &postgres);
        }
        let postgres = Postgres::open(&worktree)
            .context("run batter schema refresh to rebuild the local index")?;
        match &self.action {
            Action::Refresh => unreachable!(),
            Action::Status => self.summary(&mut out, &source, &postgres)?,
            Action::Table { names, details } => {
                for name in names {
                    let table = postgres
                        .tables
                        .get(name)
                        .with_context(|| format!("unknown relation {name}"))?;
                    let output = Output {
                        source: &source,
                        name,
                        json: self.json,
                        config: &worktree.config,
                    };
                    output.table(&mut out, table, details)?;
                }
            }
            Action::Routine { signature } => {
                let key = signature.replace(", ", ",");
                let (name, routine) = postgres
                    .routines
                    .get_key_value(&key)
                    .or_else(|| {
                        postgres
                            .routines
                            .iter()
                            .find(|(_, value)| value.identity == key)
                    })
                    .with_context(|| {
                        format!("unknown signature {signature}; use batter schema search")
                    })?;
                let path = routine.source(&worktree.config);
                if self.json {
                    writeln!(
                        out,
                        "{}",
                        json!({"source": source, "signature":name, "path":path, "definition":routine.definition})
                    )?;
                } else {
                    writeln!(out, "{source} {name}")?;
                    if let Some(path) = path {
                        writeln!(out, "{}", path.display())?;
                    }
                    writeln!(out, "{}", routine.definition.trim_end())?;
                }
            }
            Action::View { name } => {
                let body = postgres
                    .tables
                    .get(name)
                    .and_then(|table| table.definition.as_ref())
                    .with_context(|| format!("unknown view {name}"))?;
                if self.json {
                    writeln!(
                        out,
                        "{}",
                        json!({"source": source,"name":name,"definition":body})
                    )?;
                } else {
                    writeln!(out, "{source} {name}\n{body}")?;
                }
            }
            Action::Search { text, limit } => {
                ensure!(
                    !text.is_empty() && *limit > 0,
                    "expected search text and a positive limit"
                );
                for name in postgres
                    .tables
                    .keys()
                    .chain(postgres.routines.keys())
                    .filter(|key| key.contains(text))
                    .take(*limit)
                {
                    if self.json {
                        writeln!(out, "{}", json!({"source":source,"name":name}))?;
                    } else {
                        writeln!(out, "{name}")?;
                    }
                }
            }
        }
        Ok(())
    }

    fn summary(&self, out: &mut impl Write, source: &str, postgres: &Postgres) -> Result<()> {
        if self.json {
            writeln!(
                out,
                "{}",
                json!({"source": source, "tables":postgres.tables.len(), "routines":postgres.routines.len()})
            )?;
        } else {
            writeln!(out, "{source} • {}", postgres.summary())?;
        }
        Ok(())
    }
}

fn source(tree: &Worktree) -> String {
    let (commit, dirty) = tree
        .revision
        .split_once('+')
        .unwrap_or((&tree.revision, ""));
    let short = if commit.starts_with("worktree-") {
        commit
    } else {
        &commit[..10]
    };
    let suffix = if dirty.is_empty() {
        String::new()
    } else {
        format!("+{dirty}")
    };
    format!("{}@{short}{suffix}", tree.config.project)
}

struct Output<'a> {
    source: &'a str,
    name: &'a str,
    config: &'a Config,
    json: bool,
}

impl Output<'_> {
    fn table(&self, out: &mut impl Write, table: &Table, details: &Details) -> Result<()> {
        let mut value = if self.json {
            json!({"source":self.source,"name":self.name,"kind":table.kind,"rls":table.rls,
                "columns":table.columns,"primary_key":table.primary_key})
        } else {
            writeln!(out, "{} {} • RLS {}", self.source, self.name, table.rls)?;
            for column in &table.columns {
                writeln!(out, "{column}")?;
            }
            if let Some(key) = &table.primary_key {
                writeln!(out, "{key}")?;
            }
            Value::Null
        };
        for (requested, field, lines) in [
            (details.constraints, "constraints", &table.constraints),
            (details.references, "references", &table.references),
            (details.indexes, "indexes", &table.indexes),
            (details.policies, "policies", &table.policies),
        ] {
            if requested && self.json {
                value[field] = json!(lines);
            } else if requested {
                for line in lines {
                    writeln!(out, "{line}")?;
                }
            }
        }
        if details.triggers {
            let mut triggers = Vec::new();
            for trigger in &table.triggers {
                let path = trigger.source(self.config, self.name);
                if self.json {
                    triggers.push(json!({"name":trigger.name,"definition":trigger.definition,
                        "enabled":trigger.enabled,"path":path}));
                } else {
                    writeln!(out, "{}", trigger.text())?;
                    if let Some(path) = path {
                        writeln!(out, "{}", path.display())?;
                    }
                }
            }
            if self.json {
                value["triggers"] = json!(triggers);
            }
        }
        if self.json {
            writeln!(out, "{value}")?;
        }
        Ok(())
    }
}
