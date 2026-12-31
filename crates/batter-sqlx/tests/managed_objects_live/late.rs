use super::{
    Fixture, Identifier, ManagedObject, PublicExecute, QualifiedName, Retirement, Role,
    RoutineSignature, catalog_state,
};
use crate::{
    managed_objects_fixture::context,
    support::{Result, require},
};
use batter_sqlx::{
    PgLease, PgScopedSql,
    low_level::migrate_and_apply_with_late_triggers_allowing_no_tx_replay,
    managed::{AppliedManagedObjects, ManagedApplyWithError, ManagedObjectManifest},
};
use sqlx::{AssertSqlSafe, PgPool};
use std::time::Duration;

async fn late(
    fixture: &Fixture,
    pool: &PgPool,
    manifest: &ManagedObjectManifest,
    grants: impl AsyncFnOnce(&mut PgScopedSql<'_>) -> std::result::Result<(), sqlx::Error>,
) -> std::result::Result<AppliedManagedObjects, ManagedApplyWithError<sqlx::Error>> {
    let lease = PgLease::acquire(pool, &context()).await.expect("lease");
    tokio::time::timeout(
        Duration::from_secs(30),
        migrate_and_apply_with_late_triggers_allowing_no_tx_replay(
            lease,
            &fixture.migrator_bundle(),
            manifest,
            Duration::from_millis(100),
            |_| true,
            grants,
        ),
    )
    .await
    .expect("bounded late apply")
}

fn changed(fixture: &Fixture) -> Result<ManagedObjectManifest> {
    let s = fixture.schema();
    let mut objects = fixture.standard_objects();
    objects[3] = ManagedObject::trigger(
        QualifiedName::new(s, "records")?,
        Identifier::new("records_touch")?,
        format!(
            "CREATE OR REPLACE TRIGGER records_touch BEFORE INSERT ON {s}.records FOR EACH ROW EXECUTE FUNCTION {s}.stamp('new')"
        ),
    )?;
    objects.push(ManagedObject::function(
        RoutineSignature::new(s, "stamp", [])?,
        format!("CREATE OR REPLACE FUNCTION {s}.stamp() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.note := TG_ARGV[0]; RETURN NEW; END $$"),
    )?);
    Ok(fixture
        .objects_with(PublicExecute::Revoke, objects, [])?
        .manifest)
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_grants_see_old_wiring_new_routine_and_writer_compatible_lock() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema();
        let mut observed = None;
        let result = late(fixture, &pool, &next, async |sql| {
            observed = Some(
                sqlx::query_as::<_, (bool, bool, bool, bool)>(
                    "SELECT bool_or(mode='ShareUpdateExclusiveLock'),
                 bool_or(mode IN ('ShareRowExclusiveLock','AccessExclusiveLock')),
                 (SELECT tgfoid=$2::regprocedure FROM pg_trigger WHERE tgrelid=$1::regclass AND tgname='records_touch'),
                 has_function_privilege($3,$4,'EXECUTE')
                 FROM pg_locks WHERE relation=$1::regclass AND pid=pg_backend_pid() AND granted",
                )
                .bind(format!("{s}.records"))
                .bind(format!("{s}.touch_updated_at()"))
                .bind(fixture.delegate())
                .bind(format!("{s}.stamp()"))
                .fetch_one(sql.executor())
                .await?,
            );
            sqlx::query(AssertSqlSafe(format!("GRANT EXECUTE ON FUNCTION {s}.stamp() TO {}", fixture.delegate())))
                .execute(sql.executor())
                .await?;
            Ok(())
        })
        .await?;
        require!(observed == Some((true, false, true, false)), "unexpected pre-grant state {observed:?}")?;
        require!(result.created_or_replaced() == 2 && result.unchanged() == 3, "wrong change counts")?;
        let note: String = sqlx::query_scalar(AssertSqlSafe(format!("INSERT INTO {s}.records(note) VALUES ('old') RETURNING note")))
            .fetch_one(&pool)
            .await?;
        let granted: bool = sqlx::query_scalar("SELECT has_function_privilege($1,$2,'EXECUTE')")
            .bind(fixture.delegate())
            .bind(format!("{s}.stamp()"))
            .fetch_one(&pool)
            .await?;
        require!(note == "new" && granted, "committed wiring or grant missing")?;
        let replay = late(fixture, &pool, &next, async |_| Ok(())).await?;
        require!(replay.created_or_replaced() == 0 && replay.unchanged() == 5 && replay.retired() == 0, "replay emitted DDL")
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_retirement_keeps_only_dependent_function_until_upgrade() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        let next = fixture.objects_with(
            PublicExecute::Revoke,
            fixture.standard_objects().into_iter().skip(1).take(1),
            [
                Retirement::trigger(QualifiedName::new(s, "records")?, Identifier::new("records_touch")?),
                Retirement::function(RoutineSignature::new(s, "touch_updated_at", [])?),
                Retirement::procedure(RoutineSignature::new(s, "archive_records", [])?),
            ],
        )?;
        let mut seen = None;
        let result = late(fixture, &pool, &next.manifest, async |sql| {
            seen = Some(
                sqlx::query_as::<_, (bool, bool, bool)>(
                    "SELECT to_regprocedure($1) IS NOT NULL, to_regprocedure($2) IS NOT NULL, EXISTS(SELECT FROM pg_trigger WHERE tgrelid=$3::regclass AND tgname='records_touch')",
                )
                .bind(format!("{s}.touch_updated_at()"))
                .bind(format!("{s}.archive_records()"))
                .bind(format!("{s}.records"))
                .fetch_one(sql.executor())
                .await?,
            );
            Ok(())
        })
        .await?;
        require!(seen == Some((true, false, true)), "wrong retirement order {seen:?}")?;
        require!(
            result.retired() == 3 && result.unchanged() == 1 && !fixture.trigger_exists(&pool, "records_touch").await? && !fixture.exists(&pool, "touch_updated_at()").await?,
            "retirement incomplete"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_callback_drift_rolls_back_ledger_routine_and_grant() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema();
        let ledger = fixture.object_rows(&pool).await?;
        let old = catalog_state(&pool, s).await?;
        let result = late(fixture, &pool, &next, async |sql| {
            sqlx::raw_sql(AssertSqlSafe(format!(
                "GRANT EXECUTE ON FUNCTION {s}.touch_updated_at() TO {}; ALTER TABLE {s}.records DISABLE TRIGGER records_touch",
                fixture.delegate()
            )))
            .execute(sql.executor())
            .await?;
            Ok(())
        })
        .await;
        require!(matches!(result, Err(ManagedApplyWithError::ManagedStateChanged)), "trigger drift was not refused: {result:?}")?;
        let granted: bool = sqlx::query_scalar("SELECT has_function_privilege($1,$2,'EXECUTE')")
            .bind(fixture.delegate())
            .bind(format!("{s}.touch_updated_at()"))
            .fetch_one(&pool)
            .await?;
        require!(
            ledger == fixture.object_rows(&pool).await? && !granted && !fixture.exists(&pool, "stamp()").await? && old == catalog_state(&pool, s).await?,
            "failed apply escaped"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_defers_selected_routine_even_with_unchanged_wiring() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        let mut objects = fixture.standard_objects();
        objects[2] = ManagedObject::procedure(
            RoutineSignature::new(s, "archive_records", [])?,
            format!(
                "CREATE OR REPLACE PROCEDURE {s}.archive_records() LANGUAGE sql
                     BEGIN ATOMIC DELETE FROM {s}.records WHERE amount > 0; END;"
            ),
        )?;
        let next = fixture.objects_with(PublicExecute::Revoke, objects, [])?;
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {s}.records(note,amount)
             VALUES ('first',-1),('second',1),('third',0)"
        )))
        .execute(&pool)
        .await?;
        let call = format!("CALL {s}.archive_records()");
        let result = late(fixture, &pool, &next.manifest, async |sql| {
            sqlx::query(AssertSqlSafe(call.clone()))
                .execute(sql.executor())
                .await?;
            Ok(())
        })
        .await?;
        let amounts = format!("SELECT amount FROM {s}.records ORDER BY amount");
        let before: Vec<i64> = sqlx::query_scalar(AssertSqlSafe(amounts.clone()))
            .fetch_all(&pool)
            .await?;
        sqlx::query(AssertSqlSafe(call)).execute(&pool).await?;
        let after: Vec<i64> = sqlx::query_scalar(AssertSqlSafe(amounts))
            .fetch_all(&pool)
            .await?;
        require!(
            before == [0, 1]
                && after == [0]
                && result.created_or_replaced() == 1
                && result.unchanged() == 3,
            "unexpected behavior before or after replacement"
        )
    })
    .await
}
