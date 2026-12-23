use super::super::catalog_rows::{OidCursor, PORTION};
use super::super::policy::*;
use super::super::report::VerificationError;
use super::evaluation::Evaluation;
use super::privileges::routine_signature_from_catalog;
use super::selection::CatalogSelection;
use super::{CatalogSnapshot, PgTransaction};
use std::collections::HashSet;
use std::ops::Deref;

mod catalog;

struct DeclaredPolicies<'a> {
    schemas: HashSet<&'a Identifier>,
    relations: HashSet<&'a QualifiedName>,
    sequences: HashSet<&'a QualifiedName>,
    types: HashSet<&'a QualifiedName>,
    routines: HashSet<&'a RoutineSignature>,
    public: PublicDeclarations<'a>,
}

impl<'a> DeclaredPolicies<'a> {
    fn new(policy: &'a AuthorityPolicy) -> Self {
        Self {
            schemas: policy.schemas.iter().map(|entry| &entry.schema).collect(),
            relations: policy
                .relations
                .iter()
                .map(|entry| &entry.relation)
                .collect(),
            sequences: policy
                .sequences
                .iter()
                .map(|entry| &entry.sequence)
                .collect(),
            types: policy.types.iter().map(|entry| &entry.type_name).collect(),
            routines: policy.routines.iter().map(|entry| &entry.routine).collect(),
            public: PublicDeclarations::new(policy),
        }
    }
}

#[derive(Debug)]
pub(super) struct CatalogAuthorityPolicy(AuthorityPolicy);

impl Deref for CatalogAuthorityPolicy {
    type Target = AuthorityPolicy;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

macro_rules! discovery {
    ($object:literal) => {
        concat!(
            "SELECT o.oid::bigint, n.nspname::text, ",
            $object,
            " AND (n.nspname = ANY($1::text[])
                   OR ($2 AND n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_'))
              AND o.oid > $3::bigint::oid ORDER BY o.oid LIMIT $4"
        )
    };
}

const SCHEMAS: &str = discovery!(
    "o.nspname::text FROM pg_catalog.pg_namespace o
     JOIN pg_catalog.pg_namespace n ON n.oid = o.oid WHERE true"
);
const RELATIONS: &str = discovery!(
    "o.relname::text FROM pg_catalog.pg_class o
     JOIN pg_catalog.pg_namespace n ON n.oid = o.relnamespace
     WHERE o.relkind IN ('r', 'p', 'v', 'm', 'f', 'S')"
);
const ROUTINES: &str = discovery!(
    "o.proname::text FROM pg_catalog.pg_proc o
     JOIN pg_catalog.pg_namespace n ON n.oid = o.pronamespace WHERE true"
);
const TYPES: &str = discovery!(
    "o.typname::text FROM pg_catalog.pg_type o
     JOIN pg_catalog.pg_namespace n ON n.oid = o.typnamespace WHERE true"
);

struct SchemaScope<'a> {
    named: Vec<&'a str>,
    every_user_schema: bool,
}

async fn discover(
    transaction: &mut PgTransaction<'_>,
    query: &'static str,
    scope: &SchemaScope<'_>,
) -> Result<Vec<(String, String)>, VerificationError> {
    let mut objects = Vec::new();
    let mut cursor = OidCursor::default();
    while let Some(after) = cursor.next() {
        let rows = sqlx::query_as::<_, (i64, String, String)>(query)
            .bind(&scope.named)
            .bind(scope.every_user_schema)
            .bind(after)
            .bind(PORTION as i64)
            .fetch_all(&mut **transaction)
            .await
            .map_err(|error| VerificationError::Native(error.into()))?;
        cursor.read(rows.iter().map(|row| row.0));
        objects.extend(rows.into_iter().map(|(_, schema, name)| (schema, name)));
    }
    Ok(objects)
}

pub(super) async fn select(
    transaction: &mut PgTransaction<'_>,
    policy: &AuthorityPolicy,
    selected: &mut CatalogSelection,
) -> Result<(), VerificationError> {
    let scope = match &policy.discovery {
        DiscoveryScope::Declared => return Ok(()),
        DiscoveryScope::Schemas(names) => SchemaScope {
            named: names.iter().map(|name| name.as_str()).collect(),
            every_user_schema: false,
        },
        DiscoveryScope::UserSchemas => SchemaScope {
            named: Vec::new(),
            every_user_schema: true,
        },
    };
    selected.schemas.extend(
        discover(transaction, SCHEMAS, &scope)
            .await?
            .into_iter()
            .map(|(_, name)| name),
    );
    for (query, objects) in [
        (RELATIONS, &mut selected.relations),
        (ROUTINES, &mut selected.routines),
        (TYPES, &mut selected.types),
    ] {
        objects.extend(discover(transaction, query, &scope).await?);
    }
    selected.schemas.sort();
    selected.schemas.dedup();
    selected.relations.sort();
    selected.relations.dedup();
    selected.routines.sort();
    selected.routines.dedup();
    selected.types.sort();
    selected.types.dedup();
    Ok(())
}

fn add_public(
    policy: &mut AuthorityPolicyBuilder,
    declared: &DeclaredPolicies<'_>,
    object: PublicObject,
    defaults: &ObjectDefaults,
) {
    if !declared.public.defaults_apply(&object) {
        return;
    }
    policy.public_grants.extend(
        defaults
            .public_privileges
            .iter()
            .map(|privilege| PublicGrant {
                object: object.clone(),
                privilege: *privilege,
            }),
    );
}

pub(super) async fn expand(
    evaluation: &mut Evaluation,
    snapshot: &CatalogSnapshot,
    original: &AuthorityPolicy,
) -> Result<CatalogAuthorityPolicy, VerificationError> {
    let declared = DeclaredPolicies::new(original);
    let mut policy = original.to_builder();
    let defaults = &original.defaults;
    let mut catalog_schemas = HashSet::with_capacity(snapshot.schemas.len());
    for schema in &snapshot.schemas {
        evaluation.checkpoint(&[]).await?;
        if !original.discovery.includes(&schema.name) {
            continue;
        }
        let name =
            Identifier::new(schema.name.clone()).map_err(VerificationError::CatalogIdentity)?;
        if !catalog_schemas.insert(name.clone()) {
            return Err(VerificationError::CatalogPolicyExpansion(
                PolicyError::DuplicateAuthorityObject,
            ));
        }
        if !declared.schemas.contains(&name) {
            policy.schemas.push(SchemaPolicy {
                schema: name.clone(),
                privileges: defaults.schemas.privileges.clone(),
                allow_owner: defaults.schemas.allow_owner,
            });
        }
        add_public(
            &mut policy,
            &declared,
            PublicObject::Schema(name),
            &defaults.schemas,
        );
    }
    catalog::reconcile_relations(evaluation, snapshot, original, &declared, &mut policy).await?;
    let mut catalog_types = HashSet::with_capacity(snapshot.types.len());
    for object in &snapshot.types {
        evaluation.checkpoint(&[]).await?;
        if !original.discovery.includes(&object.schema) {
            continue;
        }
        let name = QualifiedName::new(object.schema.clone(), object.name.clone())
            .map_err(VerificationError::CatalogIdentity)?;
        if !catalog_types.insert(name.clone()) {
            return Err(VerificationError::CatalogPolicyExpansion(
                PolicyError::DuplicateAuthorityObject,
            ));
        }
        if !declared.types.contains(&name) {
            policy.types.push(TypePolicy {
                type_name: name.clone(),
                privileges: defaults.types.privileges.clone(),
                allow_owner: defaults.types.allow_owner,
            });
        }
        add_public(
            &mut policy,
            &declared,
            PublicObject::Type(name),
            &defaults.types,
        );
    }
    expand_routines(evaluation, snapshot, original, &declared, &mut policy).await?;
    Ok(CatalogAuthorityPolicy(policy.finish_catalog_expansion()))
}

async fn expand_routines(
    evaluation: &mut Evaluation,
    snapshot: &CatalogSnapshot,
    original: &AuthorityPolicy,
    declared: &DeclaredPolicies<'_>,
    policy: &mut AuthorityPolicyBuilder,
) -> Result<(), VerificationError> {
    let defaults = &original.defaults;
    let mut catalog_routines = HashSet::with_capacity(snapshot.routines.len());
    for object in &snapshot.routines {
        evaluation
            .checkpoint_many(1usize.saturating_add(object.argument_types.len()), &[])
            .await?;
        if !original.discovery.includes(&object.schema) {
            continue;
        }
        let name = routine_signature_from_catalog(object, &snapshot.type_names)
            .map_err(VerificationError::CatalogIdentity)?;
        let defaults = if object.security_definer {
            &defaults.definer_routines
        } else {
            &defaults.invoker_routines
        };
        let add_routine = !declared.routines.contains(&name);
        let public_object = PublicObject::Routine(name.clone());
        let public_copies = if declared.public.defaults_apply(&public_object) {
            defaults.public_privileges.len()
        } else {
            0
        };
        let copies = 1usize
            .saturating_add(usize::from(add_routine))
            .saturating_add(public_copies);
        evaluation.charge_expansion_bytes(routine_signature_bytes(&name).saturating_mul(copies))?;
        if !catalog_routines.insert(name.clone()) {
            return Err(VerificationError::CatalogPolicyExpansion(
                PolicyError::DuplicateAuthorityObject,
            ));
        }
        if add_routine {
            policy.routines.push(RoutinePolicy {
                routine: name,
                privileges: defaults.privileges.clone(),
                allow_owner: defaults.allow_owner,
                allow_security_definer: true,
            });
        }
        add_public(policy, declared, public_object, defaults);
    }
    Ok(())
}

fn routine_signature_bytes(signature: &RoutineSignature) -> usize {
    let arguments_bytes = signature.arguments().iter().fold(0usize, |total, arg| {
        total
            .saturating_add(std::mem::size_of::<RoutineType>())
            .saturating_add(arg.schema().len())
            .saturating_add(arg.name().len())
    });
    std::mem::size_of::<RoutineSignature>()
        .saturating_add(signature.schema().len())
        .saturating_add(signature.name().len())
        .saturating_add(signature.as_str().len())
        .saturating_add(arguments_bytes)
}

#[cfg(test)]
mod tests {
    use super::super::requests::{inspect_relations, inspect_types};
    use super::super::required::tests::snapshot;
    use super::super::{AclEntry, ColumnObject, RoleGraph, RoutineObject, TypeObject};
    use super::*;
    use crate::verification::report::FindingKind;
    use crate::verification::{
        DeclarationPurpose, ExactRoleManifest, PublicDelivery, RelationGrantGroup,
    };

    fn required_findings(
        snapshot: &CatalogSnapshot,
        policy: &AuthorityPolicy,
    ) -> Vec<crate::verification::Finding> {
        let expanded = crate::verification::authority::evaluation::tests::run(expand(
            &mut crate::verification::authority::evaluation::Evaluation::new(),
            snapshot,
            policy,
        ))
        .unwrap();
        let parameters = super::super::index_parameters(&snapshot.parameters);
        let mut findings = Vec::new();
        let index = super::super::index::CatalogIndex::new(snapshot);
        crate::verification::authority::evaluation::tests::run(super::super::required::inspect(
            &mut crate::verification::authority::evaluation::Evaluation::new(),
            snapshot,
            &index,
            &parameters,
            &expanded,
            &mut findings,
        ))
        .unwrap();
        findings
    }

    #[test]
    fn catalog_dependent_requirements_remain_report_findings_after_expansion() {
        let mut snapshot = snapshot();
        snapshot.relations[0].columns.push(ColumnObject {
            name: "present".to_owned(),
            acl: Vec::new(),
        });

        let relation = QualifiedName::new("service", "records").unwrap();
        let column =
            |name: &str| PublicObject::Column(relation.clone(), Identifier::new(name).unwrap());
        let mut owner_draft = AuthorityPolicyBuilder::new(DiscoveryScope::UserSchemas);
        owner_draft.defaults.columns.allow_owner = true;
        owner_draft.required_privileges.push(RequiredPrivilege {
            object: column("present"),
            privilege: ObjectPrivilege::Select,
        });
        let owner_findings = required_findings(&snapshot, &owner_draft.build().unwrap());
        assert_eq!(owner_findings.len(), 1);
        assert_eq!(owner_findings[0].kind, FindingKind::MissingPrivilege);

        let mut missing_draft = AuthorityPolicyBuilder::new(DiscoveryScope::UserSchemas);
        missing_draft.defaults.columns.privileges =
            vec![AllowedPrivilege::privilege(ObjectPrivilege::Select)];
        missing_draft.required_privileges.push(RequiredPrivilege {
            object: column("missing"),
            privilege: ObjectPrivilege::Select,
        });
        let missing_findings = required_findings(&snapshot, &missing_draft.build().unwrap());
        assert_eq!(missing_findings.len(), 1);
        assert_eq!(missing_findings[0].kind, FindingKind::MissingPrivilege);

        snapshot.routines.push(RoutineObject {
            schema: "service".to_owned(),
            name: "perform".to_owned(),
            owner: 3,
            security_definer: true,
            argument_types: Vec::new(),
            acl: Vec::new(),
        });
        let routine =
            RoutineSignature::new("service", "perform", std::iter::empty::<RoutineType>()).unwrap();
        let mut routine_draft = AuthorityPolicyBuilder::new(DiscoveryScope::UserSchemas);
        routine_draft.defaults.invoker_routines.privileges =
            vec![AllowedPrivilege::privilege(ObjectPrivilege::Execute)];
        routine_draft.required_privileges.push(RequiredPrivilege {
            object: PublicObject::Routine(routine),
            privilege: ObjectPrivilege::Execute,
        });
        let routine_findings = required_findings(&snapshot, &routine_draft.build().unwrap());
        assert_eq!(routine_findings.len(), 1);
        assert_eq!(routine_findings[0].kind, FindingKind::MissingPrivilege);
    }

    #[test]
    fn malformed_catalog_identity_retains_its_typed_cause() {
        let mut snapshot = snapshot();
        snapshot.routines.push(RoutineObject {
            schema: "service".to_owned(),
            name: "perform".to_owned(),
            owner: 3,
            security_definer: false,
            argument_types: vec![i64::MAX],
            acl: Vec::new(),
        });
        let policy = AuthorityPolicyBuilder::new(DiscoveryScope::UserSchemas)
            .build()
            .unwrap();
        let error = crate::verification::authority::evaluation::tests::run(expand(
            &mut crate::verification::authority::evaluation::Evaluation::new(),
            &snapshot,
            &policy,
        ))
        .unwrap_err();
        assert!(matches!(
            error,
            VerificationError::CatalogIdentity(PolicyError::InvalidRoutineType)
        ));
    }

    #[test]
    fn catalog_expansion_rejects_one_pg_class_identity_with_two_kinds() {
        let mut snapshot = snapshot();
        let mut conflicting = snapshot.relations[0].clone();
        conflicting.kind = "S".to_owned();
        conflicting.columns.clear();
        snapshot.relations.push(conflicting);
        let policy = AuthorityPolicyBuilder::new(DiscoveryScope::UserSchemas)
            .build()
            .unwrap();
        let error = crate::verification::authority::evaluation::tests::run(expand(
            &mut crate::verification::authority::evaluation::Evaluation::new(),
            &snapshot,
            &policy,
        ))
        .unwrap_err();
        assert!(matches!(
            error,
            VerificationError::CatalogPolicyExpansion(PolicyError::ConflictingRelationKind)
        ));
    }

    #[test]
    fn discovered_undeclared_grant_is_rejected_and_default_or_exact_allowance_is_applied() {
        let mut snapshot = snapshot();
        snapshot.relations[0].acl.push(AclEntry {
            grantee: 1,
            privilege: ObjectPrivilege::Select,
            grant_option: false,
        });
        let graph = RoleGraph::new(
            &snapshot.roles,
            &snapshot.memberships,
            snapshot.root,
            snapshot.database.owner,
        );
        let mut policy = AuthorityPolicy {
            discovery: DiscoveryScope::UserSchemas,
            ..AuthorityPolicy::default()
        };
        let check = |policy: &AuthorityPolicy| {
            let expanded = crate::verification::authority::evaluation::tests::run(expand(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                policy,
            ))
            .unwrap();
            let mut findings = Vec::new();
            crate::verification::authority::evaluation::tests::run(inspect_relations(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                &graph,
                &expanded,
                &mut findings,
            ))
            .unwrap();
            findings
        };
        let rejected = check(&policy);
        assert!(
            rejected
                .iter()
                .any(|finding| finding.kind == FindingKind::Privilege
                    && finding.privilege == Some(ObjectPrivilege::Select))
        );
        policy
            .defaults
            .relations
            .privileges
            .push(AllowedPrivilege::privilege(ObjectPrivilege::Select));
        assert!(check(&policy).is_empty());
        policy.relations.push(RelationPolicy {
            relation: QualifiedName::new("service", "records").unwrap(),
            privileges: Vec::new(),
            columns: Vec::new(),
            allow_owner: false,
            allow_row_type_public_usage: false,
        });
        assert!(
            !check(&policy).is_empty(),
            "exact empty policy must override permissive scope default"
        );
    }

    #[test]
    fn exact_empty_public_override_rejects_grants_allowed_by_discovery_default() {
        let mut snapshot = snapshot();
        snapshot.relations[0].acl.push(AclEntry {
            grantee: 0,
            privilege: ObjectPrivilege::Select,
            grant_option: false,
        });
        let graph = RoleGraph::new(
            &snapshot.roles,
            &snapshot.memberships,
            snapshot.root,
            snapshot.database.owner,
        );
        let mut policy = AuthorityPolicy {
            discovery: DiscoveryScope::UserSchemas,
            ..AuthorityPolicy::default()
        };
        policy
            .defaults
            .relations
            .public_privileges
            .push(AllowedPrivilege::privilege(ObjectPrivilege::Select));
        let mut findings = Vec::new();
        crate::verification::authority::evaluation::tests::run(inspect_relations(
            &mut crate::verification::authority::evaluation::Evaluation::new(),
            &snapshot,
            &graph,
            &crate::verification::authority::evaluation::tests::run(expand(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                &policy,
            ))
            .unwrap(),
            &mut findings,
        ))
        .unwrap();
        assert!(findings.is_empty());
        policy.public_overrides.push(PublicAllowance {
            object: PublicObject::Relation(QualifiedName::new("service", "records").unwrap()),
            privileges: Vec::new(),
        });
        crate::verification::authority::evaluation::tests::run(inspect_relations(
            &mut crate::verification::authority::evaluation::Evaluation::new(),
            &snapshot,
            &graph,
            &crate::verification::authority::evaluation::tests::run(expand(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                &policy,
            ))
            .unwrap(),
            &mut findings,
        ))
        .unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].subject.as_deref(), Some("public"));
    }

    #[test]
    fn compiled_manifest_public_delivery_controls_expanded_verifier_findings() {
        let mut snapshot = snapshot();
        snapshot.relations[0].acl.push(AclEntry {
            grantee: 0,
            privilege: ObjectPrivilege::Select,
            grant_option: false,
        });
        let graph = RoleGraph::new(
            &snapshot.roles,
            &snapshot.memberships,
            snapshot.root,
            snapshot.database.owner,
        );
        let check = |delivery| {
            let mut manifest = ExactRoleManifest::new(
                Identifier::new("service").unwrap(),
                DiscoveryScope::UserSchemas,
            )
            .unwrap();
            let mut defaults = DiscoveryDefaults::default();
            defaults.relations.public_privileges =
                vec![AllowedPrivilege::privilege(ObjectPrivilege::Select)];
            manifest.set_discovery_defaults(defaults).unwrap();
            manifest
                .add_relations(
                    RelationGrantGroup::new(
                        [QualifiedName::new("service", "records").unwrap()],
                        [ObjectPrivilege::Select],
                        DeclarationPurpose::AllowedOnly,
                    )
                    .unwrap()
                    .public_delivery(delivery)
                    .row_type_public_usage(crate::verification::AuthorityAllowance::Allow),
                )
                .unwrap();
            let compiled = manifest.compile().unwrap();
            let expanded = crate::verification::authority::evaluation::tests::run(expand(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                compiled.authority_policy(),
            ))
            .unwrap();
            let mut findings = Vec::new();
            crate::verification::authority::evaluation::tests::run(inspect_relations(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                &graph,
                &expanded,
                &mut findings,
            ))
            .unwrap();
            findings
        };

        let denied = check(PublicDelivery::Deny);
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0].subject.as_deref(), Some("public"));
        assert!(check(PublicDelivery::AllowDeclared).is_empty());
    }

    #[test]
    fn compiled_manifest_row_type_choice_overrides_type_public_defaults() {
        let mut snapshot = snapshot();
        snapshot.types.push(TypeObject {
            schema: "service".to_owned(),
            name: "records".to_owned(),
            owner: 3,
            relation_oid: 20,
            acl: std::sync::Arc::from([AclEntry {
                grantee: 0,
                privilege: ObjectPrivilege::Usage,
                grant_option: false,
            }]),
        });
        let graph = RoleGraph::new(
            &snapshot.roles,
            &snapshot.memberships,
            snapshot.root,
            snapshot.database.owner,
        );
        let check = |allow_row_type_public_usage| {
            let mut manifest = ExactRoleManifest::new(
                Identifier::new("service").unwrap(),
                DiscoveryScope::UserSchemas,
            )
            .unwrap();
            let mut defaults = DiscoveryDefaults::default();
            defaults.types.public_privileges =
                vec![AllowedPrivilege::privilege(ObjectPrivilege::Usage)];
            manifest.set_discovery_defaults(defaults).unwrap();
            manifest
                .add_relations(
                    RelationGrantGroup::new(
                        [QualifiedName::new("service", "records").unwrap()],
                        [],
                        DeclarationPurpose::AllowedOnly,
                    )
                    .unwrap()
                    .row_type_public_usage(if allow_row_type_public_usage {
                        crate::verification::AuthorityAllowance::Allow
                    } else {
                        crate::verification::AuthorityAllowance::Deny
                    }),
                )
                .unwrap();
            let compiled = manifest.compile().unwrap();
            let expanded = crate::verification::authority::evaluation::tests::run(expand(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                compiled.authority_policy(),
            ))
            .unwrap();
            let mut findings = Vec::new();
            crate::verification::authority::evaluation::tests::run(inspect_types(
                &mut crate::verification::authority::evaluation::Evaluation::new(),
                &snapshot,
                &graph,
                &expanded,
                &mut findings,
            ))
            .unwrap();
            findings
        };

        let denied = check(false);
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0].subject.as_deref(), Some("public"));
        assert!(check(true).is_empty());
    }
}

#[cfg(test)]
mod scale_tests;

#[cfg(test)]
mod drift_tests;
