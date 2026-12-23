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
async fn verification_rejects_oversized_parameter_acl_catalog() -> Result {
    AuthorityFixture::create().await?.run(|fixture| Box::pin(async move {
        let names = fixture.names.clone();
        let pool = fixture.login(&names.login_a).await?;
        let baseline: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_parameter_acl CROSS JOIN LATERAL aclexplode(paracl)")
            .fetch_one(&mut fixture.admin).await?;
        let room = 100_000 - baseline;
        require!(room >= 6, "catalog capacity fixture has insufficient isolated headroom")?;
        let grantee_list = format!("{}, {}", quote(&names.login_b), quote(&names.login_noinherit));
        let parameter_count = usize::try_from(room / 6)?;
        for start in (0..parameter_count).step_by(1_000) {
            let end = (start + 1_000).min(parameter_count);
            let parameters = (start..end)
                .map(|index| format!("{}_capacity_{index}", names.hidden_parameter))
                .collect::<Vec<_>>()
                .join(", ");
            exec(
                &mut fixture.admin,
                format!("GRANT SET, ALTER SYSTEM ON PARAMETER {parameters} TO {grantee_list}"),
            )
            .await?;
        }
        let first = format!("{}_capacity_0", names.hidden_parameter);
        let remainder_grants = [
            ("SET", &names.owner),
            ("ALTER SYSTEM", &names.owner),
            ("SET", &names.login_a),
            ("ALTER SYSTEM", &names.login_a),
            ("SET", &names.unrelated_creator),
        ];
        for (privilege, role) in remainder_grants.into_iter().take((room % 6) as usize) {
            exec(
                &mut fixture.admin,
                format!("GRANT {privilege} ON PARAMETER {first} TO {}", quote(role)),
            )
            .await?;
        }
        let exact: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_parameter_acl CROSS JOIN LATERAL aclexplode(paracl)")
            .fetch_one(&mut fixture.admin).await?;
        require!(exact == 100_000, "capacity fixture did not reach the exact expanded-ACL boundary")?;
        let _report = super::verify_policy(&pool, &policy(&names)?).await?;
        exec(&mut fixture.admin, format!("GRANT ALTER SYSTEM ON PARAMETER {first} TO {}", quote(&names.unrelated_creator))).await?;
        let context = batter_core::operation::OperationOwner::new(Duration::from_secs(10))?.into_context();
        let result = verify(&pool, &context, &policy(&names)?).await;
        require!(matches!(result, Err(OperationError::Failed(VerificationError::CatalogRows {
            catalog: "pg_parameter_acl grants", limit: 100_000,
        }))),
            "oversized parameter ACL catalog produced a partial report instead of rejecting capacity")?;
        require!(pool.size() == 0, "failed capacity inspection returned its client to the pool")?;
        Ok(())
    })).await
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
