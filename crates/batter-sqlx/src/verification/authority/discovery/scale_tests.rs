use crate::verification::authority::MigrationCoverage;

use super::super::required::tests::snapshot;
use super::super::{AclEntry, RoutineObject, TypeName, TypeObject};
use super::*;
use crate::verification::report::{
    FindingKind, VerificationError, VerificationReport, VerificationStatus,
};

fn report(snapshot: &CatalogSnapshot, policy: &AuthorityPolicy) -> VerificationReport {
    crate::verification::authority::evaluation::tests::run(super::super::evaluate_snapshot(
        snapshot.clone(),
        policy,
        Vec::new(),
        MigrationCoverage::Excluded,
    ))
    .unwrap()
}

#[test]
fn thousands_of_discovered_public_defaults_keep_complete_verdict_and_detect_one_excess() {
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut snapshot = snapshot();
        snapshot.relations.clear();
        for ordinal in 0..4096 {
            snapshot.types.push(TypeObject {
                schema: "service".to_owned(),
                name: format!("kind_{ordinal}"),
                owner: 99,
                relation_oid: 0,
                acl: vec![AclEntry {
                    grantee: 0,
                    privilege: ObjectPrivilege::Usage,
                    grant_option: false,
                }]
                .into(),
            });
            snapshot.routines.push(RoutineObject {
                schema: "service".to_owned(),
                name: format!("read_{ordinal}"),
                owner: 99,
                security_definer: false,

                argument_types: Vec::new(),
                acl: vec![AclEntry {
                    grantee: 0,
                    privilege: ObjectPrivilege::Execute,
                    grant_option: false,
                }],
            });
        }
        let mut policy = AuthorityPolicy {
            discovery: DiscoveryScope::UserSchemas,
            ..AuthorityPolicy::default()
        };
        policy.defaults.types.public_privileges =
            vec![AllowedPrivilege::privilege(ObjectPrivilege::Usage)];
        policy.defaults.invoker_routines.public_privileges =
            vec![AllowedPrivilege::privilege(ObjectPrivilege::Execute)];
        let clean = report(&snapshot, &policy);
        assert_eq!(clean.status(), VerificationStatus::WithinDeclaredPolicy);
        assert!(clean.findings().is_empty());
        snapshot.routines[3071].security_definer = true;
        let excess = report(&snapshot, &policy);
        assert_eq!(excess.status(), VerificationStatus::Violations);
        assert_eq!(excess.findings().len(), 1);
        let finding = &excess.findings()[0];
        assert_eq!(finding.kind, FindingKind::Privilege);
        assert_eq!(
            finding.object.as_deref(),
            Some("\"service\".\"read_3071\"()")
        );
        assert_eq!(finding.subject.as_deref(), Some("public"));
        assert_eq!(finding.privilege, Some(ObjectPrivilege::Execute));
        sender.send(()).unwrap();
    });
    receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("bounded catalog evaluation exceeded watchdog or worker failed");
    worker.join().unwrap();
}

#[test]
fn wide_discovered_routine_signatures_fail_closed_before_unbounded_allocation() {
    let mut snapshot = snapshot();
    snapshot.relations.clear();
    let wide_schema = "s".repeat(63);
    let wide_type = "t".repeat(63);
    snapshot.type_names.insert(
        9_001,
        TypeName {
            schema: wide_schema,
            name: wide_type,
            array_element: None,
        },
    );
    let argument_types = vec![9_001; 100];
    for ordinal in 0..40_000 {
        snapshot.routines.push(RoutineObject {
            schema: "service".to_owned(),
            name: format!("wide_{ordinal}"),
            owner: 99,
            security_definer: false,
            argument_types: argument_types.clone(),
            acl: Vec::new(),
        });
    }
    let policy = AuthorityPolicy {
        discovery: DiscoveryScope::UserSchemas,
        ..AuthorityPolicy::default()
    };
    let result = crate::verification::authority::evaluation::tests::run(
        super::super::evaluate_snapshot(snapshot, &policy, Vec::new(), MigrationCoverage::Excluded),
    );
    assert!(matches!(result, Err(VerificationError::EvaluationCapacity)));
}
