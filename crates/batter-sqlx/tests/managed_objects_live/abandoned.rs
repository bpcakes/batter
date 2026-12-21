use super::{Fixture, Role, catalog_state};
use crate::support::{Result, require};
use batter_sqlx::managed::{ManagedApplyError, ManagedObject, PublicExecute, Retirement};
use batter_sqlx::verification::{
    Identifier, QualifiedName, RoutineSignature, VerificationPlan, VerificationStatus,
};
use sqlx::{AssertSqlSafe, PgPool};

fn signature(schema: &str, name: &str) -> Result<RoutineSignature> {
    Ok(RoutineSignature::new(schema, name, [])?)
}

fn total(schema: &str, name: &str) -> Result<ManagedObject> {
    Ok(ManagedObject::function(
        signature(schema, name)?,
        format!("CREATE OR REPLACE FUNCTION {schema}.{name}() RETURNS int LANGUAGE sql RETURN 1"),
    )?)
}

fn audit(schema: &str) -> Result<[ManagedObject; 2]> {
    Ok([
        ManagedObject::function(
            signature(schema, "audit_record")?,
            format!(
                "CREATE OR REPLACE FUNCTION {schema}.audit_record() RETURNS trigger
                 LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;"
            ),
        )?,
        ManagedObject::trigger(
            QualifiedName::new(schema, "records")?,
            Identifier::new("records_audit")?,
            format!(
                "CREATE OR REPLACE TRIGGER records_audit AFTER INSERT ON {schema}.records
                 FOR EACH ROW EXECUTE FUNCTION {schema}.audit_record();"
            ),
        )?,
    ])
}

async fn ledger(pool: &PgPool, schema: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT row_to_json(m)::text FROM {schema}.managed_objects m ORDER BY identity"
    )))
    .fetch_all(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_objects_refuse_to_forget_objects_that_still_exist() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        let pool = fixture.pool(Role::Migrator).await?;
        let [routine, trigger] = audit(&schema)?;
        let mut expected = vec![routine.identity().to_owned(), trigger.identity().to_owned()];
        expected.sort_unstable();
        let initial = fixture.objects_with(
            PublicExecute::Revoke,
            [total(&schema, "kept")?, routine, trigger],
            [],
        )?;
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let before = (
            catalog_state(&pool, &schema).await?,
            ledger(&pool, &schema).await?,
        );

        let forgotten =
            fixture.objects_with(PublicExecute::Revoke, [total(&schema, "kept")?], [])?;
        let error = fixture
            .apply(&pool, &forgotten.manifest)
            .await
            .expect_err("live objects must not leave the ledger");
        require!(
            matches!(&error, ManagedApplyError::AbandonedObjects { identities }
                if *identities == expected),
            "apply did not name exactly the abandoned objects",
        )?;
        require!(
            before
                == (
                    catalog_state(&pool, &schema).await?,
                    ledger(&pool, &schema).await?
                ),
            "a refused apply changed state",
        )?;

        let retired = fixture.objects_with(
            PublicExecute::Revoke,
            [total(&schema, "kept")?],
            [
                Retirement::function(signature(&schema, "audit_record")?),
                Retirement::trigger(
                    QualifiedName::new(&schema, "records")?,
                    Identifier::new("records_audit")?,
                ),
            ],
        )?;
        let applied = fixture.apply(&pool, &retired.manifest).await?;
        require!(
            applied.retired() == 2 && !fixture.exists(&pool, "audit_record").await?,
            "retiring the abandoned objects did not drop them",
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_objects_forget_objects_a_migration_dropped_or_released() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        let pool = fixture.pool(Role::Migrator).await?;
        let [routine, trigger] = audit(&schema)?;
        let released = total(&schema, "released")?;
        let released_identity = released.identity().to_owned();
        let initial = fixture.objects_with(
            PublicExecute::Revoke,
            [total(&schema, "kept")?, released, routine, trigger],
            [],
        )?;
        let _ = fixture.apply(&pool, &initial.manifest).await?;

        fixture.add_migration(format!(
            "DROP TRIGGER records_audit ON {schema}.records;
             DROP FUNCTION {schema}.audit_record();
             DELETE FROM {schema}.managed_objects WHERE identity = '{released_identity}'"
        ));
        let remaining =
            fixture.objects_with(PublicExecute::Revoke, [total(&schema, "kept")?], [])?;
        let applied = fixture.apply(&pool, &remaining.manifest).await?;
        require!(
            applied.unchanged() == 1 && applied.retired() == 0,
            "forgetting absent objects changed the remaining entry",
        )?;
        require!(
            fixture.exists(&pool, "released").await? && ledger(&pool, &schema).await?.len() == 2,
            "the released object did not stay installed and unmanaged",
        )?;
        let report = fixture
            .verify(
                &pool,
                VerificationPlan::managed_objects(&remaining.manifest),
            )
            .await?;
        require!(
            report.status() == VerificationStatus::WithinDeclaredPolicy,
            "the remaining manifest did not verify",
        )
    })
    .await
}
