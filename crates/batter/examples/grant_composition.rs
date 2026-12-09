//! Compose one exact role from the native Runledger and Runlimit grant
//! requirements plus an application's own objects, using only a `batter`
//! dependency.

use batter::sqlx::verification::AuthorityAllowance;

use batter::runledger::grants::RunledgerOperation;
use batter::runlimit::grants::RunlimitOperation;
use batter::sqlx::verification::{
    ColumnGrantGroup, CompiledExactRole, DatabaseGrantSpec, DeclarationPurpose, DiscoveryDefaults,
    DiscoveryScope, ExactRoleManifest, FragmentObjectPolicy, Identifier, ObjectDefaults,
    ObjectPrivilege, PublicDelivery, QualifiedName, RelationGrantGroup, RolePolicy,
    RoutineGrantSpec, RoutineSignature, RoutineType, SchemaGrantSpec,
};
use std::process::ExitCode;

#[derive(Clone, Copy, Eq, PartialEq)]
enum ApplicationObjects {
    DeliveryNotes,
    None,
}

#[derive(Clone, Copy)]
enum PublicPolicy {
    Deny,
    PermitSelectedDelivery,
}

struct ConsumerRole {
    role: &'static str,
    public: PublicPolicy,
    application: ApplicationObjects,
    runledger: &'static [RunledgerOperation],
    runlimit: &'static [RunlimitOperation],
}

const INTENT_WRITER: ConsumerRole = ConsumerRole {
    role: "intent_writer",
    public: PublicPolicy::PermitSelectedDelivery,
    application: ApplicationObjects::DeliveryNotes,
    runledger: &[RunledgerOperation::IntentSubmission],
    runlimit: &[
        RunlimitOperation::FixedWindowAdmission,
        RunlimitOperation::FixedWindowExpiryCleanup,
        RunlimitOperation::AuthenticationAttempts,
    ],
};

const SCHEMA_INSPECTOR: ConsumerRole = ConsumerRole {
    role: "schema_inspector",
    public: PublicPolicy::Deny,
    application: ApplicationObjects::None,
    runledger: &[RunledgerOperation::SchemaSnapshot],
    runlimit: &[],
};

const WORKER_SERVICE: ConsumerRole = ConsumerRole {
    role: "worker_service",
    public: PublicPolicy::Deny,
    application: ApplicationObjects::DeliveryNotes,
    runledger: &[
        RunledgerOperation::DirectJobExecution,
        RunledgerOperation::IntentPromotion,
        RunledgerOperation::IntentSubmission,
        RunledgerOperation::ScheduledDispatch,
    ],
    runlimit: &[
        RunlimitOperation::GcraAdmission,
        RunlimitOperation::GcraExpiryCleanup,
        RunlimitOperation::AuthenticationAttempts,
    ],
};

const CONSUMER_ROLES: [&ConsumerRole; 3] = [&INTENT_WRITER, &SCHEMA_INSPECTOR, &WORKER_SERVICE];

fn main() -> ExitCode {
    std::panic::set_hook(batter::redacting_panic_hook());
    let mut rendered = String::new();
    for consumer in CONSUMER_ROLES {
        match compose(consumer) {
            Ok(role) => rendered.push_str(&role),
            Err(error) => {
                eprintln!("the composed exact role is invalid: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    print!("{rendered}");
    ExitCode::SUCCESS
}

fn render(
    role: &str,
    compiled: &CompiledExactRole,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    Ok(format!(
        "-- exact role {role}\n{}",
        compiled.grant_plan().render(
            &Identifier::new(role)?,
            Some(&Identifier::new("service_database")?),
        )?
    ))
}

fn compose(consumer: &ConsumerRole) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let ConsumerRole {
        role,
        public,
        application: application_objects,
        runledger,
        runlimit,
    } = *consumer;
    let jobs = Identifier::new("jobs")?;
    let quotas = Identifier::new("quotas")?;
    let application = Identifier::new("service")?;
    let owns_application = application_objects == ApplicationObjects::DeliveryNotes;

    let mut scope = Vec::new();
    if owns_application {
        scope.push(application.clone());
    }
    if !runledger.is_empty() {
        scope.push(jobs.clone());
    }
    if !runlimit.is_empty() {
        scope.push(quotas.clone());
    }
    let primary = scope
        .first()
        .ok_or("a composed role needs at least one schema")?
        .clone();

    let mut manifest = ExactRoleManifest::new(primary, DiscoveryScope::Schemas(scope))?;
    manifest.set_role_policy(RolePolicy::default())?;
    manifest.database_ownership(AuthorityAllowance::Deny);
    manifest.set_discovery_defaults(defaults())?;
    manifest.add_database(
        DatabaseGrantSpec::new(
            [ObjectPrivilege::Connect],
            DeclarationPurpose::RequiredAndProvisioned,
        )?
        .public_delivery(PublicDelivery::AllowDeclared),
    )?;
    manifest.add_database(
        DatabaseGrantSpec::new(
            [ObjectPrivilege::Temporary],
            DeclarationPurpose::AllowedOnly,
        )?
        .public_delivery(PublicDelivery::AllowDeclared),
    )?;

    if !runledger.is_empty() {
        manifest = manifest.with_fragment(batter::runledger::grants::grant_fragment(
            &objects(jobs, public)?,
            runledger.iter().copied(),
        )?)?;
    }
    if !runlimit.is_empty() {
        manifest = manifest.with_fragment(batter::runlimit::grants::grant_fragment(
            &objects(quotas, public)?,
            runlimit.iter().copied(),
        )?)?;
    }

    if owns_application {
        manifest = declare_application_objects(manifest, &application, public)?;
    }
    render(role, &manifest.compile()?)
}

fn declare_application_objects(
    mut manifest: ExactRoleManifest,
    application: &Identifier,
    public: PublicPolicy,
) -> Result<ExactRoleManifest, Box<dyn std::error::Error + Send + Sync>> {
    manifest.add_schema(SchemaGrantSpec::new(
        application.clone(),
        [ObjectPrivilege::Usage],
        DeclarationPurpose::RequiredAndProvisioned,
    )?)?;
    let deliveries = match public {
        PublicPolicy::Deny => PublicDelivery::Deny,
        PublicPolicy::PermitSelectedDelivery => PublicDelivery::AllowDeclared,
    };
    let notes = QualifiedName::new(application.as_str(), "delivery_notes")?;
    manifest.add_relations(
        RelationGrantGroup::new(
            [notes.clone()],
            [],
            DeclarationPurpose::RequiredAndProvisioned,
        )?
        .row_type_public_usage(AuthorityAllowance::Allow),
    )?;
    manifest.add_columns(
        ColumnGrantGroup::new(
            notes.clone(),
            [Identifier::new("id")?, Identifier::new("note")?],
            [ObjectPrivilege::Select],
            DeclarationPurpose::RequiredAndProvisioned,
        )?
        .public_delivery(deliveries),
    )?;
    manifest.add_columns(ColumnGrantGroup::new(
        notes,
        [Identifier::new("note")?],
        [ObjectPrivilege::Insert],
        DeclarationPurpose::RequiredAndProvisioned,
    )?)?;
    manifest.add_routine(
        RoutineGrantSpec::new(
            RoutineSignature::new(
                application.as_str(),
                "normalize_note",
                [RoutineType::new("pg_catalog", "text")?],
            )?,
            [ObjectPrivilege::Execute],
            DeclarationPurpose::RequiredAndProvisioned,
        )?
        .public_delivery(deliveries),
    )?;
    Ok(manifest)
}

fn objects(
    schema: Identifier,
    public: PublicPolicy,
) -> Result<FragmentObjectPolicy, Box<dyn std::error::Error + Send + Sync>> {
    let policy = FragmentObjectPolicy::new(schema).row_type_public_usage(AuthorityAllowance::Allow);
    Ok(match public {
        PublicPolicy::Deny => policy,
        PublicPolicy::PermitSelectedDelivery => {
            policy.with_public_delivered_privileges([ObjectPrivilege::Select])?
        }
    })
}

fn defaults() -> DiscoveryDefaults {
    DiscoveryDefaults {
        types: ObjectDefaults {
            public_privileges: vec![batter::sqlx::verification::AllowedPrivilege::privilege(
                ObjectPrivilege::Usage,
            )],
            ..ObjectDefaults::default()
        },
        allow_row_type_public_usage: true,
        ..DiscoveryDefaults::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApplicationObjects, CONSUMER_ROLES, ConsumerRole, INTENT_WRITER, PublicPolicy,
        SCHEMA_INSPECTOR, WORKER_SERVICE, compose,
    };
    use batter::runledger::grants::RunledgerOperation;

    fn render(consumer: &ConsumerRole) -> String {
        compose(consumer).expect("the composed exact role is valid")
    }

    #[test]
    fn every_rendered_role_is_deterministic_and_grants_no_options() {
        for consumer in CONSUMER_ROLES {
            let rendered = render(consumer);
            assert_eq!(rendered, render(consumer));
            assert!(!rendered.contains("WITH GRANT OPTION"));
            assert!(!rendered.contains("ALL PRIVILEGES"));
            assert!(rendered.contains("GRANT CONNECT ON DATABASE \"service_database\""));
        }
    }

    fn relation_wide_select_targets(rendered: &str) -> Vec<String> {
        let mut targets: Vec<String> = Vec::new();
        for statement in rendered.split(';') {
            let Some((head, target)) = statement.split_once(" ON TABLE ") else {
                continue;
            };
            let Some((_, privileges)) = head.split_once("GRANT ") else {
                continue;
            };
            if grants_relation_wide_select(privileges) {
                let target = target.split_once(" TO ").map_or(target, |(name, _)| name);
                targets.push(target.trim().to_owned());
            }
        }
        targets.sort();
        targets
    }

    fn grants_relation_wide_select(privileges: &str) -> bool {
        let mut rest = privileges;
        while let Some(position) = rest.find("SELECT") {
            rest = &rest[position + "SELECT".len()..];
            if !rest.trim_start().starts_with('(') {
                return true;
            }
        }
        false
    }

    #[test]
    fn the_serving_shapes_compose_both_adapters_with_their_own_objects() {
        for consumer in [&INTENT_WRITER, &WORKER_SERVICE] {
            let rendered = render(consumer);
            assert!(rendered.contains("ON TABLE \"jobs\".\"job_enqueue_intents\""));
            assert!(rendered.contains("ON TABLE \"service\".\"delivery_notes\""));
            assert!(rendered.contains(
                "GRANT EXECUTE ON ROUTINE \"service\".\"normalize_note\"(\"pg_catalog\".\"text\")",
            ));
            let relation_wide = relation_wide_select_targets(&rendered);
            assert!(
                relation_wide.is_empty(),
                "a serving role received a relation-wide read: {relation_wide:?}",
            );
        }
        assert!(render(&INTENT_WRITER).contains("ON TABLE \"quotas\".\"runlimit_fixed_windows\""));
        assert!(render(&WORKER_SERVICE).contains("ON TABLE \"quotas\".\"runlimit_gcra\""));
    }

    #[test]
    fn relation_wide_reads_are_found_inside_combined_grants() {
        assert_eq!(
            relation_wide_select_targets(
                "GRANT SELECT (\"id\"), UPDATE (\"id\") ON TABLE \"a\".\"columns\" TO \"r\";\n\
                 GRANT SELECT, DELETE ON TABLE \"a\".\"combined\" TO \"r\";\n\
                 GRANT DELETE ON TABLE \"a\".\"delete_only\" TO \"r\";\n",
            ),
            ["\"a\".\"combined\""],
        );
    }

    #[test]
    fn the_inspection_role_selects_only_the_snapshot() {
        let rendered = render(&SCHEMA_INSPECTOR);
        assert_eq!(
            relation_wide_select_targets(&rendered),
            [
                "\"jobs\".\"_sqlx_migrations\"",
                "\"jobs\".\"job_queue\"",
                "\"jobs\".\"runledger_migration_history\"",
                "\"jobs\".\"workflow_runs\"",
                "\"jobs\".\"workflow_steps\"",
            ],
        );
        for absent in [
            "\"quotas\"",
            "\"service\"",
            "job_enqueue_intents",
            "delivery_notes",
            "normalize_note",
        ] {
            assert!(!rendered.contains(absent), "unexpected grant for {absent}");
        }
    }

    #[test]
    fn the_default_loop_worker_role_carries_its_scheduler_authority() {
        let rendered = render(&WORKER_SERVICE);
        assert!(rendered.contains("GRANT MAINTAIN ON TABLE \"jobs\".\"job_schedules\""));
        assert!(rendered.contains("UPDATE (\"last_fired_at\")"));
        assert!(rendered.contains("UPDATE (\"next_fire_at\")"));

        let scheduler_disabled = ConsumerRole {
            runledger: &[
                RunledgerOperation::DirectJobExecution,
                RunledgerOperation::IntentPromotion,
                RunledgerOperation::IntentSubmission,
            ],
            ..WORKER_SERVICE
        };
        assert!(!render(&scheduler_disabled).contains("job_schedules"));
    }

    #[test]
    fn a_permitted_public_delivery_does_not_change_the_rendered_grants() {
        let denied = ConsumerRole {
            public: PublicPolicy::Deny,
            ..INTENT_WRITER
        };
        assert_eq!(render(&INTENT_WRITER), render(&denied));
        let without_application = ConsumerRole {
            application: ApplicationObjects::None,
            ..INTENT_WRITER
        };
        assert_ne!(render(&INTENT_WRITER), render(&without_application));
    }
}
