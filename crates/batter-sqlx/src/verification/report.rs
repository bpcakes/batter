use super::CapacityUse;
use super::policy::{ObjectPrivilege, PolicyError};
use crate::SqlxFailure;
use std::fmt;

/// The result of comparing one snapshot with the declared policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationStatus {
    /// Every requested surface was observed and no policy violation occurred. Surfaces listed
    /// by [`VerificationReport::unsupported`] were not checked.
    WithinDeclaredPolicy,
    /// At least one observed object, role or migration violates the policy.
    Violations,
    /// A requested observation was unavailable or an explicitly required
    /// unsupported surface prevented a complete conclusion.
    Incomplete,
}

/// Stable category for a safe, non-native verification finding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FindingKind {
    /// The installed managed release revision differs or has invalid metadata.
    ManagedObjectRevisionMismatch,
    /// A required migration version has no ledger row.
    MissingMigration,
    /// A required migration's ledger checksum differs from the expected one.
    MigrationChecksumMismatch,
    /// A required migration's ledger row is not marked successful.
    UnsuccessfulMigration,
    /// A ledger row that the additional-migration policy does not permit.
    UnexpectedMigration,
    /// One migration version has more than one ledger row.
    DuplicateMigrationRow,
    /// A migration or managed-object ledger exceeded the verifier's bounded
    /// row capacity.
    MigrationLedgerLimit,
    /// A required ledger column is absent.
    MissingLedgerColumn,
    /// A required ledger column has the wrong type, schema or nullability.
    LedgerColumnShape,
    /// Row-level security could filter migration or managed-object ledger rows
    /// and invalidate the ledger comparison.
    LedgerRowSecurity,
    /// A reachable role carries a role attribute the policy does not permit.
    RoleAttribute,
    /// The login holds `ADMIN` authority over a role outside the allowed admin roles.
    RoleAdminOption,
    /// A reachable role owns a declared object whose policy does not permit ownership.
    Ownership,
    /// A reachable role or PUBLIC holds a privilege the policy does not permit.
    Privilege,
    /// A privilege carries a grant option the policy does not permit.
    GrantOption,
    /// A reachable role holds configuration-parameter authority the policy does not permit.
    ProtectedParameter,
    /// A declared or required object does not exist in the snapshot.
    MissingObject,
    /// A requested built-in or required custom parameter lacks observable context (Incomplete).
    ParameterUnobservable,
    /// Effective current role lacks a required catalog privilege.
    MissingPrivilege,
    /// A SQLx ledger did not have exactly the six SQLx 0.9 columns and exact
    /// `version` primary key.
    SqlxLedgerShape,
    /// A scoped SECURITY DEFINER routine did not store exactly the required
    /// `search_path` configuration.
    SecurityDefinerSearchPath,
    /// A capability-reachable role owns the current database or an object in it.
    ReachableOwnership,
    /// The managed-object ledger relation does not exist, so no managed object
    /// set was applied to this database. `object` is the quoted ledger.
    MissingManagedObjectLedger,
    /// Managed-object ledger lacks the expected six `NOT NULL` columns and `identity` primary key.
    ManagedObjectLedgerShape,
    /// A declared managed object has no ledger row. `object` is its identity.
    MissingManagedObject,
    /// A ledger row names an object the manifest does not declare.
    UnexpectedManagedObject,
    /// A ledger row records another kind or source checksum than the declared
    /// entry, so a different source was applied.
    ManagedObjectChecksumMismatch,
    /// The live catalog definition is absent, of another kind, or no longer
    /// renders to the hash apply recorded: out-of-band DDL changed it.
    ManagedObjectDrift,
    /// The ledger's set row is absent, records another manifest digest, or
    /// disagrees with the recorded object rows. `object` is the quoted ledger.
    ManagedObjectSetDigest,
    /// A retired managed object still exists in the catalog.
    RetiredManagedObjectPresent,
    /// `PUBLIC` holds `EXECUTE` on a managed routine whose manifest revokes it.
    ManagedObjectPublicExecute,
}

/// The exact non-inherited role attribute carried by a reachable execution
/// identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoleAttribute {
    /// Unrestricted PostgreSQL superuser authority.
    Superuser,
    /// Permission to create databases.
    CreateDatabase,
    /// Permission to create and administer roles within PostgreSQL's rules.
    CreateRole,
    /// Permission to initiate replication and manage replication slots.
    Replication,
    /// Permission to bypass row-level security policies.
    BypassRowLevelSecurity,
    /// Membership in a catalog-known predefined role.
    PredefinedRole,
}

/// A structured finding with only policy/catalog identifiers, never a native
/// SQLx error or arbitrary server error string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Finding {
    /// Stable category for this observation.
    pub kind: FindingKind,
    /// Catalog or policy object identity when applicable, formatted per category.
    /// Uses `RoutineSignature` for declared routines, `#oid` for definers, or trigger identity.
    pub object: Option<String>,
    /// Reachable role or PUBLIC identity, when the category has one.
    pub subject: Option<String>,
    /// Object privilege involved in the finding, when applicable.
    pub privilege: Option<ObjectPrivilege>,
    /// Exact non-inherited role attribute, when `kind` is `RoleAttribute`.
    pub role_attribute: Option<RoleAttribute>,
}

impl Finding {
    pub(crate) fn new(
        kind: FindingKind,
        object: impl Into<Option<String>>,
        subject: impl Into<Option<String>>,
        privilege: Option<ObjectPrivilege>,
    ) -> Self {
        Self {
            kind,
            object: object.into(),
            subject: subject.into(),
            privilege,
            role_attribute: None,
        }
    }

    pub(crate) fn role_attribute(role: String, attribute: RoleAttribute) -> Self {
        Self {
            kind: FindingKind::RoleAttribute,
            object: Some(role),
            subject: None,
            privilege: None,
            role_attribute: Some(attribute),
        }
    }
}

/// PostgreSQL catalog/ACL capability proven by this generic verifier.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SupportedSurface {
    /// Required privileges evaluated for current-role INHERIT/PUBLIC authority.
    RequiredPrivileges,
    /// Bounded discovery of supported object kinds inside selected schemas.
    ObjectDiscovery,
    /// Migration ledger row and checksum checks.
    MigrationLedger,
    /// Explicit role-membership edges and reachability.
    RoleMembership,
    /// Reachable role attributes and predefined-role policy.
    RoleAttributes,
    /// Current-database ACLs.
    DatabaseAcl,
    /// Selected schema ACLs.
    SchemaAcl,
    /// Selected relation ACLs.
    RelationAcl,
    /// Selected column ACLs.
    ColumnAcl,
    /// Selected sequence ACLs.
    SequenceAcl,
    /// Selected user-defined type ACLs.
    TypeAcl,
    /// Selected routine ACLs and structural identities.
    RoutineAcl,
    /// Protected-parameter ACLs.
    ParameterAcl,
    /// PUBLIC ACL entries for declared objects and explicit parameter ACLs.
    PublicAcl,
    /// Direct and inherited ownership authority for declared objects.
    Ownership,
    /// Exact SQLx 0.9 ledger shape and selected history.
    SqlxMigrationLedger,
    /// Exact stored `search_path` configuration on scoped definer routines.
    SecurityDefinerConfiguration,
    /// Current-database ownership reachable from the authenticated login.
    CurrentDatabaseOwnership,
    /// Managed-object ledger rows, set digest, live rendered definitions,
    /// retirements and the declared `PUBLIC` `EXECUTE` policy.
    ManagedObjects,
}

/// A requested or known boundary that this generic checker does not prove.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum UnsupportedSurface {
    /// A migration ledger participates in table inheritance, making verification Incomplete.
    InheritedMigrationLedgers,
    /// Selected temporary namespaces (`pg_temp*`, `pg_toast_temp_*`) always return Incomplete.
    TemporaryNamespaces,
    /// Function bodies, trigger behavior, execution context, and unrequested schema settings.
    SecurityDefinerBody,
    /// Extension membership and upgrade semantics (caller-declared object ACLs are still checked).
    ExtensionSemantics,
    /// Role defaults and settings outside the inspected protected-parameter
    /// ACLs are not a proof of runtime behavior.
    RoleDefaults,
    /// Foreign-server definitions and ownership.
    ForeignServers,
    /// Foreign-data-wrapper definitions and ownership.
    ForeignDataWrappers,
    /// Tablespace ownership and access.
    Tablespaces,
    /// Large-object ownership and ACLs.
    LargeObjects,
    /// Other databases in the cluster.
    OtherDatabases,
    /// Publication definitions and membership.
    Publications,
    /// Event-trigger definitions and execution.
    EventTriggers,
    /// Procedural-language installation and trust.
    Languages,
    /// Row-level security on relations inspected by authority verification (declared or
    /// discovered): enablement, `FORCE` and policies are not checked (ledger RLS is checked separately).
    RowLevelSecurity,
    /// The connected server is outside the PostgreSQL 18 contract.
    PostgresVersion,
    /// A requested built-in or custom parameter lacks observable context in `pg_settings`.
    ParameterVisibility,
    /// A protected migration ledger could not be coupled to the relation locked before snapshot.
    UnprotectedMigrationLedger,
    /// Current-database ownership catalog evidence had an unknown form and
    /// could not safely be classified.
    OwnershipCatalog,
    /// Managed-object ledger could not be coupled to the locked relation or uses inheritance.
    UnprotectedManagedObjectLedger,
}

/// A successful snapshot report.
///
/// Verification is a gate: the report must be inspected, not merely awaited.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use batter_core::operation::OperationContext;
/// use batter_sqlx::verification::{VerificationPlan, verify};
/// async fn ignored(pool: &sqlx::PgPool, ctx: &OperationContext, plan: VerificationPlan<'_>)
///     -> Result<(), Box<dyn std::error::Error>> {
///     verify(pool, ctx, plan).await?;
///     Ok(())
/// }
/// ```
#[must_use = "inspect status() before proceeding; verification ran but its outcome is unread"]
pub struct VerificationReport {
    pub(crate) status: VerificationStatus,
    pub(crate) findings: Vec<Finding>,
    pub(crate) supported: Vec<SupportedSurface>,
    pub(crate) unsupported: Vec<UnsupportedSurface>,
    pub(crate) session_user: String,
    pub(crate) current_user: String,
    pub(crate) capacity: Vec<CapacityUse>,
}

impl VerificationReport {
    pub(crate) fn new(
        findings: Vec<Finding>,
        mut supported: Vec<SupportedSurface>,
        mut unsupported: Vec<UnsupportedSurface>,
        session_user: String,
        current_user: String,
        required: &[super::policy::RequiredSurface],
    ) -> Self {
        let required_missing = required.iter().any(|surface| {
            unsupported.iter().any(|candidate| {
                matches!(
                    (surface, candidate),
                    (
                        super::policy::RequiredSurface::SecurityDefinerBody,
                        UnsupportedSurface::SecurityDefinerBody,
                    ) | (
                        super::policy::RequiredSurface::ExtensionSemantics,
                        UnsupportedSurface::ExtensionSemantics,
                    ) | (
                        super::policy::RequiredSurface::RoleDefaults,
                        UnsupportedSurface::RoleDefaults,
                    ) | (
                        super::policy::RequiredSurface::ForeignServers,
                        UnsupportedSurface::ForeignServers,
                    ) | (
                        super::policy::RequiredSurface::ForeignDataWrappers,
                        UnsupportedSurface::ForeignDataWrappers,
                    ) | (
                        super::policy::RequiredSurface::Tablespaces,
                        UnsupportedSurface::Tablespaces,
                    ) | (
                        super::policy::RequiredSurface::LargeObjects,
                        UnsupportedSurface::LargeObjects,
                    ) | (
                        super::policy::RequiredSurface::OtherDatabases,
                        UnsupportedSurface::OtherDatabases,
                    ) | (
                        super::policy::RequiredSurface::Publications,
                        UnsupportedSurface::Publications,
                    ) | (
                        super::policy::RequiredSurface::EventTriggers,
                        UnsupportedSurface::EventTriggers,
                    ) | (
                        super::policy::RequiredSurface::Languages,
                        UnsupportedSurface::Languages,
                    ) | (
                        super::policy::RequiredSurface::RowLevelSecurity,
                        UnsupportedSurface::RowLevelSecurity,
                    )
                )
            })
        });
        let parameter_unobservable = findings
            .iter()
            .any(|finding| finding.kind == FindingKind::ParameterUnobservable);
        if parameter_unobservable && !unsupported.contains(&UnsupportedSurface::ParameterVisibility)
        {
            unsupported.push(UnsupportedSurface::ParameterVisibility);
        }
        let inherently_incomplete = unsupported.iter().any(|surface| {
            matches!(
                surface,
                UnsupportedSurface::UnprotectedMigrationLedger
                    | UnsupportedSurface::OwnershipCatalog
                    | UnsupportedSurface::UnprotectedManagedObjectLedger
            )
        });
        let status = if parameter_unobservable || inherently_incomplete {
            VerificationStatus::Incomplete
        } else if !findings.is_empty() {
            VerificationStatus::Violations
        } else if required_missing {
            VerificationStatus::Incomplete
        } else {
            VerificationStatus::WithinDeclaredPolicy
        };
        supported.sort_unstable();
        supported.dedup();
        unsupported.sort_unstable();
        unsupported.dedup();
        Self {
            status,
            findings,
            supported,
            unsupported,
            session_user,
            current_user,
            capacity: Vec::new(),
        }
    }

    pub(crate) fn incomplete(
        mut unsupported: Vec<UnsupportedSurface>,
        session_user: String,
        current_user: String,
    ) -> Self {
        unsupported.sort_unstable();
        unsupported.dedup();
        Self {
            status: VerificationStatus::Incomplete,
            findings: Vec::new(),
            supported: Vec::new(),
            unsupported,
            session_user,
            current_user,
            capacity: Vec::new(),
        }
    }

    /// Return the policy verdict for this snapshot.
    pub fn status(&self) -> VerificationStatus {
        self.status
    }

    /// Return structured observed policy violations.
    pub fn findings(&self) -> &[Finding] {
        &self.findings
    }

    /// Return the bounded surfaces not proven by this checker, in [`UnsupportedSurface`] order.
    pub fn unsupported(&self) -> &[UnsupportedSurface] {
        &self.unsupported
    }

    /// Return the catalog and ACL surfaces evaluated, in [`SupportedSurface`] declaration order.
    pub fn supported(&self) -> &[SupportedSurface] {
        &self.supported
    }

    /// Return fixed verification limits used by half or more (compiled authority inputs,
    /// routine-signature bytes, migration history, definer settings, reachable ownership, and
    /// managed limits); authority catalog object counts have no fixed row cap.
    pub fn capacity(&self) -> &[CapacityUse] {
        &self.capacity
    }

    /// Return the initially authenticated PostgreSQL role recovered via transaction-local auth.
    pub fn session_user(&self) -> &str {
        &self.session_user
    }

    /// Return the effective PostgreSQL identity present when verification began.
    pub fn current_user(&self) -> &str {
        &self.current_user
    }

    /// Whether the observed snapshot satisfied the declared policy; check
    /// [`Self::unsupported`] for unchecked surfaces such as [`UnsupportedSurface::RowLevelSecurity`].
    pub fn is_within_declared_policy(&self) -> bool {
        self.status == VerificationStatus::WithinDeclaredPolicy
    }
}

impl fmt::Debug for VerificationReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VerificationReport")
            .field("status", &self.status)
            .field("finding_count", &self.findings.len())
            .field("supported_count", &self.supported.len())
            .field("unsupported_count", &self.unsupported.len())
            .field("session_user", &"<redacted>")
            .field("current_user", &"<redacted>")
            .finish()
    }
}

/// A redacted failure from catalog inspection, native SQLx, or rollback.
pub enum VerificationError {
    /// A native SQLx query, connection or transaction operation failed.
    Native(SqlxFailure),
    /// Identifier outside the bounded catalog model; retains [`PolicyError`] as source only.
    CatalogIdentity(PolicyError),
    /// Catalog discovery violated structural policy invariants (retains [`PolicyError`] source).
    CatalogPolicyExpansion(PolicyError),
    /// Authenticated session identity was absent from the role catalog; fails closed.
    MissingSessionUser,
    /// A catalog query returned more rows than its limit; no truncated result or partial report is returned.
    CatalogRows {
        /// The catalog the query read (a fixed label).
        catalog: &'static str,
        /// The most rows one catalog query may return.
        limit: usize,
    },
    /// Managed objects, `SECURITY DEFINER` settings size, a parameter name, or migration cursor naming exceeded its bound.
    CatalogCapacity,
    /// Evaluation exceeded 100k findings, their 16 MiB payload, or 256 MiB of discovered
    /// routine signatures; checkout is retired.
    EvaluationCapacity,
    /// Checkout retained a SQLx-managed transaction.
    ConnectionState,
    /// Rolling back the read-only snapshot transaction failed.
    Rollback {
        /// The verification failure that preceded the rollback, if any.
        primary: Option<Box<Self>>,
        /// The native rollback failure.
        source: SqlxFailure,
    },
}

impl fmt::Display for VerificationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Native(_) => "PostgreSQL verification query failed",
            Self::CatalogIdentity(_) => "PostgreSQL verification catalog identity is unsupported",
            Self::CatalogPolicyExpansion(_) => {
                "PostgreSQL catalog expansion violated verification policy invariants"
            }
            Self::ConnectionState => "verification checkout retained managed transaction state",
            Self::CatalogRows { catalog, limit } => {
                return write!(
                    formatter,
                    "PostgreSQL verification catalog capacity exceeded: {catalog} returned more than {limit} rows"
                );
            }
            Self::CatalogCapacity => "PostgreSQL verification catalog capacity exceeded",
            Self::EvaluationCapacity => "PostgreSQL verification evaluation capacity exceeded",
            Self::MissingSessionUser => "PostgreSQL session user was absent from the role catalog",
            Self::Rollback { .. } => "PostgreSQL verification rollback failed",
        })
    }
}

impl fmt::Debug for VerificationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Native(_) => "VerificationError::Native",
            Self::CatalogIdentity(_) => "VerificationError::CatalogIdentity",
            Self::CatalogPolicyExpansion(_) => "VerificationError::CatalogPolicyExpansion",
            Self::ConnectionState => "VerificationError::ConnectionState",
            Self::CatalogRows { .. } => "VerificationError::CatalogRows",
            Self::CatalogCapacity => "VerificationError::CatalogCapacity",
            Self::EvaluationCapacity => "VerificationError::EvaluationCapacity",
            Self::MissingSessionUser => "VerificationError::MissingSessionUser",
            Self::Rollback {
                primary: Some(_), ..
            } => "VerificationError::RollbackWithPrimary",
            Self::Rollback { primary: None, .. } => "VerificationError::Rollback",
        })
    }
}

impl std::error::Error for VerificationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Native(error) => Some(error),
            Self::CatalogIdentity(error) | Self::CatalogPolicyExpansion(error) => Some(error),
            Self::MissingSessionUser
            | Self::CatalogRows { .. }
            | Self::CatalogCapacity
            | Self::EvaluationCapacity
            | Self::ConnectionState => None,
            Self::Rollback {
                primary: Some(primary),
                ..
            } => Some(primary),
            Self::Rollback {
                primary: None,
                source,
            } => Some(source),
        }
    }
}

impl VerificationError {
    /// Return the primary inspection failure retained alongside a rollback failure.
    /// Exposed first by [`std::error::Error::source`], keeping the rollback error separate.
    pub fn primary(&self) -> Option<&VerificationError> {
        match self {
            Self::Rollback {
                primary: Some(primary),
                ..
            } => Some(primary),
            _ => None,
        }
    }

    /// Return the native rollback failure retained by a rollback result.
    pub fn rollback_source(&self) -> Option<&SqlxFailure> {
        match self {
            Self::Rollback { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn unsupported_coverage_is_incomplete_only_when_required() {
        use crate::verification::policy::RequiredSurface;
        for (unsupported, required) in [
            (
                UnsupportedSurface::SecurityDefinerBody,
                RequiredSurface::SecurityDefinerBody,
            ),
            (
                UnsupportedSurface::RowLevelSecurity,
                RequiredSurface::RowLevelSecurity,
            ),
        ] {
            let status = |required: &[RequiredSurface]| {
                VerificationReport::new(
                    Vec::new(),
                    vec![SupportedSurface::RoleMembership],
                    vec![unsupported],
                    "session".to_owned(),
                    "current".to_owned(),
                    required,
                )
                .status()
            };
            assert_eq!(status(&[]), VerificationStatus::WithinDeclaredPolicy);
            assert_eq!(status(&[required]), VerificationStatus::Incomplete);
            let with_finding = VerificationReport::new(
                vec![Finding::new(
                    FindingKind::MissingPrivilege,
                    Some("app.items".to_owned()),
                    Some("app_role".to_owned()),
                    None,
                )],
                vec![SupportedSurface::RoleMembership],
                vec![unsupported],
                "session".to_owned(),
                "current".to_owned(),
                &[required],
            );
            assert_eq!(with_finding.status(), VerificationStatus::Violations);
        }
    }

    #[test]
    fn unsupported_server_version_is_always_explicitly_incomplete() {
        let report = VerificationReport::incomplete(
            vec![UnsupportedSurface::PostgresVersion],
            String::new(),
            String::new(),
        );
        assert_eq!(report.status(), VerificationStatus::Incomplete);
        assert_eq!(report.unsupported(), &[UnsupportedSurface::PostgresVersion]);
    }

    #[test]
    fn report_surfaces_are_canonical_and_unique() {
        let report = VerificationReport::new(
            Vec::new(),
            vec![
                SupportedSurface::Ownership,
                SupportedSurface::RoleMembership,
                SupportedSurface::Ownership,
            ],
            vec![
                UnsupportedSurface::Languages,
                UnsupportedSurface::SecurityDefinerBody,
                UnsupportedSurface::Languages,
            ],
            "session".to_owned(),
            "current".to_owned(),
            &[],
        );
        assert_eq!(
            report.supported(),
            [
                SupportedSurface::RoleMembership,
                SupportedSurface::Ownership,
            ]
        );
        assert_eq!(
            report.unsupported(),
            [
                UnsupportedSurface::SecurityDefinerBody,
                UnsupportedSurface::Languages,
            ]
        );

        let incomplete = VerificationReport::incomplete(
            vec![
                UnsupportedSurface::Languages,
                UnsupportedSurface::SecurityDefinerBody,
                UnsupportedSurface::Languages,
            ],
            "session".to_owned(),
            "current".to_owned(),
        );
        assert_eq!(
            incomplete.unsupported(),
            [
                UnsupportedSurface::SecurityDefinerBody,
                UnsupportedSurface::Languages,
            ]
        );
    }

    #[test]
    fn findings_make_the_report_a_violation() {
        let report = VerificationReport::new(
            vec![Finding::new(
                FindingKind::Privilege,
                Some("public.ledger".to_owned()),
                Some("public".to_owned()),
                Some(ObjectPrivilege::Select),
            )],
            Vec::new(),
            Vec::new(),
            "session".to_owned(),
            "current".to_owned(),
            &[],
        );
        assert_eq!(report.status(), VerificationStatus::Violations);
    }

    #[test]
    fn unobservable_parameter_preserves_findings_and_requires_incomplete_status() {
        let findings = vec![
            Finding::new(
                FindingKind::Privilege,
                Some("service.records".to_owned()),
                None::<String>,
                Some(ObjectPrivilege::Delete),
            ),
            Finding::new(
                FindingKind::ParameterUnobservable,
                Some("hidden_setting".to_owned()),
                Some("current".to_owned()),
                None,
            ),
        ];
        let report = VerificationReport::new(
            findings.clone(),
            Vec::new(),
            Vec::new(),
            "session".to_owned(),
            "current".to_owned(),
            &[],
        );
        assert_eq!(report.status(), VerificationStatus::Incomplete);
        assert_eq!(report.findings(), findings);
        assert_eq!(
            report.unsupported(),
            &[UnsupportedSurface::ParameterVisibility]
        );
    }

    #[test]
    fn unprotected_ledger_and_unknown_ownership_evidence_are_incomplete() {
        for surface in [
            UnsupportedSurface::UnprotectedMigrationLedger,
            UnsupportedSurface::OwnershipCatalog,
        ] {
            let report = VerificationReport::new(
                Vec::new(),
                Vec::new(),
                vec![surface],
                "session".to_owned(),
                "current".to_owned(),
                &[],
            );
            assert_eq!(report.status(), VerificationStatus::Incomplete);
        }
    }

    #[test]
    fn native_failures_are_redacted_but_remain_in_the_source_chain() {
        let error = VerificationError::Native(SqlxFailure::from(sqlx::Error::Protocol(
            "verification-secret-marker".into(),
        )));
        assert!(!format!("{error} {error:?}").contains("verification-secret-marker"));
        assert!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<SqlxFailure>())
                .is_some()
        );
    }

    #[test]
    fn catalog_identity_failures_retain_typed_policy_causes() {
        let error = VerificationError::CatalogIdentity(PolicyError::InvalidRoutineType);
        assert_eq!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<PolicyError>()),
            Some(&PolicyError::InvalidRoutineType)
        );
        assert_eq!(format!("{error:?}"), "VerificationError::CatalogIdentity");
    }

    #[test]
    fn rollback_retains_both_primary_and_rollback_failures() {
        let primary = VerificationError::Native(SqlxFailure::from(sqlx::Error::Protocol(
            "primary-secret".into(),
        )));
        let rollback = SqlxFailure::from(sqlx::Error::Protocol("rollback-secret".into()));
        let error = VerificationError::Rollback {
            primary: Some(Box::new(primary)),
            source: rollback,
        };
        assert!(matches!(
            error.primary(),
            Some(VerificationError::Native(_))
        ));
        assert!(error.rollback_source().is_some());
        assert!(error.source().is_some());
    }
}
