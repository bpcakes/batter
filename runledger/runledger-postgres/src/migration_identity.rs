use std::sync::LazyLock;

use sha2::{Digest, Sha256};
use sqlx::migrate::{Migration, MigrationType};

use crate::MIGRATOR;

pub const RUNLEDGER_POSTGRES_VERSION: &str = env!("CARGO_PKG_VERSION");

static BUNDLE: LazyLock<MigrationBundle> = LazyLock::new(|| {
    let mut migrations: Vec<_> = MIGRATOR.iter().collect();
    migrations.sort_by_key(|migration| {
        (
            migration.version,
            migration_type_tag(migration.migration_type),
        )
    });
    let bundle_fingerprint = fingerprint_bundle(&migrations);
    MigrationBundle {
        pipeline_fingerprint: fingerprint_pipeline(RUNLEDGER_POSTGRES_VERSION, &bundle_fingerprint),
        bundle_fingerprint,
        migrations,
    }
});

/// Inspects the compiled migration manifest without database or filesystem access.
/// Prefer [`crate::ensure_schema_compatible_after_idempotency_cutover`] to check a live DB.
///
/// ```
/// let bundle = runledger_postgres::migration_bundle();
/// assert_eq!(bundle.library_version(), runledger_postgres::RUNLEDGER_POSTGRES_VERSION);
/// let pipeline_input: [u8; 32] = bundle.pipeline_fingerprint();
/// for migration in bundle.migrations() {
///     // Compare version, migration_type, checksum, and sql with a vendored bundle.
///     assert!(!migration.checksum.is_empty());
/// }
/// ```
#[must_use]
pub fn migration_bundle() -> &'static MigrationBundle {
    &BUNDLE
}

/// Read-only manifest of embedded up and down migrations (not applied DB history).
/// Retains [`MIGRATOR`] inspection and startup helpers.
#[derive(Debug)]
pub struct MigrationBundle {
    migrations: Vec<&'static Migration>,
    bundle_fingerprint: [u8; 32],
    pipeline_fingerprint: [u8; 32],
}

impl MigrationBundle {
    #[must_use]
    pub const fn library_version(&self) -> &'static str {
        RUNLEDGER_POSTGRES_VERSION
    }

    /// Iterates bundled entries sorted by version ascending, then `Simple`, `Up`, and `Down`.
    /// This order is for identity/inspection; filter with `migration_type.is_up_migration()`.
    pub fn migrations(&self) -> impl ExactSizeIterator<Item = &'static Migration> + Clone + '_ {
        self.migrations.iter().copied()
    }

    /// Returns the SHA-256 v1 fingerprint of the sorted bundle, excluding crate version and SQL
    /// paths/timestamps (hashes `runledger-postgres:migration-bundle:v1\0`, count, version,
    /// description, type tag, SQLx checksum, and `no_tx` with big-endian length framing).
    #[must_use]
    pub const fn bundle_fingerprint(&self) -> [u8; 32] {
        self.bundle_fingerprint
    }

    /// Returns the SHA-256 v1 fingerprint of the library version and [`Self::bundle_fingerprint`].
    /// Invalidates on release bumps, not patched builds or live schema state.
    #[must_use]
    pub const fn pipeline_fingerprint(&self) -> [u8; 32] {
        self.pipeline_fingerprint
    }
}

fn fingerprint_bundle(migrations: &[&Migration]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"runledger-postgres:migration-bundle:v1\0");
    digest.update((migrations.len() as u64).to_be_bytes());
    for migration in migrations {
        digest.update(migration.version.to_be_bytes());
        add_frame(&mut digest, migration.description.as_bytes());
        digest.update([migration_type_tag(migration.migration_type)]);
        add_frame(&mut digest, &migration.checksum);
        digest.update([u8::from(migration.no_tx)]);
    }
    digest.finalize().into()
}

fn fingerprint_pipeline(version: &str, bundle_fingerprint: &[u8; 32]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"runledger-postgres:migration-pipeline:v1\0");
    add_frame(&mut digest, version.as_bytes());
    digest.update(bundle_fingerprint);
    digest.finalize().into()
}

fn migration_type_tag(migration_type: MigrationType) -> u8 {
    match migration_type {
        MigrationType::Simple => 0,
        MigrationType::ReversibleUp => 1,
        MigrationType::ReversibleDown => 2,
    }
}

fn add_frame(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

#[cfg(test)]
mod tests;
