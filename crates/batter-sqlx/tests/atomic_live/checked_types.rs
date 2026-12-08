use super::{
    decision_backend::DecisionFixture,
    decision_read::{close, profiled_on},
    decision_schema::{CaseSchema, decision_case},
    support::{Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDecisionRead, PgProfiledPool, decision_query_scalar};
use std::time::Duration;

const BUDGET: Duration = Duration::from_secs(5);
const CITEXT_LOCK: &str = "SELECT pg_catalog.pg_advisory_lock(pg_catalog.hashtextextended('batter-decision-citext'::text, 0::bigint))";

// Online SQLx preparation must see the citext extension on its search path.
async fn compare_accounts(database: &PgProfiledPool, owner: &OperationOwner) -> Result {
    let read = || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.account");
    let bare = read()?
        .fetch_one(decision_query_scalar!(
            r#"SELECT 'ABC'::citext <> $1 AS "different!""#,
            String::from("abc"),
        ))
        .await?;
    require!(
        bare,
        "a bare text parameter selects case-sensitive inequality"
    )?;
    for (account, expected) in [("abc", false), ("xyz", true)] {
        let different = read()?
            .fetch_one(decision_query_scalar!(
                r#"SELECT 'ABC'::citext <> $1::citext AS "different!""#,
                account,
            ))
            .await?;
        require!(
            different == expected,
            "explicit citext inequality preserves case folding"
        )?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn checked_comparison_preserves_citext_operator_selection() -> Result {
    decision_case(profiled_on, compare_in_fixture).await
}

async fn compare_in_fixture(
    schema: &mut CaseSchema,
    fixture: &mut DecisionFixture,
    database: &PgProfiledPool,
) -> Result {
    // Hold through CaseSchema teardown so concurrent runs cannot race on citext creation or CASCADE drop.
    tokio::time::timeout(
        Duration::from_secs(30),
        sqlx::query(CITEXT_LOCK).execute(&mut fixture.observer),
    )
    .await
    .map_err(|_| std::io::Error::other("timed out waiting for citext fixture lock"))??;
    let owner = OperationOwner::new(Duration::from_secs(30))?;
    let installed: Option<String> = bounded(
        sqlx::query_scalar(
            "SELECT n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
         WHERE e.extname = 'citext'",
        )
        .fetch_optional(&mut fixture.observer),
    )
    .await??;
    if let Some(namespace) = installed {
        let (cleanup, installed) = profiled_on(fixture, &namespace)?;
        return combine(
            compare_accounts(&installed, &owner).await,
            close(cleanup).await,
        );
    }
    schema
        .run(format!(
            "CREATE EXTENSION citext WITH SCHEMA {}",
            schema.name()
        ))
        .await?;
    compare_accounts(database, &owner).await
}

pub(super) async fn check_inferred_binds(
    database: &PgProfiledPool,
    owner: &OperationOwner,
) -> Result {
    let read =
        || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.inferred_binds");
    let types = read()?.fetch_one(decision_query_scalar!(
        r#"SELECT $1::smallint = 1 AND $2::integer = 2 AND $3::bigint = 3 AND $4::real = 4 AND $5::float8 = 5 "#
        + "AND pg_typeof($1) = 'int2'::regtype AND pg_typeof($2) = 'int4'::regtype AND pg_typeof($3) = 'int8'::regtype "
        + r#"AND pg_typeof($4) = 'float4'::regtype AND pg_typeof($5) = 'float8'::regtype AS "matched!""#,
        1, Some(2), &3, 4.0, 5.0,
    )).await?;
    require!(
        types,
        "unsuffixed numbers use the described PostgreSQL parameter OIDs"
    )?;
    let values = [Some(1), None];
    let matched = read()?.fetch_one(decision_query_scalar!(
        r#"SELECT $1::bigint[] IS NOT DISTINCT FROM ARRAY[1::bigint, NULL] AND $2::bigint[] IS NULL AS "matched!""#,
        &values[..], None::<Vec<Option<i64>>>,
    )).await?;
    require!(
        matched,
        "nullable elements and a NULL array survive checked binding"
    )
}
