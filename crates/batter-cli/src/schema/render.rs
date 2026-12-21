use super::Details;
use super::index::Postgres;
use super::inputs::{Config, Worktree};
use super::objects::{RelationKind, Routine, Table};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Format {
    Plain,
    Json,
}

pub(super) fn write_summary(
    out: &mut impl Write,
    format: Format,
    source: &str,
    postgres: &Postgres,
) -> Result<()> {
    match format {
        Format::Json => writeln!(
            out,
            "{}",
            json!({
                "source": source,
                "tables": postgres.tables.len(),
                "routines": postgres.routines.len(),
            })
        )?,
        Format::Plain => writeln!(out, "{source} • {}", postgres.summary())?,
    }
    Ok(())
}

pub(super) fn write_tables(
    out: &mut impl Write,
    format: Format,
    source: &str,
    worktree: &Worktree,
    postgres: &Postgres,
    names: &[String],
    details: &Details,
) -> Result<()> {
    let resolved: Vec<(&str, &Table)> = names
        .iter()
        .map(|name| {
            let table = postgres
                .tables
                .get(name)
                .with_context(|| format!("unknown relation {name}"))?;
            Ok((name.as_str(), table))
        })
        .collect::<Result<_>>()?;
    for (name, table) in resolved {
        let output = Output {
            source,
            name,
            root: &worktree.root,
            config: &worktree.config,
            format,
        };
        output.table(out, table, details)?;
    }
    Ok(())
}

pub(super) fn write_routine(
    out: &mut impl Write,
    format: Format,
    source: &str,
    worktree: &Worktree,
    name: &str,
    routine: &Routine,
) -> Result<()> {
    let path = routine.source(&worktree.root, &worktree.config);
    match format {
        Format::Json => writeln!(
            out,
            "{}",
            json!({
                "source": source,
                "signature": name,
                "path": path,
                "definition": routine.definition,
            })
        )?,
        Format::Plain => {
            writeln!(out, "{source} {name}")?;
            if let Some(path) = path {
                writeln!(out, "{}", path.display())?;
            }
            writeln!(out, "{}", routine.definition.trim_end())?;
        }
    }
    Ok(())
}

pub(super) fn write_view(
    out: &mut impl Write,
    format: Format,
    source: &str,
    postgres: &Postgres,
    name: &str,
) -> Result<()> {
    let (kind, body) = postgres
        .tables
        .get(name)
        .filter(|table| table.kind.is_view())
        .and_then(|table| Some((table.kind, table.definition.as_ref()?)))
        .with_context(|| format!("unknown view {name}"))?;
    match format {
        Format::Json => writeln!(
            out,
            "{}",
            json!({
                "source": source,
                "name": name,
                "kind": kind,
                "definition": body,
            })
        )?,
        Format::Plain => writeln!(out, "{source} {name} • {kind}\n{body}")?,
    }
    Ok(())
}

pub(super) fn write_search(
    out: &mut impl Write,
    format: Format,
    source: &str,
    postgres: &Postgres,
    text: &str,
    limit: usize,
) -> Result<()> {
    ensure!(
        !text.is_empty() && limit > 0,
        "expected search text and a positive limit"
    );
    let relations = postgres
        .tables
        .iter()
        .filter(|(key, _)| key.contains(text))
        .map(|(key, table)| (table.kind.as_str(), key.as_str(), None));
    let routines = postgres
        .routines
        .iter()
        .filter(|(key, routine)| {
            key.contains(text)
                || routine.identity.contains(text)
                || routine.unquoted_identity().contains(text)
        })
        .map(|(key, routine)| ("routine", key.as_str(), Some(routine.identity.as_str())));
    let mut matches = relations.chain(routines);
    let mut shown = 0usize;
    for (kind, name, identity) in matches.by_ref().take(limit) {
        shown += 1;
        match format {
            Format::Json => {
                let mut item = json!({"source": source, "kind": kind, "name": name});
                if let Some(identity) = identity {
                    item["identity"] = json!(identity);
                }
                writeln!(out, "{item}")?;
            }
            Format::Plain => writeln!(out, "{kind} {name}")?,
        }
    }
    let remaining = matches.count();
    if format == Format::Plain && remaining > 0 {
        writeln!(out, "... ({remaining} more; shown {shown})")?;
    }
    Ok(())
}

struct Output<'a> {
    source: &'a str,
    name: &'a str,
    root: &'a Path,
    config: &'a Config,
    format: Format,
}

impl Output<'_> {
    fn table(&self, out: &mut impl Write, table: &Table, details: &Details) -> Result<()> {
        let mut value = self.table_header(out, table)?;
        for (requested, field, lines) in [
            (details.constraints, "constraints", &table.constraints),
            (details.references, "references", &table.references),
            (details.indexes, "indexes", &table.indexes),
            (details.policies, "policies", &table.policies),
        ] {
            if !requested {
                continue;
            }
            match self.format {
                Format::Json => value[field] = json!(lines),
                Format::Plain => {
                    for line in lines {
                        writeln!(out, "{line}")?;
                    }
                }
            }
        }
        if details.triggers {
            self.triggers(out, table, &mut value)?;
        }
        if self.format == Format::Json {
            writeln!(out, "{value}")?;
        }
        Ok(())
    }

    fn table_header(&self, out: &mut impl Write, table: &Table) -> Result<Value> {
        match self.format {
            Format::Json => {
                let mut value = json!({
                    "source": self.source,
                    "name": self.name,
                    "kind": table.kind,
                    "rls": table.rls,
                    "columns": table.columns,
                    "primary_key": table.primary_key,
                });
                if let Some(partition_by) = &table.partition_by {
                    value["partition_by"] = json!(partition_by);
                }
                if let Some(partition_of) = &table.partition_of {
                    value["partition_of"] = json!(partition_of);
                }
                Ok(value)
            }
            Format::Plain => {
                if table.kind.is_view() {
                    writeln!(out, "{} {} • {}", self.source, self.name, table.kind)?;
                } else if table.kind == RelationKind::Table {
                    writeln!(out, "{} {} • RLS {}", self.source, self.name, table.rls)?;
                } else {
                    writeln!(
                        out,
                        "{} {} • {} • RLS {}",
                        self.source, self.name, table.kind, table.rls
                    )?;
                }
                for column in &table.columns {
                    writeln!(out, "{column}")?;
                }
                if let Some(key) = &table.primary_key {
                    writeln!(out, "{key}")?;
                }
                if let Some(partition_by) = &table.partition_by {
                    writeln!(out, "PARTITION BY {partition_by}")?;
                }
                if let Some(partition_of) = &table.partition_of {
                    writeln!(out, "PARTITION OF {partition_of}")?;
                }
                Ok(Value::Null)
            }
        }
    }

    fn triggers(&self, out: &mut impl Write, table: &Table, value: &mut Value) -> Result<()> {
        let mut triggers = Vec::new();
        for trigger in &table.triggers {
            let path = trigger.source(self.root, self.config, table);
            match self.format {
                Format::Json => triggers.push(json!({
                    "name": trigger.name,
                    "definition": trigger.definition,
                    "enabled": trigger.enabled,
                    "path": path,
                })),
                Format::Plain => {
                    writeln!(out, "{}", trigger.text())?;
                    if let Some(path) = path {
                        writeln!(out, "{}", path.display())?;
                    }
                }
            }
        }
        if self.format == Format::Json {
            value["triggers"] = json!(triggers);
        }
        Ok(())
    }
}
