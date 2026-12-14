//! Compare compiled history with the consumer's original flat SQLx source.

use sqlx::migrate::{MigrationSource, Migrator};
use std::fs;

static MIXED: Migrator = include!(concat!(env!("OUT_DIR"), "/mixed.rs"));
static OTHER: Migrator = include!(concat!(env!("OUT_DIR"), "/other.rs"));

#[tokio::test]
async fn compiled_pack_matches_the_original_sqlx_source() {
    let plain = tempfile::tempdir().expect("flat SQLx source");
    for (name, sql) in [
        ("2_late.sql", "SELECT 1;"),
        ("10_tea_time.up.sql", "-- no-transaction\r\nSELECT '☀';\r\n"),
        ("10_tea_time.down.sql", "SELECT 2;"),
        (
            "21_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.sql",
            "SELECT 2;",
        ),
        (
            "20261214090000_preserve_the_original_description_and_checksum_for_previously_archived_long_migration_filenames.sql",
            "SELECT 1;",
        ),
    ] {
        fs::write(plain.path().join(name), sql).expect("original migration");
    }
    let original = plain.path().resolve().await.expect("SQLx resolution");
    assert_eq!(MIXED.iter().count(), original.len(), "all migrations");
    for (compiled, expected) in MIXED.iter().zip(original) {
        assert_eq!(compiled, &expected, "version, order and direction");
        assert_eq!(compiled.description, expected.description, "description");
        assert_eq!(compiled.sql.as_str(), expected.sql.as_str(), "SQL bytes");
        assert_eq!(compiled.checksum, expected.checksum, "checksum");
        assert_eq!(compiled.no_tx, expected.no_tx, "transaction marker");
    }
    assert_eq!(OTHER.iter().count(), 1, "independent bundle");
    let other = OTHER.iter().next().expect("other bundle's SQL");
    assert_eq!(other.sql.as_str(), "SELECT 42;", "distinct build output");
}
