use crate::Error;
use crate::error::Result;
use sha2::{Digest, Sha384};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Which half of a migration to inspect.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Direction {
    /// A simple or reversible forward file.
    Up,
    /// A reversible rollback file.
    Down,
}

/// A validated SQL file, including its original spelling and transaction marker.
#[derive(Debug)]
pub struct File {
    pub(crate) name: String,
    pub(crate) version: i64,
    pub(crate) direction: Direction,
    pub(crate) sql: String,
    pub(crate) pack: Option<String>,
}

impl File {
    /// Original filename relative to the SQLx directory.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// SQLx's numeric identity, independent of zero padding.
    pub fn version(&self) -> i64 {
        self.version
    }

    /// SQLx execution direction.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Unmodified UTF-8 input to SQLx.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// SHA-256 of the containing pack, absent for loose files.
    pub fn pack(&self) -> Option<&str> {
        self.pack.as_deref()
    }

    /// The stock SQLx checksum, before any consumer-specific normalization.
    pub fn checksum(&self) -> String {
        hex(&Sha384::digest(self.sql.as_bytes()))
    }
}

pub(crate) type FileMap = BTreeMap<(i64, Direction), Arc<File>>;

pub(crate) fn insert_file(
    files: &mut FileMap,
    name: String,
    sql: String,
    pack: Option<String>,
) -> Result<()> {
    let (version, direction) = parse_name(&name)?;
    if let Some(other) = files.get(&(version, direction)) {
        return Err(Error::Validation(format!(
            "duplicate migration version {version}: {} and {name}",
            other.name
        )));
    }
    files.insert(
        (version, direction),
        Arc::new(File {
            name,
            version,
            direction,
            sql,
            pack,
        }),
    );
    Ok(())
}

pub(crate) fn verify_rollbacks(files: &FileMap) -> Result<()> {
    for file in files.values().filter(|f| f.direction == Direction::Down) {
        let up = file
            .name
            .strip_suffix(".down.sql")
            .ok_or_else(|| Error::Validation("missing down suffix".into()))?
            .to_owned()
            + ".up.sql";
        if !files
            .get(&(file.version, Direction::Up))
            .is_some_and(|other| other.name == up && other.pack == file.pack)
        {
            return Err(Error::Validation(format!(
                "orphan or split rollback {} (expected {up} in the same source)",
                file.name
            )));
        }
    }
    Ok(())
}

pub(crate) fn parse_name(name: &str) -> Result<(i64, Direction)> {
    let (version, description) = name
        .split_once('_')
        .ok_or_else(|| Error::Validation(format!("invalid migration {name}")))?;
    if !(version.bytes().all(|ch| ch.is_ascii_digit())
        && description.ends_with(".sql")
        && description
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch)))
    {
        return Err(Error::Validation(format!(
            "invalid migration filename {name}"
        )));
    }
    let version = version
        .parse::<i64>()
        .map_err(|_| Error::Validation(format!("invalid version in {name}")))?;
    Ok((
        version,
        if name.ends_with(".down.sql") {
            Direction::Down
        } else {
            Direction::Up
        },
    ))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing to a string cannot fail");
    }
    result
}
