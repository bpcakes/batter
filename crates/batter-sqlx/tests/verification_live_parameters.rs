use crate::ParameterAllowance;
use crate::PublicTableAllowance;
use crate::RoutineAllowance;
use crate::SequenceAllowance;
use crate::TableOwnerAllowance;

use super::support::{Result, require};
use super::{
    AuthorityFixture, Names, VerificationPolicy, exact_finding, exec, names_policy, quote,
    verify_combined as verify,
};
use batter_core::operation::OperationError;
use batter_sqlx::verification::{
    AllowedPrivilege, AuthorityPolicyBuilder, FindingKind, ObjectPrivilege, ParameterName,
    ParameterPolicy, RolePolicy, UnsupportedSurface, VerificationError, VerificationStatus,
    verify_authority,
};
use std::time::Duration;

fn policy(names: &Names) -> Result<VerificationPolicy> {
    names_policy(
        names,
        &names.schema_a,
        &names.ledger_a,
        &names.table_a,
        RolePolicy::default(),
        Vec::new(),
        ParameterAllowance::Deny,
        PublicTableAllowance::Include,
        SequenceAllowance::Deny,
        TableOwnerAllowance::Deny,
        RoutineAllowance::Deny,
    )
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn verification_checks_mixed_case_builtin_parameter_names() -> Result {
    AuthorityFixture::create()
        .await?
        .run(|fixture| {
            Box::pin(async move {
                let names = fixture.names.clone();
                let pool = fixture.login(&names.login_a).await?;
                exec(&mut fixture.admin,
                    "SELECT pg_catalog.pg_advisory_lock(hashtext('batter-verification-work-mem'))".to_owned()).await?;
                for (parameter, value) in [("TimeZone", "UTC"), ("DateStyle", "ISO, MDY"), ("IntervalStyle", "iso_8601")] {
                    let key = parameter.to_ascii_lowercase();
                    let absent: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM pg_parameter_acl WHERE lower(parname) = $1)")
                        .bind(&key).fetch_one(&mut fixture.admin).await?;
                    require!(absent, "mixed-case no-ACL control requires an absent parameter ACL row")?;
                    for explicit_acl in [false, true] {
                        if explicit_acl {
                            exec(&mut fixture.admin, format!("GRANT SET ON PARAMETER {parameter} TO {}", quote(&names.login_a))).await?;
                        }
                        let actual: String = sqlx::query_scalar("SELECT pg_catalog.set_config($1, $2, false)")
                            .bind(parameter).bind(value).fetch_one(&pool).await?;
                        require!(actual == value, "the native mixed-case parameter SET control did not succeed")?;
                        let mut denied = policy(&names)?;
                        denied.authority.parameters.push(ParameterPolicy {
                            parameter: ParameterName::new(parameter)?, privileges: Vec::new(),
                        });
                        let report = super::verify_policy(&pool, &denied).await?;
                        require!(exact_finding(&report, FindingKind::ProtectedParameter,
                            Some(&key), Some(&names.login_a), Some(ObjectPrivilege::Set)),
                            "mixed-case pg_settings name concealed working SET authority")?;
                        require!(!report.findings().iter().any(|finding| finding.kind == FindingKind::MissingObject
                            && finding.object.as_deref() == Some(&key)), "existing mixed-case parameter was reported missing")?;
                        denied.authority.parameters.last_mut().expect("added parameter").privileges
                            .push(AllowedPrivilege::privilege(ObjectPrivilege::Set));
                        let report = super::verify_policy(&pool, &denied).await?;
                        require!(!report.findings().iter().any(|finding| finding.object.as_deref() == Some(&key)),
                            "allowed mixed-case built-in parameter did not satisfy its policy")?;
                    }
                }
                exec(&mut fixture.admin,
                    "SELECT pg_catalog.pg_advisory_unlock(hashtext('batter-verification-work-mem'))".to_owned()).await?;
                Ok(())
            })
        })
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn verification_reads_every_parameter_right_across_portions() -> Result {
    AuthorityFixture::create()
        .await?
        .run(|fixture| {
            Box::pin(async move {
                // One more than two portions of 2,000 parameters.
                const PARAMETERS: usize = 4_001;
                let names = fixture.names.clone();
                let pool = fixture.login(&names.login_a).await?;
                let prefix = format!("{}_portion_", names.hidden_parameter);
                let parameters = (0..PARAMETERS)
                    .map(|index| format!("{prefix}{index}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                exec(
                    &mut fixture.admin,
                    format!(
                        "GRANT SET ON PARAMETER {parameters} TO {}",
                        quote(&names.login_a)
                    ),
                )
                .await?;
                let other_only = format!("{prefix}other_login_only");
                exec(
                    &mut fixture.admin,
                    format!(
                        "GRANT SET ON PARAMETER {other_only} TO {}",
                        quote(&names.login_b)
                    ),
                )
                .await?;
                let report = super::verify_policy(&pool, &policy(&names)?).await?;
                let reported = report
                    .findings()
                    .iter()
                    .filter(|finding| finding.kind == FindingKind::ProtectedParameter)
                    .filter(|finding| {
                        finding
                            .object
                            .as_deref()
                            .is_some_and(|object| object.starts_with(&prefix))
                    })
                    .collect::<Vec<_>>();
                require!(
                    reported.len() == PARAMETERS,
                    "a parameter right was lost or duplicated across portions"
                )?;
                let mut distinct = std::collections::HashSet::with_capacity(PARAMETERS);
                for finding in reported {
                    require!(
                        finding.subject.as_deref() == Some(names.login_a.as_str())
                            && finding.privilege == Some(ObjectPrivilege::Set),
                        "parameter finding had unexpected subject or privilege"
                    )?;
                    let object = finding.object.as_deref().unwrap_or_default();
                    require!(
                        object != other_only,
                        "unrelated login parameter grant leaked into login_a findings"
                    )?;
                    require!(
                        distinct.insert(object),
                        "duplicate parameter finding across portions"
                    )?;
                }
                Ok(())
            })
        })
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn verification_rejects_oversized_parameter_name() -> Result {
    AuthorityFixture::create()
        .await?
        .run(|fixture| {
            Box::pin(async move {
                let names = fixture.names.clone();
                let pool = fixture.login(&names.login_a).await?;
                let parameter = format!(
                    "{}.{}",
                    names.hidden_parameter,
                    vec!["x".repeat(63); 17].join(".")
                );
                require!(
                    parameter.len() > 1024,
                    "parameter size control was not oversized",
                )?;
                exec(
                    &mut fixture.admin,
                    format!(
                        "GRANT SET ON PARAMETER {parameter} TO {}",
                        quote(&names.login_a)
                    ),
                )
                .await?;
                let context = batter_core::operation::OperationOwner::new(Duration::from_secs(10))?
                    .into_context();
                let result = verify(&pool, &context, &policy(&names)?).await;
                require!(
                    matches!(
                        result,
                        Err(OperationError::Failed(VerificationError::CatalogCapacity))
                    ),
                    "oversized variable-length catalog value was retained or silently omitted",
                )?;
                let bootstrap_role: String = sqlx::query_scalar(
                    "SELECT rolname::text FROM pg_catalog.pg_roles WHERE oid = 10",
                )
                .fetch_one(&mut fixture.admin)
                .await?;
                exec(
                    &mut fixture.admin,
                    format!(
                        "REVOKE ALL ON PARAMETER {parameter} FROM {}",
                        quote(&bootstrap_role),
                    ),
                )
                .await?;
                exec(
                    &mut fixture.admin,
                    format!(
                        "REVOKE SET ON PARAMETER {parameter} FROM {}",
                        quote(&names.login_a),
                    ),
                )
                .await?;
                let empty_row_retained: bool = sqlx::query_scalar(
                    "SELECT EXISTS (
                         SELECT 1 FROM pg_catalog.pg_parameter_acl
                         WHERE parname = $1
                           AND paracl IS NOT NULL
                           AND pg_catalog.cardinality(paracl) = 0)",
                )
                .bind(parameter.to_ascii_lowercase())
                .fetch_one(&mut fixture.admin)
                .await?;
                let after_revoke = verify(&pool, &context, &policy(&names)?).await;
                exec(
                    &mut fixture.admin,
                    format!(
                        "GRANT SET, ALTER SYSTEM ON PARAMETER {parameter} TO {}",
                        quote(&bootstrap_role),
                    ),
                )
                .await?;
                require!(
                    empty_row_retained,
                    "empty paracl control did not leave an empty pg_parameter_acl row"
                )?;
                require!(
                    after_revoke.is_ok(),
                    "empty pg_parameter_acl row with oversized name aborted verification"
                )?;
                Ok(())
            })
        })
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn verification_probes_more_than_ten_thousand_absent_builtin_parameters() -> Result {
    AuthorityFixture::create()
        .await?
        .run(|fixture| {
            Box::pin(async move {
                const ABSENT_COUNT: usize = 19_999;
                let names = fixture.names.clone();
                exec(
                    &mut fixture.admin,
                    format!(
                        "GRANT pg_read_all_settings TO {} WITH INHERIT TRUE",
                        quote(&names.login_a),
                    ),
                )
                .await?;
                let pool = fixture.login(&names.login_a).await?;
                let mut parameters = Vec::with_capacity(ABSENT_COUNT + 1);
                parameters.push(ParameterPolicy {
                    parameter: ParameterName::new("role")?,
                    privileges: Vec::new(),
                });
                for ordinal in 0..ABSENT_COUNT {
                    parameters.push(ParameterPolicy {
                        parameter: ParameterName::new(format!("unused_absent_{ordinal}"))?,
                        privileges: Vec::new(),
                    });
                }
                let policy = AuthorityPolicyBuilder {
                    parameters,
                    ..AuthorityPolicyBuilder::default()
                }
                .build()?;
                let context = batter_core::operation::OperationOwner::new(Duration::from_secs(10))?
                    .into_context();
                let report = verify_authority(&pool, &context, &policy).await?;
                require!(
                    report.status() == VerificationStatus::Incomplete
                        && report
                            .unsupported()
                            .contains(&UnsupportedSurface::ParameterVisibility),
                    "20,000-parameter probe did not preserve NO_SHOW_ALL incompleteness",
                )?;
                require!(
                    report.findings().iter().any(|finding| {
                        finding.kind == FindingKind::ParameterUnobservable
                            && finding.object.as_deref() == Some("role")
                    }) && !report.findings().iter().any(|finding| {
                        finding.kind == FindingKind::MissingObject
                            && finding.object.as_deref() == Some("role")
                    }),
                    "NO_SHOW_ALL built-in parameter was misclassified alongside absent names",
                )?;
                let missing_absent = report
                    .findings()
                    .iter()
                    .filter(|finding| {
                        finding.kind == FindingKind::MissingObject
                            && finding
                                .object
                                .as_deref()
                                .is_some_and(|name| name.starts_with("unused_absent_"))
                    })
                    .count();
                require!(
                    missing_absent == ABSENT_COUNT,
                    "absent built-in-style parameter probe lost or truncated missing findings",
                )?;
                Ok(())
            })
        })
        .await
}
