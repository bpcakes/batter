use super::support::{Result, require};
use super::verification_live_discovery_scale::{clean_policy, inspect};
use super::{AuthorityFixture, quote};
use batter_sqlx::verification::{
    FindingKind, ObjectPrivilege, PublicObject, QualifiedName, RequiredPrivilege, RoutineSignature,
    VerificationReport,
};
use sqlx::{Connection, PgConnection};
use std::{collections::BTreeSet, time::Duration};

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

fn objects(report: &VerificationReport, kind: FindingKind) -> BTreeSet<String> {
    report
        .findings()
        .iter()
        .filter(|finding| finding.kind == kind)
        .map(|finding| {
            format!(
                "{} {:?}",
                finding.object.as_deref().unwrap_or_default(),
                finding.privilege
            )
        })
        .collect()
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
                let relation = |index: usize| format!("{schema}.\"{}\"", table(index));
                let mut excess = BTreeSet::new();
                let mut grantable = BTreeSet::new();
                let mut missing = BTreeSet::new();
                for index in BORDER {
                    let relation = relation(index);
                    excess.insert(format!("{relation} Some(Delete)"));
                    excess.insert(format!("{relation}.\"note\" Some(Update)"));
                    excess.insert(format!("{relation}.\"id\" Some(Insert)"));
                    excess.insert(format!("{relation} Some(Usage)"));
                    // The array type of a row type follows its rights.
                    excess.insert(format!("{schema}.\"_{}\" Some(Usage)", table(index)));
                    grantable.insert(format!("{relation}.\"id\" Some(Insert)"));
                    let routine = RoutineSignature::new(
                        &names.schema_b,
                        format!("f{index:05}"),
                        std::iter::empty(),
                    )?;
                    grantable.insert(format!("{} Some(Execute)", routine.as_str()));
                    missing.insert(format!("{relation} Some(Select)"));
                }
                for (kind, expected) in [
                    (FindingKind::Privilege, excess),
                    (FindingKind::GrantOption, grantable),
                    (FindingKind::MissingPrivilege, missing),
                ] {
                    let reported = objects(&report, kind);
                    require!(
                        reported == expected,
                        format!("{kind:?} at a portion border: {reported:?}, not {expected:?}")
                    )?;
                }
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
                let before = objects(&inspect(&pool, &policy).await?, FindingKind::Privilege);
                let in_first = BTreeSet::from([format!("{schema}.\"{first}\" Some(Delete)")]);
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
                let during = objects(&task.await??, FindingKind::Privilege);
                require!(
                    during == in_first,
                    format!("a right moved during the read gave a mixed answer: {during:?}")
                )?;
                let after = objects(
                    &inspect(&pool, &clean_policy(&names.schema_b)?).await?,
                    FindingKind::Privilege,
                );
                require!(
                    after == BTreeSet::from([format!("{schema}.\"{last}\" Some(Delete)")]),
                    "the moved right was not reported afterwards"
                )?;
                mover.close().await?;
                Ok(())
            })
        })
        .await
}
