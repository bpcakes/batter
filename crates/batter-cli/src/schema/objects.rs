use super::inputs::Config;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum RelationKind {
    #[serde(rename = "table")]
    Table,
    #[serde(rename = "partitioned table")]
    PartitionedTable,
    #[serde(rename = "foreign table")]
    ForeignTable,
    #[serde(rename = "view")]
    View,
    #[serde(rename = "materialized view")]
    MaterializedView,
}

impl RelationKind {
    pub fn is_view(self) -> bool {
        matches!(self, Self::View | Self::MaterializedView)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::PartitionedTable => "partitioned table",
            Self::ForeignTable => "foreign table",
            Self::View => "view",
            Self::MaterializedView => "materialized view",
        }
    }
}

impl fmt::Display for RelationKind {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum RowSecurity {
    Off,
    Enabled,
    Forced,
}

impl fmt::Display for RowSecurity {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Off => "off",
            Self::Enabled => "enabled",
            Self::Forced => "forced",
        };
        out.write_str(text)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum TriggerState {
    #[serde(rename = "O")]
    Origin,
    #[serde(rename = "A")]
    Always,
    #[serde(rename = "D")]
    Disabled,
    #[serde(rename = "R")]
    Replica,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum IdentityKind {
    #[serde(rename = "ALWAYS")]
    Always,
    #[serde(rename = "BY DEFAULT")]
    ByDefault,
}

impl fmt::Display for IdentityKind {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Always => "ALWAYS",
            Self::ByDefault => "BY DEFAULT",
        };
        out.write_str(text)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum GeneratedKind {
    #[serde(rename = "STORED")]
    Stored,
    #[serde(rename = "VIRTUAL")]
    Virtual,
}

impl fmt::Display for GeneratedKind {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Stored => "STORED",
            Self::Virtual => "VIRTUAL",
        };
        out.write_str(text)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Table {
    pub schema: String,
    pub name: String,
    pub kind: RelationKind,
    pub rls: RowSecurity,
    pub columns: Vec<Column>,
    pub primary_key: Option<String>,
    #[serde(default)]
    pub partition_by: Option<String>,
    #[serde(default)]
    pub partition_of: Option<String>,
    pub constraints: Vec<String>,
    pub references: Vec<String>,
    pub indexes: Vec<String>,
    pub triggers: Vec<Trigger>,
    pub policies: Vec<String>,
    pub definition: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Trigger {
    pub name: String,
    pub definition: String,
    pub enabled: TriggerState,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Routine {
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub definition: String,
    pub identity: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Column {
    name: String,
    #[serde(rename = "type")]
    sql_type: String,
    pub not_null: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub not_null_valid: bool,
    #[serde(default)]
    expression: Option<String>,
    #[serde(default)]
    identity: Option<IdentityKind>,
    #[serde(default)]
    generated: Option<GeneratedKind>,
}

fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_true(value: &bool) -> bool {
    *value
}

impl fmt::Display for Column {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{} {}", self.name, self.sql_type)?;
        if self.not_null {
            if self.not_null_valid {
                out.write_str(" NOT NULL")?;
            } else {
                out.write_str(" NOT NULL NOT VALID")?;
            }
        }
        if let Some(identity) = self.identity {
            write!(out, " GENERATED {identity} AS IDENTITY")?;
        } else if let Some(expression) = &self.expression {
            if let Some(kind) = self.generated {
                write!(out, " GENERATED ALWAYS AS ({expression}) {kind}")?;
            } else {
                write!(out, " DEFAULT {expression}")?;
            }
        }
        Ok(())
    }
}

impl Trigger {
    pub fn source(&self, root: &Path, config: &Config, table: &Table) -> Option<PathBuf> {
        let filename = format!("{}.{}.sql", table.name, self.name);
        config
            .managed
            .get(&table.schema)?
            .triggers
            .iter()
            .find_map(|dir| managed_file(root, dir, &filename))
    }

    pub fn text(&self) -> String {
        let mode = match self.enabled {
            TriggerState::Origin => return self.definition.clone(),
            TriggerState::Always => "ENABLE ALWAYS",
            TriggerState::Disabled => "DISABLED",
            TriggerState::Replica => "ENABLE REPLICA",
        };
        format!("{} [{mode}]", self.definition)
    }
}

impl Routine {
    pub fn unquoted_identity(&self) -> String {
        format!("{}.{}({})", self.schema, self.name, self.args.join(","))
    }

    pub fn source(&self, root: &Path, config: &Config) -> Option<PathBuf> {
        let directory = config.managed.get(&self.schema)?.routines.as_deref()?;
        let filename = format!("{}({}).sql", self.name, self.args.join(","));
        managed_file(root, directory, &filename)
    }
}

pub(super) fn parse_qualified_name(input: &str) -> Option<(String, String)> {
    let (schema, rest) = parse_pg_ident(input)?;
    let rest = rest.strip_prefix('.')?;
    let (name, rest) = parse_pg_ident(rest)?;
    rest.is_empty().then_some((schema, name))
}

pub(super) fn parse_routine_signature(input: &str) -> Option<(String, String, Vec<&str>)> {
    let (schema, rest) = parse_pg_ident(input)?;
    let rest = rest.strip_prefix('.')?;
    let (name, rest) = parse_pg_ident(rest)?;
    let inside = rest.strip_prefix('(')?.strip_suffix(')')?;
    let args = split_top_level_args(inside)?;
    Some((schema, name, args))
}

fn parse_pg_ident(input: &str) -> Option<(String, &str)> {
    if let Some(rest) = input.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            if ch == '"' {
                if let Some(&(_, '"')) = chars.peek() {
                    chars.next();
                    out.push('"');
                } else {
                    return (!out.is_empty()).then_some((out, &rest[index + 1..]));
                }
            } else {
                out.push(ch);
            }
        }
        return None;
    }
    let bytes = input.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_lowercase() || first == b'_') {
        return None;
    }
    let end = bytes
        .iter()
        .position(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'$'))
        .unwrap_or(bytes.len());
    Some((input[..end].to_owned(), &input[end..]))
}

fn split_top_level_args(inside: &str) -> Option<Vec<&str>> {
    if inside.is_empty() {
        return Some(Vec::new());
    }
    let mut args = Vec::new();
    let mut quoted = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut chars = inside.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '"' {
            if quoted && matches!(chars.peek(), Some(&(_, '"'))) {
                chars.next();
            } else {
                quoted = !quoted;
            }
        } else if !quoted {
            match ch {
                '(' => depth += 1,
                ')' => depth = depth.checked_sub(1)?,
                ',' if depth == 0 => {
                    let arg = &inside[start..index];
                    if arg.is_empty() {
                        return None;
                    }
                    args.push(arg);
                    start = index + 1;
                }
                _ => {}
            }
        }
    }
    if quoted || depth != 0 || start >= inside.len() {
        return None;
    }
    args.push(&inside[start..]);
    Some(args)
}

pub(super) fn normalize_signature(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut quoted = false;
    let mut pending_space = false;
    for ch in input.trim().chars() {
        if ch == '"' {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            quoted = !quoted;
            out.push(ch);
            continue;
        }
        if quoted {
            out.push(ch);
            continue;
        }
        if ch.is_ascii_whitespace() {
            pending_space = !out.is_empty() && !out.ends_with(['(', ',']);
            continue;
        }
        if matches!(ch, '(' | ')' | ',') {
            pending_space = false;
            out.push(ch);
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

fn managed_file(root: &Path, directory: &Path, filename: &str) -> Option<PathBuf> {
    let mut components = Path::new(filename).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return None;
    }
    let relative = directory.join(filename);
    let metadata = fs::symlink_metadata(root.join(&relative)).ok()?;
    metadata.is_file().then_some(relative)
}
