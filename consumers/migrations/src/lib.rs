//! Compiled SQLx migrators for the catalog integration tests.

use sqlx::migrate::Migrator;

/// An immutable format-1 history with a late loose migration.
pub static MIXED: Migrator = include!(concat!(env!("OUT_DIR"), "/", "mixed.rs"));

/// A separate loose-only catalog from the same build script.
pub static OTHER: Migrator = include!(concat!(env!("OUT_DIR"), "/other.rs"));
