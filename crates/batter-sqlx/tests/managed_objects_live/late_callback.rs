use super::{
    Fixture, Identifier, ManagedApplyWithError, ManagedObject, ManagedObjectManifest,
    PublicExecute, QualifiedName, Role, RoutineSignature, catalog_state, changed, late,
    ledger_rows,
};
use crate::{
    managed_objects_fixture::context,
    support::{Result, require},
};
use batter_sqlx::{
    PgLease, PgScopedSql, low_level::migrate_and_apply_with_late_triggers_allowing_no_tx_replay,
};
use sqlx::{AssertSqlSafe, PgPool};
use std::time::{Duration, Instant};

async fn with_second_table(fixture: &Fixture, pool: &PgPool) -> Result<ManagedObjectManifest> {
    let s = fixture.schema();
    sqlx::query(AssertSqlSafe(format!(
        "CREATE TABLE {s}.another (LIKE {s}.records INCLUDING DEFAULTS)"
    )))
    .execute(pool)
    .await?;
    let mut objects = changed(fixture)?.objects().to_vec();
    objects.push(ManagedObject::trigger(
        QualifiedName::new(s, "another")?,
        Identifier::new("touch")?,
        format!(
            "CREATE OR REPLACE TRIGGER touch BEFORE INSERT ON {s}.another FOR EACH ROW EXECUTE FUNCTION {s}.stamp('first')"
        ),
    )?);
    Ok(fixture
        .objects_with(PublicExecute::Revoke, objects, [])?
        .manifest)
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_refuses_a_table_lock_taken_by_the_callback() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema();
        let ledger = ledger_rows(&pool, s).await?;
        let old = catalog_state(&pool, s).await?;
        let lock = format!("LOCK TABLE {s}.records IN SHARE MODE");
        let result = late(fixture, &pool, &next, async |sql| {
            sqlx::query(AssertSqlSafe(lock))
                .execute(sql.executor())
                .await?;
            Ok(())
        })
        .await;
        require!(
            matches!(result, Err(ManagedApplyWithError::ManagedStateChanged)),
            "a callback's table lock must be refused"
        )?;
        require!(
            ledger_rows(&pool, s).await? == ledger && old == catalog_state(&pool, s).await?,
            "a refused apply must change nothing"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_upgrade_holds_no_strong_lock_while_it_waits_for_a_later_table() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Reader).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = with_second_table(fixture, &pool).await?;
        let s = fixture.schema();
        let backend = super::super::pid(&pool).await?;
        let mut writer = blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {s}.another(id,note) VALUES (1,'held')"
        )))
        .execute(&mut *writer)
        .await?;
        let apply = late(fixture, &pool, &next, async |_| Ok(()));
        let other = async {
            super::super::trigger_drops::wait_for_any_lock_wait(&observer, backend, s, "another")
                .await?;
            // The trigger DDL of `records` runs first: an upgrade that left the
            // strong lock to the DDL would still hold it on `records` here.
            super::super::trigger_lock_order::concurrent_write(
                &mut writer,
                format!("LOCK TABLE {s}.records IN ROW EXCLUSIVE MODE NOWAIT"),
            )
            .await?;
            writer.commit().await?;
            Ok::<_, batter_core::BoxError>(())
        };
        let (applied, write) = tokio::join!(apply, other);
        write?;
        require!(
            applied?.created_or_replaced() == 3,
            "expected two triggers and stamp"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_pauses_for_the_retry_interval_after_a_refused_upgrade() -> Result {
    const INTERVAL: Duration = Duration::from_secs(2);
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema();
        let mut writer = blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {s}.records(note) VALUES ('held')"
        )))
        .execute(&mut *writer)
        .await?;
        let (upgrading, started) = tokio::sync::oneshot::channel();
        let lease = PgLease::acquire(&pool, &context()).await?;
        let migrator = fixture.migrator_bundle();
        let apply = tokio::time::timeout(
            Duration::from_secs(30),
            migrate_and_apply_with_late_triggers_allowing_no_tx_replay(
                lease,
                &migrator,
                &next,
                INTERVAL,
                |_| true,
                async |_: &mut PgScopedSql<'_>| -> std::result::Result<(), sqlx::Error> {
                    let _unused = upgrading.send(Instant::now());
                    Ok(())
                },
            ),
        );
        let release = async {
            let started: Instant = started.await?;
            // Held past the first attempt and released well inside the pause.
            tokio::time::sleep(Duration::from_millis(500)).await;
            writer.commit().await?;
            Ok::<_, batter_core::BoxError>(started)
        };
        let (applied, released) = tokio::join!(apply, release);
        let started = released?;
        let _ = applied??;
        require!(
            started.elapsed() >= INTERVAL,
            "the refused upgrade was retried without the pause"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_checks_deferred_bodies_after_a_callback_turns_checks_off() -> Result {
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
                     AS $$ DELETE FROM {s}.no_such_table $$"
            ),
        )?;
        let next = fixture.objects_with(PublicExecute::Revoke, objects, [])?;
        let ledger = ledger_rows(&pool, s).await?;
        let old = catalog_state(&pool, s).await?;
        let mut ran = false;
        let result = late(fixture, &pool, &next.manifest, async |sql| {
            sqlx::query("SET LOCAL check_function_bodies = off")
                .execute(sql.executor())
                .await?;
            ran = true;
            Ok(())
        })
        .await;
        require!(
            ran && result.is_err(),
            "a deferred routine with a missing table must be refused"
        )?;
        require!(
            ledger_rows(&pool, s).await? == ledger && old == catalog_state(&pool, s).await?,
            "a refused apply must change nothing"
        )
    })
    .await
}
