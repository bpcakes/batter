//! Runtime counterparts to SQLx's checked parameter and result types.
//! For online metadata preparation, install the PostgreSQL citext extension in
//! the preparation database's search path. The live case also supports an
//! existing installation and only owns objects in its disposable case schema.
use super::{
    decision_backend::DecisionFixture,
    decision_read::{close, profiled_on},
    decision_schema::{CaseSchema, decision_case},
    support::{Result, bounded, combine, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{PgDecisionRead, PgProfiledPool, decision_query_as, decision_query_scalar};
use sqlx::{
    Decode, Postgres, Type,
    postgres::{PgTypeInfo, PgValueRef},
};
use std::{cell::Cell, time::Duration};

const BUDGET: Duration = Duration::from_secs(5);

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

#[derive(Debug, PartialEq)]
pub(super) struct Counted(i64);

thread_local! {
    static TYPE_CHECKS: Cell<usize> = const { Cell::new(0) };
}

impl Type<Postgres> for Counted {
    fn type_info() -> PgTypeInfo {
        <i64 as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        TYPE_CHECKS.update(|count| count + 1);
        <i64 as Type<Postgres>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Postgres> for Counted {
    fn decode(value: PgValueRef<'r>) -> std::result::Result<Self, sqlx::error::BoxDynError> {
        <i64 as Decode<'r, Postgres>>::decode(value).map(Self)
    }
}

mod projection {
    use super::*;

    #[derive(Debug)]
    struct Detail {
        bytes: [u8; 16],
        value: Counted,
    }

    pub(super) async fn check(database: &PgProfiledPool, owner: &OperationOwner) -> Result {
        TYPE_CHECKS.set(0);
        let rows = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.layout")?
            .fetch_all(decision_query_as!(
                Detail { value, bytes },
                r#"SELECT decode(repeat('ab', 16), 'hex') AS "bytes!: [u8; 8 + 8]", "#
                    + r#"n AS "value!: super::super::checked_types::Counted" FROM generate_series(1::bigint, 3) n ORDER BY n"#,
            ))
            .await?;
        require!(
            TYPE_CHECKS.get() == 1,
            "checked the field type once for three rows"
        )?;
        require!(
            rows.len() == 3
                && rows
                    .iter()
                    .zip(1..=3)
                    .all(|(row, n)| row.value == Counted(n) && row.bytes == [0xab; 16]),
            "decoded reordered fields by their checked ordinals"
        )
    }
}

pub(super) async fn check_arrays_and_projection(
    database: &PgProfiledPool,
    owner: &OperationOwner,
) -> Result {
    let read = || PgDecisionRead::within(database, owner.context(), BUDGET, "decision.array");
    let values = [Some(1_i64), None];
    let matched = read()?.fetch_one(decision_query_scalar!(
        r#"SELECT $1::bigint[] IS NOT DISTINCT FROM ARRAY[1::bigint, NULL] AND $2::bigint[] IS NULL AS "matched!""#,
        &values[..], None::<Vec<Option<i64>>>,
    )).await?;
    require!(
        matched,
        "nullable elements and a NULL array survive checked binding"
    )?;
    projection::check(database, owner).await
}
