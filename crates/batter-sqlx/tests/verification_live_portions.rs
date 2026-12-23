use super::support::{Result, require};
use super::verification_live_discovery_scale::{clean_policy, inspect};
use super::{AuthorityFixture, quote};
use batter_sqlx::verification::{
    FindingKind, ObjectPrivilege, PublicObject, QualifiedName, RequiredPrivilege, RoutineSignature,
    VerificationReport,
};
use sqlx::{Connection, PgConnection};
use std::time::Duration;

// The crate reads 2,000 objects per portion. Names are read in name order and
// discovery in OID order, so tables are created against their name order.
// More of them would need more locks to drop than a default server has.
const TABLES: usize = 2_001;
const BORDER: [usize; 5] = [0, 7, 1_998, 1_999, 2_000];

async fn batch(connection: &mut PgConnection, sql: String) -> Result {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(connection)
        .await?;
    Ok(())
}

fn table(index: usize) -> String {
    format!("t{index:05}")
}

async fn provision(fixture: &mut AuthorityFixture) -> Result {
    let schema = quote(&fixture.names.schema_b);
    let role = quote(&fixture.names.login_b);
    batch(
        &mut fixture.admin,
        format!("DROP SCHEMA {schema} CASCADE; CREATE SCHEMA {schema}; GRANT USAGE ON SCHEMA {schema} TO {role}"),
    )
    .await?;
    // Commit in steps: one transaction would need a lock for every table.
    batch(
        &mut fixture.admin,
        format!(
            "DO $$ BEGIN FOR i IN REVERSE {last}..0 LOOP
                 EXECUTE format('CREATE TABLE {schema}.%I (id integer, note integer)', 't' || lpad(i::text, 5, '0'));
                 EXECUTE format('GRANT SELECT ON {schema}.%I TO {role}', 't' || lpad(i::text, 5, '0'));
                 EXECUTE format('CREATE FUNCTION {schema}.%I() RETURNS integer LANGUAGE sql AS ''SELECT 1''', 'f' || lpad(i::text, 5, '0'));
                 IF i % 500 = 0 THEN COMMIT; END IF;
             END LOOP; END $$",
            last = TABLES - 1
        ),
    )
    .await
}

async fn drop_generated(fixture: &mut AuthorityFixture) -> Result {
    let schema = quote(&fixture.names.schema_b);
    batch(
        &mut fixture.admin,
        format!(
            "DO $$ BEGIN FOR i IN 0..{last} LOOP
                 EXECUTE format('DROP TABLE IF EXISTS {schema}.%I', 't' || lpad(i::text, 5, '0'));
                 EXECUTE format('DROP FUNCTION IF EXISTS {schema}.%I()', 'f' || lpad(i::text, 5, '0'));
                 IF i % 500 = 0 THEN COMMIT; END IF;
             END LOOP; END $$",
            last = TABLES - 1
        ),
    )
    .await
}

fn findings(
    report: &VerificationReport,
    kind: FindingKind,
) -> Vec<(String, Option<String>, Option<ObjectPrivilege>)> {
    let mut entries = report
        .findings()
        .iter()
        .filter(|finding| finding.kind == kind)
        .map(|finding| {
            (
                finding.object.clone().unwrap_or_default(),
                finding.subject.clone(),
                finding.privilege,
            )
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

type ExpectedFinding = (String, Option<String>, Option<ObjectPrivilege>);

fn expected_border_findings(
    schema_name: &str,
    role_name: &str,
) -> Result<[(FindingKind, Vec<ExpectedFinding>); 3]> {
    let schema = quote(schema_name);
    let subject = Some(role_name.to_owned());
    let mut excess = Vec::new();
    let mut grantable = Vec::new();
    let mut missing = Vec::new();
    for index in BORDER {
        let relation = format!("{schema}.\"{}\"", table(index));
        excess.push((
            relation.clone(),
            subject.clone(),
            Some(ObjectPrivilege::Delete),
        ));
        excess.push((
            format!("{relation}.\"note\""),
            subject.clone(),
            Some(ObjectPrivilege::Update),
        ));
        excess.push((
            format!("{relation}.\"id\""),
            subject.clone(),
            Some(ObjectPrivilege::Insert),
        ));
        excess.push((
            relation.clone(),
            subject.clone(),
            Some(ObjectPrivilege::Usage),
        ));
        // The array type of a row type follows its rights.
        excess.push((
            format!("{schema}.\"_{}\"", table(index)),
            subject.clone(),
            Some(ObjectPrivilege::Usage),
        ));
        grantable.push((
            format!("{relation}.\"id\""),
            subject.clone(),
            Some(ObjectPrivilege::Insert),
        ));
        let routine =
            RoutineSignature::new(schema_name, format!("f{index:05}"), std::iter::empty())?;
        grantable.push((
            routine.as_str().to_owned(),
            subject.clone(),
            Some(ObjectPrivilege::Execute),
        ));
        missing.push((relation, subject.clone(), Some(ObjectPrivilege::Select)));
    }
    excess.sort();
    grantable.sort();
    missing.sort();
    Ok([
        (FindingKind::Privilege, excess),
        (FindingKind::GrantOption, grantable),
        (FindingKind::MissingPrivilege, missing),
    ])
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn verification_checks_rights_on_both_sides_of_a_portion() -> Result {
    AuthorityFixture::create()
        .await?
        .run(|fixture| {
            Box::pin(async move {
                provision(fixture).await?;
                let names = fixture.names.clone();
                let (schema, role) = (quote(&names.schema_b), quote(&names.login_b));
                let pool = fixture.login(&names.login_b).await?;
                let mut policy = clean_policy(&names.schema_b)?;
                for index in 0..TABLES {
                    policy.required_privileges.push(RequiredPrivilege {
                        object: PublicObject::Relation(QualifiedName::new(
                            &names.schema_b,
                            table(index),
                        )?),
                        privilege: ObjectPrivilege::Select,
                    });
                }
                let clean = inspect(&pool, &policy).await?;
                require!(
                    clean.is_within_declared_policy() && clean.findings().is_empty(),
                    "the exact rights of every portion were not accepted"
                )?;

                for index in BORDER {
                    let (table, routine) = (table(index), format!("f{index:05}"));
                    batch(
                        &mut fixture.admin,
                        format!(
                            "GRANT DELETE ON {schema}.{table} TO {role};
                             GRANT UPDATE (note) ON {schema}.{table} TO {role};
                             GRANT INSERT (id) ON {schema}.{table} TO {role} WITH GRANT OPTION;
                             REVOKE SELECT ON {schema}.{table} FROM {role};
                             GRANT USAGE ON TYPE {schema}.{table} TO {role};
                             REVOKE EXECUTE ON FUNCTION {schema}.{routine}() FROM PUBLIC;
                             GRANT EXECUTE ON FUNCTION {schema}.{routine}() TO {role} WITH GRANT OPTION"
                        ),
                    )
                    .await?;
                }
                let report = inspect(&pool, &policy).await?;
                for (kind, expected) in expected_border_findings(&names.schema_b, &names.login_b)? {
                    let reported = findings(&report, kind);
                    require!(
                        reported == expected,
                        format!("{kind:?} at a portion border: {reported:?}, not {expected:?}")
                    )?;
                }
                drop_generated(fixture).await?;
                Ok(())
            })
        })
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn verification_reads_all_portions_in_one_snapshot() -> Result {
    AuthorityFixture::create()
        .await?
        .run(|fixture| {
            Box::pin(async move {
                provision(fixture).await?;
                let names = fixture.names.clone();
                let (schema, role) = (quote(&names.schema_b), quote(&names.login_b));
                let (first, last) = (table(0), table(TABLES - 1));
                let pool = fixture.login(&names.login_b).await?;
                let policy = clean_policy(&names.schema_b)?;
                batch(
                    &mut fixture.admin,
                    format!("GRANT DELETE ON {schema}.{first} TO {role}"),
                )
                .await?;
                // Fills the backend's catalog caches, so that only the column
                // query of the first portion waits for the lock below.
                let before = findings(&inspect(&pool, &policy).await?, FindingKind::Privilege);
                let in_first = vec![(
                    format!("{schema}.\"{first}\""),
                    Some(names.login_b.clone()),
                    Some(ObjectPrivilege::Delete),
                )];
                require!(before == in_first, "the fixture right was not reported")?;
                let verifier: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&pool)
                    .await?;

                let mut mover = PgConnection::connect(&fixture.url).await?;
                sqlx::query("BEGIN").execute(&mut mover).await?;
                sqlx::query("LOCK TABLE pg_catalog.pg_attribute IN ACCESS EXCLUSIVE MODE")
                    .execute(&mut mover)
                    .await?;
                let checking = pool.clone();
                let task = tokio::spawn(async move {
                    inspect(&checking, &policy)
                        .await
                        .map_err(|error| error.to_string())
                });
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    // Clear the transaction-cached stats snapshot so pg_stat_activity
                    // reflects the verifier's current query without opening another
                    // session that would block on mover's pg_attribute lock.
                    sqlx::query("SELECT pg_catalog.pg_stat_clear_snapshot()")
                        .execute(&mut mover)
                        .await?;
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                             SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING (pid)
                             WHERE l.pid = $1 AND NOT l.granted
                               AND l.relation = 'pg_catalog.pg_attribute'::regclass
                               AND a.query LIKE '%aclexplode(a.attacl)%')",
                    )
                    .bind(verifier)
                    .fetch_one(&mut mover)
                    .await?;
                    if waiting {
                        break;
                    }
                    require!(
                        tokio::time::Instant::now() < deadline,
                        "verification did not wait between two portions"
                    )?;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // The first portion's tables are read; the last portion is not.
                batch(
                    &mut mover,
                    format!(
                        "REVOKE DELETE ON {schema}.{first} FROM {role};
                         GRANT DELETE ON {schema}.{last} TO {role}"
                    ),
                )
                .await?;
                sqlx::query("COMMIT").execute(&mut mover).await?;
                let during = findings(&task.await??, FindingKind::Privilege);
                require!(
                    during == in_first,
                    format!("a right moved during the read gave a mixed answer: {during:?}")
                )?;
                let after = findings(
                    &inspect(&pool, &clean_policy(&names.schema_b)?).await?,
                    FindingKind::Privilege,
                );
                require!(
                    after
                        == vec![(
                            format!("{schema}.\"{last}\""),
                            Some(names.login_b.clone()),
                            Some(ObjectPrivilege::Delete),
                        )],
                    "the moved right was not reported afterwards"
                )?;
                mover.close().await?;
                drop_generated(fixture).await?;
                Ok(())
            })
        })
        .await
}
