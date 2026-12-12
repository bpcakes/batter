use super::inputs::Config;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
pub(super) struct Table {
    pub kind: String,
    pub rls: String,
    pub columns: Vec<Column>,
    pub primary_key: Option<String>,
    pub constraints: Vec<String>,
    pub references: Vec<String>,
    pub indexes: Vec<String>,
    pub triggers: Vec<Trigger>,
    pub policies: Vec<String>,
    pub definition: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Trigger {
    pub name: String,
    pub definition: String,
    pub enabled: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Routine {
    pub definition: String,
    pub identity: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Column {
    name: String,
    #[serde(rename = "type")]
    sql_type: String,
    not_null: bool,
    expression: Option<String>,
    identity: Option<String>,
    generated: Option<String>,
}

impl std::fmt::Display for Column {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{} {}", self.name, self.sql_type)?;
        if self.not_null {
            out.write_str(" NOT NULL")?;
        }
        if let Some(identity) = &self.identity {
            write!(out, " GENERATED {identity} AS IDENTITY")?;
        } else if let Some(expression) = &self.expression {
            if let Some(kind) = &self.generated {
                write!(out, " GENERATED ALWAYS AS ({expression}) {kind}")?;
            } else {
                write!(out, " DEFAULT {expression}")?;
            }
        }
        Ok(())
    }
}

impl Trigger {
    pub fn source(&self, config: &Config, relation: &str) -> Option<PathBuf> {
        let (schema, table) = relation.split_once('.')?;
        let filename = format!("{table}.{}.sql", self.name);
        config
            .managed
            .get(schema)?
            .triggers
            .iter()
            .find_map(|dir| source(dir, &filename))
    }

    pub fn text(&self) -> String {
        let mode = match self.enabled.as_str() {
            "A" => "ENABLE ALWAYS",
            "D" => "DISABLED",
            "R" => "ENABLE REPLICA",
            _ => return self.definition.clone(),
        };
        format!("{} [{mode}]", self.definition)
    }
}

impl Routine {
    pub fn source(&self, config: &Config) -> Option<PathBuf> {
        let (schema, name) = self.identity.split_once('.')?;
        let directory = config.managed.get(schema)?.routines.as_deref()?;
        source(directory, &format!("{name}.sql"))
    }
}

fn source(directory: &Path, filename: &str) -> Option<PathBuf> {
    let path = directory.join(filename);
    (path.parent() == Some(directory) && path.is_file()).then_some(path)
}
