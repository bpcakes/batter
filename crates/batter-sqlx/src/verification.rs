//! Read-only PostgreSQL schema and runtime-authority verification over an owned
//! [`crate::PgLease`]; acknowledges rollback before reuse and retires on error/interruption.
//! Does not run migrations, repair ACLs, or acknowledge server-session termination.

mod authority;
mod capacity;
mod catalog_rows;
mod executor;
pub(crate) mod managed_objects;
mod manifest;
mod migration;
mod policy;
mod report;
mod request;
mod schema_inspection;
mod sqlx_migration;
mod work;

pub use capacity::CapacityUse;
pub use manifest::{
    AuthorityAllowance, ColumnGrantGroup, CompiledExactRole, DatabaseGrantSpec, DeclarationPurpose,
    ExactRoleManifest, FragmentObjectPolicy, GrantFragment, GrantPlan, GrantRenderError,
    ManifestError, PublicDelivery, RelationGrantGroup, RoutineGrantSpec, SchemaGrantSpec,
};
pub use policy::{
    AdditionalMigrations, AllowedPrivilege, AuthorityPolicy, AuthorityPolicyBuilder, ColumnPolicy,
    DatabasePolicy, DiscoveryDefaults, DiscoveryScope, Identifier, MigrationExpectation,
    MigrationPolicy, ObjectDefaults, ObjectPrivilege, ParameterName, ParameterPolicy, PolicyError,
    PublicAllowance, PublicGrant, PublicObject, QualifiedName, RelationPolicy, RequiredPrivilege,
    RequiredSurface, RolePolicy, RoutinePolicy, RoutineSignature, RoutineType, SchemaPolicy,
    SequencePolicy, TypePolicy,
};
pub use report::{
    Finding, FindingKind, RoleAttribute, SupportedSurface, UnsupportedSurface, VerificationError,
    VerificationReport, VerificationStatus,
};
pub use request::{
    PlanError, SchemaInspectionPolicy, SqlxLedgerMode, SqlxMigrationManifest, VerificationPlan,
};

pub(crate) use policy::coverage::temporary_namespace;
pub(crate) use policy::{MAX_AUTHORITY_INPUTS, ensure_authority_inputs};

use batter_core::operation::{OperationContext, OperationError};
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Default)]
struct InspectionFragment {
    findings: Vec<Finding>,
    supported: Vec<SupportedSurface>,
    unsupported: Vec<UnsupportedSurface>,
    evaluated_items: usize,
    capacity: Vec<CapacityUse>,
}

/// Verify schema, ledger, and authority on a fresh lease in a `REPEATABLE READ` snapshot,
/// retiring it on error, interruption, or panic; returns redacted [`VerificationError`].
/// Rejects [`UnsupportedSurface::TemporaryNamespaces`] and
/// [`UnsupportedSurface::InheritedMigrationLedgers`]; inspect [`VerificationReport::unsupported`].
///
/// ```no_run
/// use batter_core::operation::OperationContext;
/// use batter_sqlx::verification::{verify, VerificationPlan, VerificationStatus};
/// # async fn check(pool: &sqlx::PgPool, context: &OperationContext,
/// # plan: VerificationPlan<'_>) -> Result<(), Box<dyn std::error::Error>> {
/// let report = verify(pool, context, plan).await?;
/// if report.status() != VerificationStatus::WithinDeclaredPolicy {
///     return Err("database policy verification did not pass".into());
/// }
/// # Ok(()) }
/// ```
pub async fn verify(
    pool: &PgPool,
    context: &OperationContext,
    plan: VerificationPlan<'_>,
) -> Result<VerificationReport, OperationError<VerificationError>> {
    executor::execute(pool, context, plan).await
}

/// Verify only [`SupportedSurface::MigrationLedger`] using the same semantics as [`verify`].
/// Rejects inherited ledgers and temporary namespaces; returns [`verify`] errors.
///
/// ```no_run
/// # async fn check(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext,
/// # policy: &batter_sqlx::verification::MigrationPolicy)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// let report = batter_sqlx::verification::verify_migrations(pool, context, policy).await?;
/// assert!(report.supported().contains(
///     &batter_sqlx::verification::SupportedSurface::MigrationLedger));
/// # Ok(()) }
/// ```
///
/// ```no_run
/// # async fn check(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext,
/// # policy: &batter_sqlx::verification::MigrationPolicy)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use batter_sqlx::verification::{verify_migrations, UnsupportedSurface, VerificationStatus};
/// let report = verify_migrations(pool, context, policy).await?;
/// if report.unsupported().contains(&UnsupportedSurface::InheritedMigrationLedgers) {
///     assert_eq!(report.status(), VerificationStatus::Incomplete);
/// }
/// # Ok(()) }
/// ```
///
/// ```no_run
/// # async fn check(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use batter_sqlx::verification::{AuthorityPolicyBuilder, DiscoveryScope, Identifier,
///     UnsupportedSurface, VerificationStatus, verify_authority};
/// let policy = AuthorityPolicyBuilder {
///     discovery: DiscoveryScope::Schemas(vec![Identifier::new("pg_temp")?]),
///     ..AuthorityPolicyBuilder::default()
/// }.build()?;
/// let report = verify_authority(pool, context, &policy).await?;
/// assert_eq!(report.status(), VerificationStatus::Incomplete);
/// assert!(report.unsupported().contains(&UnsupportedSurface::TemporaryNamespaces));
/// # Ok(()) }
/// ```
pub async fn verify_migrations(
    pool: &PgPool,
    context: &OperationContext,
    policy: &MigrationPolicy,
) -> Result<VerificationReport, OperationError<VerificationError>> {
    verify(pool, context, VerificationPlan::migrations(policy)).await
}

/// Verify only serving authority using [`verify`] semantics without reading a ledger.
/// Rejects temporary namespaces; missing privileges report [`FindingKind::MissingPrivilege`].
/// Completed inspections report [`UnsupportedSurface::RowLevelSecurity`] without checking relation RLS.
///
/// ```no_run
/// # async fn check(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext,
/// # policy: &batter_sqlx::verification::AuthorityPolicy)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// let report = batter_sqlx::verification::verify_authority(pool, context, policy).await?;
/// assert!(!report.supported().contains(
///     &batter_sqlx::verification::SupportedSurface::MigrationLedger));
/// # Ok(()) }
/// ```
///
/// ```no_run
/// # async fn check(pool: &sqlx::PgPool, context: &batter_core::operation::OperationContext)
/// # -> Result<(), Box<dyn std::error::Error>> {
/// use batter_sqlx::verification::{AuthorityPolicyBuilder, DiscoveryScope, Identifier,
///     UnsupportedSurface, VerificationStatus, verify_authority};
/// let policy = AuthorityPolicyBuilder {
///     discovery: DiscoveryScope::Schemas(vec![Identifier::new("pg_temp")?]),
///     ..AuthorityPolicyBuilder::default()
/// }.build()?;
/// let report = verify_authority(pool, context, &policy).await?;
/// assert_eq!(report.status(), VerificationStatus::Incomplete);
/// assert!(report.unsupported().contains(&UnsupportedSurface::TemporaryNamespaces));
/// # Ok(()) }
/// ```
pub async fn verify_authority(
    pool: &PgPool,
    context: &OperationContext,
    policy: &AuthorityPolicy,
) -> Result<VerificationReport, OperationError<VerificationError>> {
    verify(pool, context, VerificationPlan::authority(policy)).await
}

/// Verify one SQLx 0.9 ledger's shape and selected history without running migrations.
/// Locks any existing ledger before snapshot; [`SqlxLedgerMode::InstalledSubset`] requires
/// snapshot proof of absence. Returns [`verify`] errors.
pub async fn verify_sqlx_migrations(
    pool: &PgPool,
    context: &OperationContext,
    manifest: &SqlxMigrationManifest,
) -> Result<VerificationReport, OperationError<VerificationError>> {
    verify(pool, context, VerificationPlan::sqlx_migrations(manifest)).await
}

/// Verify only [`SupportedSurface::ManagedObjects`] without applying, repairing, or dropping.
/// See [`VerificationPlan::managed_objects`] for findings; returns [`verify`] errors.
pub async fn verify_managed_objects(
    pool: &PgPool,
    context: &OperationContext,
    manifest: &crate::managed::ManagedObjectManifest,
) -> Result<VerificationReport, OperationError<VerificationError>> {
    verify(pool, context, VerificationPlan::managed_objects(manifest)).await
}

/// Verify a compiled exact role with its ownership safeguard enabled.
/// Matches [`verify`] with [`VerificationPlan::exact_role`] and returns [`verify`] errors.
/// Completed inspections report [`UnsupportedSurface::RowLevelSecurity`] without checking relation RLS.
pub async fn verify_exact_role(
    pool: &PgPool,
    context: &OperationContext,
    role: &CompiledExactRole,
) -> Result<VerificationReport, OperationError<VerificationError>> {
    verify(pool, context, VerificationPlan::exact_role(role)).await
}

pub(crate) type PgTransaction<'c> = Transaction<'c, Postgres>;
