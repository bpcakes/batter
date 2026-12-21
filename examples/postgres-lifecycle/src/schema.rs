use batter::{
    BoxError,
    operation::OperationContext,
    sqlx::{
        PgLease,
        managed::{
            AppliedManagedObjects, ManagedObject, ManagedObjectManifest, ManagedRevision,
            PublicExecute,
        },
        verification::{
            Identifier, MigrationExpectation, QualifiedName, RoutineSignature, SqlxLedgerMode,
            SqlxMigrationManifest, VerificationPlan, VerificationReport, VerificationStatus,
            verify,
        },
    },
};
use sqlx::{PgPool, migrate::Migrator};
use std::fmt;

pub static MIGRATOR: Migrator = include!(concat!(env!("OUT_DIR"), "/lifecycle.rs"));

pub fn managed_objects() -> Result<ManagedObjectManifest, BoxError> {
    Ok(ManagedObjectManifest::new(
        ManagedRevision::new(1).expect("valid revision"),
        QualifiedName::new("lifecycle", "managed_objects")?,
        PublicExecute::Revoke,
        [
            ManagedObject::function(
                RoutineSignature::new("lifecycle", "touch_updated_at", [])?,
                include_str!("../objects/touch_updated_at.sql"),
            )?,
            ManagedObject::trigger(
                QualifiedName::new("lifecycle", "records")?,
                Identifier::new("records_touch_updated_at")?,
                include_str!("../objects/records_touch_updated_at.sql"),
            )?,
            ManagedObject::function(
                RoutineSignature::new("lifecycle", "require_note", [])?,
                include_str!("../objects/require_note.sql"),
            )?,
            ManagedObject::constraint_trigger(
                QualifiedName::new("lifecycle", "records")?,
                Identifier::new("records_note_present")?,
                include_str!("../objects/records_note_present.sql"),
            )?,
        ],
        [],
    )?)
}

pub fn migration_manifest() -> Result<SqlxMigrationManifest, BoxError> {
    Ok(SqlxMigrationManifest::new(
        QualifiedName::new("public", "_sqlx_migrations")?,
        SqlxLedgerMode::Exact,
        MIGRATOR
            .iter()
            .filter(|migration| !migration.migration_type.is_down_migration())
            .map(|migration| {
                MigrationExpectation::new(migration.version, migration.checksum.to_vec())
            }),
    )?)
}

pub async fn apply(
    pool: &PgPool,
    context: &OperationContext,
    objects: &ManagedObjectManifest,
) -> Result<AppliedManagedObjects, BoxError> {
    let lease = PgLease::acquire(pool, context).await?;
    Ok(context
        .run("postgres.schema", |_| {
            lease.migrate_and_apply(&MIGRATOR, objects)
        })
        .await?)
}

pub async fn verify_release(
    pool: &PgPool,
    context: &OperationContext,
    objects: &ManagedObjectManifest,
) -> Result<(), BoxError> {
    let migrations = migration_manifest()?;
    let plan = VerificationPlan::sqlx_migrations(&migrations).with_managed_objects(objects)?;
    let report = verify(pool, context, plan).await?;
    if report.status() == VerificationStatus::WithinDeclaredPolicy {
        Ok(())
    } else {
        Err(SchemaMismatch { report }.into())
    }
}

pub struct SchemaMismatch {
    pub report: VerificationReport,
}

impl fmt::Display for SchemaMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("database schema does not match this release")
    }
}

impl fmt::Debug for SchemaMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchemaMismatch")
            .field("report", &self.report)
            .finish()
    }
}

impl std::error::Error for SchemaMismatch {}
