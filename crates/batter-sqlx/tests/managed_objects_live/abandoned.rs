use super::{Fixture, Role, catalog_state, pid};
use crate::support::{Result, require};
use batter_sqlx::managed::{
    ManagedApplyError, ManagedObject, ManagedReleaseError, PublicExecute, Retirement,
};
use batter_sqlx::verification::{
    Identifier, QualifiedName, RoutineSignature, VerificationPlan, VerificationStatus,
};
use sqlx::{AssertSqlSafe, PgPool};

fn signature(schema: &str, name: &str) -> Result<RoutineSignature> {
    Ok(RoutineSignature::new(schema, name, [])?)
}

fn total(schema: &str, name: &str, value: i32) -> Result<ManagedObject> {
    Ok(ManagedObject::function(
        signature(schema, name)?,
        format!(
            "CREATE OR REPLACE FUNCTION {schema}.{name}() RETURNS int LANGUAGE sql RETURN {value}"
        ),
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
            [total(&schema, "kept", 1)?, routine, trigger],
            [],
        )?;
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let before = (
            catalog_state(&pool, &schema).await?,
            ledger(&pool, &schema).await?,
        );

        let failing_pid = pid(&pool).await?;
        // Include a real body edit to `kept` so rollback of pending DDL is exercised.
        let forgotten =
            fixture.objects_with(PublicExecute::Revoke, [total(&schema, "kept", 2)?], [])?;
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
            pid(&pool).await? != failing_pid,
            "abandoned-object refusal returned its session to the pool",
        )?;
        let kept_value: i32 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT {schema}.kept()")))
            .fetch_one(&pool)
            .await?;
        require!(
            kept_value == 1
                && before
                    == (
                        catalog_state(&pool, &schema).await?,
                        ledger(&pool, &schema).await?
                    ),
            "a refused apply changed state",
        )?;

        let retired = fixture.objects_with(
            PublicExecute::Revoke,
            [total(&schema, "kept", 1)?],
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
        )?;

        // A corrupted undeclared ledger row must fail closed as InvalidLedger
        // instead of being silently forgotten or echoed verbatim in AbandonedObjects.
        fixture
            .admin(&format!(
                "INSERT INTO {schema}.managed_objects
                 (identity, kind, source_checksum, rendered_checksum, applied_at, release_revision)
                 VALUES ('\"{schema}\".\"kept\"(broken', 'function', '\\x00', '\\x00', now(), 1)"
            ))
            .await?;
        let corrupt =
            fixture.objects_with(PublicExecute::Revoke, [total(&schema, "kept", 1)?], [])?;
        let error = fixture
            .apply(&pool, &corrupt.manifest)
            .await
            .expect_err("corrupted undeclared ledger row must be refused");
        require!(
            matches!(
                error,
                ManagedApplyError::Release(ManagedReleaseError::InvalidLedger)
            ),
            "corrupted undeclared ledger row did not return InvalidLedger",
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
        let released = total(&schema, "released", 1)?;
        let released_identity = released.identity().to_owned();
        let initial = fixture.objects_with(
            PublicExecute::Revoke,
            [total(&schema, "kept", 1)?, released, routine, trigger],
            [],
        )?;
        let _ = fixture.apply(&pool, &initial.manifest).await?;

        fixture.add_migration(format!(
            "DROP TRIGGER records_audit ON {schema}.records;
             DROP FUNCTION {schema}.audit_record();
             DO $$ BEGIN
                 IF to_regclass('{schema}.managed_objects') IS NOT NULL THEN
                     DELETE FROM {schema}.managed_objects WHERE identity = '{released_identity}';
                 END IF;
             END $$;"
        ));
        let remaining =
            fixture.objects_with(PublicExecute::Revoke, [total(&schema, "kept", 1)?], [])?;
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

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_objects_promote_partition_trigger_and_survive_fresh_release_migration() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        let pool = fixture.pool(Role::Migrator).await?;
        fixture.add_migration(format!(
            "CREATE TABLE {schema}.parted (id bigint NOT NULL, region text NOT NULL)
                 PARTITION BY LIST (region);
             CREATE TABLE {schema}.parted_east PARTITION OF {schema}.parted
                 FOR VALUES IN ('east');
             DO $$ BEGIN
                 IF to_regclass('{schema}.managed_objects') IS NOT NULL THEN
                     DELETE FROM {schema}.managed_objects WHERE identity = '\"{schema}\".\"legacy\"()';
                 END IF;
             END $$;"
        ));
        let [routine, _] = audit(&schema)?;
        let child_trigger = ManagedObject::trigger(
            QualifiedName::new(&schema, "parted_east")?,
            Identifier::new("parted_audit")?,
            format!(
                "CREATE OR REPLACE TRIGGER parted_audit AFTER INSERT ON {schema}.parted_east
                 FOR EACH ROW EXECUTE FUNCTION {schema}.audit_record();"
            ),
        )?;
        let initial = fixture.objects_with(
            PublicExecute::Revoke,
            [routine.clone(), child_trigger],
            [],
        )?;
        let _ = fixture.apply(&pool, &initial.manifest).await?;

        // Promote from partition trigger to parent trigger: migration drops the
        // old standalone partition trigger, and the new manifest installs the
        // parent trigger (which PostgreSQL clones onto parted_east).
        fixture.add_migration(format!(
            "DROP TRIGGER parted_audit ON {schema}.parted_east;"
        ));
        let parent_trigger = ManagedObject::trigger(
            QualifiedName::new(&schema, "parted")?,
            Identifier::new("parted_audit")?,
            format!(
                "CREATE OR REPLACE TRIGGER parted_audit AFTER INSERT ON {schema}.parted
                 FOR EACH ROW EXECUTE FUNCTION {schema}.audit_record();"
            ),
        )?;
        let promoted = fixture.objects_with(
            PublicExecute::Revoke,
            [routine, parent_trigger],
            [],
        )?;
        let applied = fixture.apply(&pool, &promoted.manifest).await?;
        require!(
            applied.created_or_replaced() == 1 && applied.retired() == 0,
            "partition-to-parent trigger promotion was unexpectedly refused",
        )?;
        let report = fixture
            .verify(&pool, VerificationPlan::managed_objects(&promoted.manifest))
            .await?;
        require!(
            report.status() == VerificationStatus::WithinDeclaredPolicy,
            "promoted parent trigger did not verify within policy",
        )
    })
    .await
}
