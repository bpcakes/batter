use crate::verification::authority::MigrationCoverage;

use super::*;
use crate::verification::authority::{AclEntry, Membership, TypeObject, evaluate_snapshot};
use crate::verification::{
    AllowedPrivilege, AuthorityPolicy, AuthorityPolicyBuilder, DiscoveryScope, FindingKind,
    ObjectPrivilege, QualifiedName, RelationPolicy,
};
use batter_core::operation::{Interruption, OperationError};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Waker};
use std::time::Duration;

mod parameter_paths;

pub(crate) fn run<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
            return result;
        }
    }
}

fn large_snapshot() -> (
    crate::verification::authority::CatalogSnapshot,
    AuthorityPolicy,
) {
    let mut snapshot = crate::verification::authority::required::tests::snapshot();
    snapshot.relations.clear();
    for oid in 10_000..12_048 {
        let mut role = snapshot.roles[0].clone();
        role.oid = oid;
        role.name = format!("role_{oid}");
        snapshot.roles.push(role);
        snapshot.memberships.push(Membership {
            role: oid,
            member: 1,
            admin: false,
            inherit: true,
            set: false,
        });
    }
    for ordinal in 0..4096 {
        snapshot.types.push(TypeObject {
            schema: "service".into(),
            name: format!("kind_{ordinal}"),
            owner: 99,
            relation_oid: 0,
            acl: vec![AclEntry {
                grantee: 1,
                privilege: ObjectPrivilege::Usage,
                grant_option: false,
            }]
            .into(),
        });
    }
    let mut policy = AuthorityPolicy {
        discovery: DiscoveryScope::UserSchemas,
        ..AuthorityPolicy::default()
    };
    policy
        .defaults
        .types
        .privileges
        .push(AllowedPrivilege::privilege(ObjectPrivilege::Usage));
    (snapshot, policy)
}

#[tokio::test]
async fn loaded_evaluation_yields_and_cancellation_wins_before_a_report() {
    let (snapshot, policy) = large_snapshot();
    let owner = batter_core::operation::OperationOwner::new(Duration::from_secs(30)).unwrap();
    let context = owner.context().clone();
    let operation = context.run("test.evaluation", |_| {
        evaluate_snapshot(snapshot, &policy, Vec::new(), MigrationCoverage::Excluded)
    });
    tokio::pin!(operation);
    assert!(futures_util::poll!(&mut operation).is_pending());
    owner.cancel();
    assert!(matches!(
        operation.await,
        Err(OperationError::Interrupted(Interruption::Cancelled))
    ));
}

#[tokio::test(start_paused = true)]
async fn loaded_evaluation_observes_deadline_after_its_first_poll() {
    let (snapshot, policy) = large_snapshot();
    let context = batter_core::operation::OperationOwner::new(Duration::from_secs(1))
        .unwrap()
        .into_context();
    let operation = context.run("test.evaluation", |_| {
        evaluate_snapshot(snapshot, &policy, Vec::new(), MigrationCoverage::Excluded)
    });
    tokio::pin!(operation);
    assert!(futures_util::poll!(&mut operation).is_pending());
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(
        operation.await,
        Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
    ));
}

#[test]
fn many_roles_and_objects_finish_and_retain_a_late_grant_option() {
    let (mut snapshot, policy) = large_snapshot();
    let last = snapshot.types.last_mut().unwrap();
    last.acl = vec![AclEntry {
        grantee: 12_047,
        privilege: ObjectPrivilege::Usage,
        grant_option: true,
    }]
    .into();
    let report = run(evaluate_snapshot(
        snapshot,
        &policy,
        Vec::new(),
        MigrationCoverage::Excluded,
    ))
    .unwrap();
    assert_eq!(report.findings().len(), 1);
    let finding = &report.findings()[0];
    assert_eq!(finding.kind, FindingKind::GrantOption);
    assert_eq!(finding.object.as_deref(), Some("\"service\".\"kind_4095\""));
    assert_eq!(finding.subject.as_deref(), Some("role_12047"));
}

#[test]
fn near_capacity_parameter_inventory_indexes_missing_checks_linearly() {
    use crate::verification::authority::ParameterObject;
    use crate::verification::authority::database::ParameterCatalog;
    use crate::verification::authority::parameter_index::ParameterWork;
    use crate::verification::{ParameterName, ParameterPolicy, PublicObject, RequiredPrivilege};

    const POLICY_PARAMETER_COUNT: usize = 9_998;
    let mut snapshot = crate::verification::authority::required::tests::snapshot();
    snapshot.relations.clear();
    let mut policy = AuthorityPolicyBuilder::default();
    let mut captured_parameters = Vec::with_capacity(POLICY_PARAMETER_COUNT - 1);
    for ordinal in 0..POLICY_PARAMETER_COUNT {
        let name = if ordinal == 1 {
            "extension.placeholder".to_owned()
        } else {
            format!("parameter_{ordinal}")
        };
        let mut privileges = Vec::new();
        if ordinal == 1 {
            privileges.push(AllowedPrivilege::privilege(ObjectPrivilege::Set));
        }
        policy.parameters.push(ParameterPolicy {
            parameter: ParameterName::new(name.clone()).unwrap(),
            privileges,
        });
        if ordinal + 1 < POLICY_PARAMETER_COUNT {
            captured_parameters.push(ParameterObject {
                name,
                observable: ordinal != 0,
                context: (ordinal > 1).then(|| "sighup".to_owned()),
                exists: true,
                custom: ordinal == 1,
                acl: if ordinal + 2 == POLICY_PARAMETER_COUNT {
                    vec![AclEntry {
                        grantee: 1,
                        privilege: ObjectPrivilege::Set,
                        grant_option: true,
                    }]
                } else {
                    Vec::new()
                },
                has_any_grant: ordinal + 2 == POLICY_PARAMETER_COUNT,
            });
        }
    }
    let operations = Arc::new(AtomicUsize::new(0));
    snapshot.parameters = ParameterCatalog::try_from_objects(captured_parameters)
        .unwrap()
        .with_work(ParameterWork::counted(Arc::clone(&operations)));
    policy.required_privileges.push(RequiredPrivilege {
        object: PublicObject::Parameter(policy.parameters[1].parameter.clone()),
        privilege: ObjectPrivilege::Set,
    });
    let policy = policy.build().unwrap();

    let captured_count = snapshot.parameters.len();
    let report = run(evaluate_snapshot(
        snapshot,
        &policy,
        Vec::new(),
        MigrationCoverage::Excluded,
    ))
    .unwrap();

    assert_eq!(
        operations.load(Ordering::Relaxed),
        2 * captured_count + policy.parameters.len() + 1
    );
    let findings = report.findings();
    assert_eq!(findings.len(), 5);
    for kind in [FindingKind::ProtectedParameter, FindingKind::GrantOption] {
        assert!(findings.iter().any(|finding| {
            finding.kind == kind
                && finding.object.as_deref() == Some("parameter_9996")
                && finding.subject.as_deref() == Some("login")
                && finding.privilege == Some(ObjectPrivilege::Set)
        }));
    }
    assert!(findings.iter().any(|finding| {
        finding.kind == FindingKind::ParameterUnobservable
            && finding.object.as_deref() == Some("parameter_0")
    }));
    assert!(findings.iter().any(|finding| {
        finding.kind == FindingKind::ParameterUnobservable
            && finding.object.as_deref() == Some("extension.placeholder")
    }));
    assert!(findings.iter().any(|finding| {
        finding.kind == FindingKind::MissingObject
            && finding.object.as_deref() == Some("parameter_9997")
    }));
}

#[test]
fn expansion_memory_is_reported_at_half_and_refused_past_its_limit() {
    const MIB: usize = 1024 * 1024;
    let mut evaluation = Evaluation::new();
    evaluation.charge_expansion_bytes(128 * MIB - 1).unwrap();
    assert_eq!(evaluation.expansion_capacity(), None);
    evaluation.charge_expansion_bytes(1).unwrap();
    let reported = evaluation.expansion_capacity().unwrap();
    assert_eq!((reported.used, reported.limit), (128 * MIB, 256 * MIB));
    evaluation.charge_expansion_bytes(128 * MIB).unwrap();
    assert!(matches!(
        evaluation.charge_expansion_bytes(1),
        Err(VerificationError::EvaluationCapacity)
    ));
}

#[tokio::test]
async fn evaluation_capacity_rejects_excess_findings_and_report_bytes() {
    let mut evaluation = Evaluation::new();
    let finding = Finding::new(
        FindingKind::MissingObject,
        Some("x".repeat(MAX_FINDING_BYTES)),
        None::<String>,
        None,
    );
    assert!(matches!(
        evaluation.checkpoint(&[finding]).await,
        Err(VerificationError::EvaluationCapacity)
    ));

    let mut evaluation = Evaluation::new();
    let mut cumulative = vec![
        Finding::new(
            FindingKind::MissingObject,
            None::<String>,
            None::<String>,
            None,
        );
        MAX_FINDINGS
    ];
    evaluation
        .checkpoint_many(10_000, &cumulative)
        .await
        .unwrap();
    cumulative.push(Finding::new(
        FindingKind::MissingObject,
        None::<String>,
        None::<String>,
        None,
    ));
    assert!(matches!(
        evaluation.checkpoint_many(10_000, &cumulative).await,
        Err(VerificationError::EvaluationCapacity)
    ));
}

#[test]
fn findings_preserve_distinct_dotted_and_quoted_catalog_identities() {
    let mut snapshot = crate::verification::authority::required::tests::snapshot();
    snapshot.relations.clear();
    for (schema, name) in [("a.b", "c"), ("a", "b.c"), ("a\"b", "c")] {
        snapshot.types.push(TypeObject {
            schema: schema.into(),
            name: name.into(),
            owner: 99,
            relation_oid: 0,
            acl: vec![AclEntry {
                grantee: 1,
                privilege: ObjectPrivilege::Usage,
                grant_option: false,
            }]
            .into(),
        });
    }
    let policy = AuthorityPolicy {
        discovery: DiscoveryScope::UserSchemas,
        ..AuthorityPolicy::default()
    };
    let report = run(evaluate_snapshot(
        snapshot,
        &policy,
        Vec::new(),
        MigrationCoverage::Excluded,
    ))
    .unwrap();
    let names: std::collections::HashSet<_> = report
        .findings()
        .iter()
        .map(|finding| finding.object.as_deref().unwrap())
        .collect();
    assert_eq!(
        names,
        std::collections::HashSet::from(["\"a.b\".\"c\"", "\"a\".\"b.c\"", "\"a\"\"b\".\"c\""])
    );
}

#[test]
fn relation_ownership_is_reported_once_without_column_amplification() {
    use crate::verification::authority::{ColumnObject, RelationObject};

    let mut snapshot = crate::verification::authority::required::tests::snapshot();
    snapshot.relations = (0..1_000)
        .map(|ordinal| RelationObject {
            oid: 10_000 + ordinal,
            schema: "service".to_owned(),
            name: format!("records_{ordinal}"),
            kind: "r".to_owned(),
            owner: 1,
            acl: Vec::new(),
            columns: (0..10)
                .map(|column| ColumnObject {
                    name: format!("value_{column}"),
                    acl: Vec::new(),
                })
                .collect(),
        })
        .collect();
    snapshot.types = snapshot
        .relations
        .iter()
        .map(|relation| TypeObject {
            schema: relation.schema.clone(),
            name: relation.name.clone(),
            owner: relation.owner,
            relation_oid: relation.oid,
            acl: Vec::new().into(),
        })
        .collect();
    let policy = AuthorityPolicy {
        discovery: DiscoveryScope::UserSchemas,
        ..AuthorityPolicy::default()
    };

    let report = run(evaluate_snapshot(
        snapshot,
        &policy,
        Vec::new(),
        MigrationCoverage::Excluded,
    ))
    .unwrap();
    assert_eq!(
        report
            .findings()
            .iter()
            .filter(|finding| finding.kind == FindingKind::Ownership)
            .count(),
        1_000
    );
    assert!(!report.findings().iter().any(|finding| {
        finding.kind == FindingKind::Ownership
            && finding
                .object
                .as_deref()
                .is_some_and(|object| object.matches('.').count() == 2)
    }));
}

#[test]
fn allowed_relation_owner_may_hold_an_explicit_column_grant() {
    use crate::verification::authority::{ColumnObject, RelationObject};

    let mut snapshot = crate::verification::authority::required::tests::snapshot();
    snapshot.relations = vec![RelationObject {
        oid: 20,
        schema: "service".to_owned(),
        name: "records".to_owned(),
        kind: "r".to_owned(),
        owner: 1,
        acl: Vec::new(),
        columns: vec![ColumnObject {
            name: "status".to_owned(),
            acl: vec![AclEntry {
                grantee: 1,
                privilege: ObjectPrivilege::Update,
                grant_option: true,
            }],
        }],
    }];
    let policy = AuthorityPolicy {
        relations: vec![RelationPolicy {
            relation: QualifiedName::new("service", "records").unwrap(),
            privileges: Vec::new(),
            columns: Vec::new(),
            allow_owner: true,
            allow_row_type_public_usage: false,
        }],
        ..AuthorityPolicy::default()
    };

    let report = run(evaluate_snapshot(
        snapshot,
        &policy,
        Vec::new(),
        MigrationCoverage::Excluded,
    ))
    .unwrap();
    assert!(!report.findings().iter().any(|finding| {
        finding.object.as_deref() == Some("\"service\".\"records\".\"status\"")
    }));
}

#[tokio::test]
async fn more_than_a_million_evaluation_steps_complete_and_stay_interruptible() {
    use crate::verification::authority::ParameterObject;
    use crate::verification::authority::database::ParameterCatalog;
    use crate::verification::{ParameterName, ParameterPolicy};
    let (mut snapshot, mut policy) = large_snapshot();
    snapshot.types.clear();
    for edge in &mut snapshot.memberships {
        edge.set = true;
    }
    let mut captured_parameters = Vec::with_capacity(600);
    for ordinal in 0..600 {
        let name = format!("service.parameter_{ordinal}");
        captured_parameters.push(ParameterObject {
            name: name.clone(),
            observable: true,
            context: Some("user".into()),
            exists: true,
            custom: false,
            acl: Vec::new(),
            has_any_grant: false,
        });
        policy.parameters.push(ParameterPolicy {
            parameter: ParameterName::new(name).unwrap(),
            privileges: vec![AllowedPrivilege::privilege(ObjectPrivilege::Set)],
        });
    }
    snapshot.parameters = ParameterCatalog::try_from_objects(captured_parameters).unwrap();
    policy.validate().unwrap();
    let mut evaluation = Evaluation::new();
    let _report = crate::verification::authority::evaluate_snapshot_with(
        snapshot.clone(),
        &policy,
        Vec::new(),
        MigrationCoverage::Excluded,
        &mut evaluation,
    )
    .await
    .unwrap();
    assert!(evaluation.visits > 1_000_000, "{}", evaluation.visits);

    tokio::time::pause();
    let context = batter_core::operation::OperationOwner::new(Duration::from_secs(1))
        .unwrap()
        .into_context();
    let operation = context.run("test.million_steps", |_| {
        evaluate_snapshot(snapshot, &policy, Vec::new(), MigrationCoverage::Excluded)
    });
    tokio::pin!(operation);
    assert!(futures_util::poll!(&mut operation).is_pending());
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(
        operation.await,
        Err(OperationError::Interrupted(Interruption::DeadlineExceeded))
    ));
}

#[test]
fn policy_limits_bound_nested_input_and_repeated_default_expansion() {
    let mut repeated_defaults = AuthorityPolicyBuilder::default();
    repeated_defaults.defaults.types.privileges =
        vec![AllowedPrivilege::privilege(ObjectPrivilege::Usage); 33];
    assert!(matches!(
        repeated_defaults.build(),
        Err(crate::verification::PolicyError::AuthorityCapacity)
    ));
    let mut repeated_roles = AuthorityPolicyBuilder::default();
    repeated_roles.roles.allowed_admin_roles =
        vec![crate::verification::Identifier::new("role").unwrap(); 200_001];
    assert_eq!(
        repeated_roles.build(),
        Err(crate::verification::PolicyError::AuthorityInputs {
            limit: 200_000,
            count: 200_001,
        })
    );
}
