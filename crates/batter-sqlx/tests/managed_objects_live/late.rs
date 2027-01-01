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

#[path = "late_callback.rs"]
mod callback;
#[path = "late_drift.rs"]
mod drift;
#[path = "late_session.rs"]
mod session;
#[path = "late_wiring.rs"]
mod wiring;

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
        require!(observed == Some((true, false, true, false)), "unexpected pre-grant state")?;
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
        require!(seen == Some((true, false, true)), "wrong retirement order")?;
        require!(
            result.retired() == 3 && result.unchanged() == 1 && !fixture.trigger_exists(&pool, "records_touch").await? && !fixture.exists(&pool, "touch_updated_at").await?,
            "retirement incomplete"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_callback_drift_preserves_ledger_and_rolls_back_routine_and_grant() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema();
        let ledger = ledger_rows(&pool,s).await?;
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
        require!(matches!(result, Err(ManagedApplyWithError::ManagedStateChanged)), "expected ManagedStateChanged on trigger drift")?;
        let granted: bool = sqlx::query_scalar("SELECT has_function_privilege($1,$2,'EXECUTE')")
            .bind(fixture.delegate())
            .bind(format!("{s}.touch_updated_at()"))
            .fetch_one(&pool)
            .await?;
        require!(
            ledger == ledger_rows(&pool,s).await? && !granted && !fixture.exists(&pool, "stamp").await? && old == catalog_state(&pool, s).await?,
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

async fn ledger_rows(pool: &PgPool, s: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT row_to_json(m)::text FROM {s}.managed_objects m ORDER BY identity"
    )))
    .fetch_all(pool)
    .await?)
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_early_revoke_cannot_certify_the_wrong_overload() -> Result {
    Fixture::run(async |fixture| {
        let pool=fixture.pool(Role::Migrator).await?;
        let initial=fixture.objects(PublicExecute::Unmanaged);
        let _=fixture.apply(&pool,&initial.manifest).await?;
        let s=fixture.schema();
        let old=catalog_state(&pool,s).await?;
        let id=RoutineSignature::new(s,"record_total",[super::RoutineType::new("pg_catalog","int8")?])?;
        let mut objects=fixture.standard_objects();
        objects[1]=ManagedObject::function(id.clone(), format!(
            "CREATE OR REPLACE FUNCTION {s}.record_total(amount integer)
                 RETURNS bigint LANGUAGE sql STABLE AS $$ SELECT amount::bigint $$;"
        ))?;
        let next=fixture.objects_with(PublicExecute::Revoke,objects,[])?;
        let result=late(fixture,&pool,&next.manifest,async |_|Ok(())).await;
        require!(matches!(result,Err(ManagedApplyWithError::Apply(super::ManagedApplyError::IdentityMismatch{identity})) if identity==id.as_str()),"early revoke hid the wrong overload")?;
        require!(old==catalog_state(&pool,s).await?,"wrong overload or ACL escaped rollback")
    }).await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_refuses_abandonment_before_a_callback_can_hide_it() -> Result {
    Fixture::run(async |fixture| {
        let pool=fixture.pool(Role::Migrator).await?;
        let initial=fixture.objects(PublicExecute::Revoke);
        let _=fixture.apply(&pool,&initial.manifest).await?;
        let mut objects=fixture.standard_objects();
        objects.remove(2);
        let next=fixture.objects_with(PublicExecute::Revoke,objects,[])?;
        let mut called=false;
        let result=late(fixture,&pool,&next.manifest,async |_|{called=true;Ok(())}).await;
        require!(!called && matches!(result,Err(ManagedApplyWithError::Apply(super::ManagedApplyError::AbandonedObjects{identities})) if identities.len()==1 && identities[0].contains("archive_records")), "abandoned procedure reached callback")
    }).await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_waits_for_one_upgrade_without_blocking_a_writer_on_the_first() -> Result {
    Fixture::run(async |fixture| {
        let pool=fixture.pool(Role::Migrator).await?;
        let blocker=fixture.pool(Role::Migrator).await?;
        let observer=fixture.pool(Role::Reader).await?;
        let initial=fixture.objects(PublicExecute::Revoke);
        let _=fixture.apply(&pool,&initial.manifest).await?;
        let s=fixture.schema();
        sqlx::query(AssertSqlSafe(format!("CREATE TABLE {s}.another (LIKE {s}.records INCLUDING DEFAULTS)"))).execute(&pool).await?;
        let mut objects=changed(fixture)?.objects().to_vec();
        objects.push(ManagedObject::trigger(QualifiedName::new(s,"another")?,Identifier::new("touch")?,format!(
            "CREATE OR REPLACE TRIGGER touch BEFORE INSERT ON {s}.another FOR EACH ROW EXECUTE FUNCTION {s}.stamp('first')"
        ))?);
        let next=fixture.objects_with(PublicExecute::Revoke,objects,[])?;
        let backend=super::pid(&pool).await?;
        let mut writer=blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!("INSERT INTO {s}.records(note) VALUES ('held')"))).execute(&mut *writer).await?;
        let apply=late(fixture,&pool,&next.manifest,async |_|Ok(()));
        let other=async {
            super::trigger_drops::wait_for_any_lock_wait(&observer,backend,s,"records").await?;
            super::trigger_lock_order::concurrent_write(&mut writer,
                format!("LOCK TABLE {s}.another IN ROW EXCLUSIVE MODE NOWAIT")).await?;
            sqlx::query(AssertSqlSafe(format!("INSERT INTO {s}.another(id,note) VALUES (1,'during')"))).execute(&mut *writer).await?;
            writer.commit().await?;
            Ok::<_,batter_core::BoxError>(())
        };
        let (applied,write)=tokio::join!(apply,other);
        write?;
        require!(applied?.created_or_replaced()==3,"expected two triggers and stamp")
    }).await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_parent_overwriting_a_declared_child_after_grants() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TABLE {s}.z_parent(id int) PARTITION BY LIST(id);
             CREATE TABLE {s}.a_child PARTITION OF {s}.z_parent FOR VALUES IN (1)"
        )))
        .execute(&pool)
        .await?;
        let ledger = ledger_rows(&pool, s).await?;
        let old = catalog_state(&pool, s).await?;
        let mut objects = changed(fixture)?.objects().to_vec();
        for table in ["z_parent", "a_child"] {
            objects.push(ManagedObject::trigger(
                QualifiedName::new(s, table)?,
                Identifier::new("log_insert")?,
                format!(
                    "CREATE OR REPLACE TRIGGER log_insert AFTER INSERT ON {s}.{table}
                    FOR EACH ROW EXECUTE FUNCTION {s}.stamp('{table}')"
                ),
            )?);
        }
        let next = fixture.objects_with(PublicExecute::Revoke, objects, [])?;
        let mut ran = false;
        let result = late(fixture, &pool, &next.manifest, async |sql| {
            sqlx::query(AssertSqlSafe(format!(
                "GRANT EXECUTE ON FUNCTION {s}.touch_updated_at() TO {}",
                fixture.delegate()
            )))
            .execute(sql.executor())
            .await?;
            ran = true;
            Ok(())
        })
        .await;
        require!(
            ran && matches!(result, Err(ManagedApplyWithError::ManagedStateChanged)),
            "expected post-grant wiring rejection"
        )?;
        require!(
            ledger_rows(&pool, s).await? == ledger && old == catalog_state(&pool, s).await?,
            "grant, wiring, routine or ledger escaped rollback"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_retirement_preserves_predicate_dependency_until_drop() -> Result {
    Fixture::run(async |fixture| {
        let pool=fixture.pool(Role::Migrator).await?;
        let s=fixture.schema();
        let mut objects=fixture.standard_objects();
        let id=RoutineSignature::new(s,"matches",[])?;
        objects.push(ManagedObject::function(id.clone(),format!(
            "CREATE OR REPLACE FUNCTION {s}.matches() RETURNS bool LANGUAGE sql AS $$ SELECT true $$"
        ))?);
        objects[3]=ManagedObject::trigger(QualifiedName::new(s,"records")?,Identifier::new("records_touch")?,format!(
            "CREATE OR REPLACE TRIGGER records_touch BEFORE UPDATE ON {s}.records
             FOR EACH ROW WHEN ({s}.matches()) EXECUTE FUNCTION {s}.touch_updated_at()"
        ))?;
        let initial=fixture.objects_with(PublicExecute::Revoke,objects,[])?;
        let _=fixture.apply(&pool,&initial.manifest).await?;
        let next=fixture.objects_with(PublicExecute::Revoke,fixture.standard_objects().into_iter().take(3),[
            Retirement::trigger(QualifiedName::new(s,"records")?,Identifier::new("records_touch")?),Retirement::function(id)
        ])?;
        let result=late(fixture,&pool,&next.manifest,async |_|Ok(())).await?;
        require!(result.retired()==2 && !fixture.exists(&pool,"matches").await? && !fixture.trigger_exists(&pool,"records_touch").await?, "predicate or trigger survived retirement")
    }).await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_retirement_preserves_indirect_predicate_dependency() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let s = fixture.schema();
        let mut objects = fixture.standard_objects();
        let helper = RoutineSignature::new(s, "z_helper", [])?;
        let predicate = RoutineSignature::new(s, "matches", [])?;
        objects.push(ManagedObject::function(
            helper.clone(),
            format!(
                "CREATE OR REPLACE FUNCTION {s}.z_helper() RETURNS bool LANGUAGE sql RETURN true"
            ),
        )?);
        // SQL bodies bind when created. Install the helper before its caller,
        // which sorts first in the retirement list.
        let first = fixture.objects_with(PublicExecute::Revoke, objects.clone(), [])?;
        let _ = fixture.apply(&pool, &first.manifest).await?;
        objects.push(ManagedObject::function(
            predicate.clone(),
            format!(
                "CREATE OR REPLACE FUNCTION {s}.matches() RETURNS bool
                 LANGUAGE sql BEGIN ATOMIC SELECT {s}.z_helper(); END"
            ),
        )?);
        objects[3] = ManagedObject::trigger(
            QualifiedName::new(s, "records")?,
            Identifier::new("records_touch")?,
            format!(
                "CREATE OR REPLACE TRIGGER records_touch BEFORE UPDATE ON {s}.records
                 FOR EACH ROW WHEN ({s}.matches()) EXECUTE FUNCTION {s}.touch_updated_at()"
            ),
        )?;
        let initial = fixture.objects_with(PublicExecute::Revoke, objects, [])?;
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = fixture.objects_with(
            PublicExecute::Revoke,
            fixture.standard_objects().into_iter().take(3),
            [
                Retirement::trigger(
                    QualifiedName::new(s, "records")?,
                    Identifier::new("records_touch")?,
                ),
                Retirement::function(predicate),
                Retirement::function(helper),
            ],
        )?;
        let mut callable = false;
        let result = late(fixture, &pool, &next.manifest, async |sql| {
            callable = sqlx::query_scalar(AssertSqlSafe(format!("SELECT {s}.matches()")))
                .fetch_one(sql.executor())
                .await?;
            Ok(())
        })
        .await?;
        require!(
            callable
                && result.retired() == 3
                && !fixture.exists(&pool, "matches").await?
                && !fixture.exists(&pool, "z_helper").await?
                && !fixture.trigger_exists(&pool, "records_touch").await?,
            "predicate chain lost during grants or survived retirement"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_reserves_parent_and_partitions_then_commits_on_both_leaves() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TABLE {s}.parent(id int, note text) PARTITION BY LIST(id);
             CREATE TABLE {s}.first_leaf PARTITION OF {s}.parent FOR VALUES IN (1);
             CREATE TABLE {s}.second_leaf PARTITION OF {s}.parent FOR VALUES IN (2)"
        )))
        .execute(&pool)
        .await?;
        let mut objects = changed(fixture)?.objects().to_vec();
        objects.push(ManagedObject::trigger(
            QualifiedName::new(s, "parent")?,
            Identifier::new("stamp_note")?,
            format!(
                "CREATE OR REPLACE TRIGGER stamp_note BEFORE INSERT ON {s}.parent
                 FOR EACH ROW EXECUTE FUNCTION {s}.stamp('routed')"
            ),
        )?);
        let next = fixture.objects_with(PublicExecute::Revoke, objects, [])?;
        let mut locks = Vec::new();
        let result = late(fixture, &pool, &next.manifest, async |sql| {
            locks = sqlx::query_as::<_, (String, String)>(
                "SELECT c.relname::text, l.mode FROM pg_locks l JOIN pg_class c ON c.oid=l.relation
                 WHERE l.pid=pg_backend_pid() AND l.granted AND c.relnamespace=$1::regnamespace
                   AND c.relname IN ('first_leaf','parent','second_leaf')
                   AND l.mode NOT IN ('AccessShareLock','RowShareLock','RowExclusiveLock')
                 ORDER BY 1,2",
            )
            .bind(s)
            .fetch_all(sql.executor())
            .await?;
            Ok(())
        })
        .await?;
        let observed: Vec<_> = locks
            .iter()
            .map(|(table, mode)| (table.as_str(), mode.as_str()))
            .collect();
        require!(
            observed
                == [
                    ("first_leaf", "ShareUpdateExclusiveLock"),
                    ("parent", "ShareUpdateExclusiveLock"),
                    ("second_leaf", "ShareUpdateExclusiveLock")
                ],
            "missing reservation or premature lock"
        )?;
        let rows: Vec<(i32, String)> = sqlx::query_as(AssertSqlSafe(format!(
            "WITH inserted AS (INSERT INTO {s}.parent(id) VALUES (1),(2) RETURNING id, note)
             SELECT * FROM inserted ORDER BY id"
        )))
        .fetch_all(&pool)
        .await?;
        require!(
            result.created_or_replaced() == 3
                && rows == [(1, "routed".into()), (2, "routed".into())],
            "parent trigger did not reach both leaves"
        )
    })
    .await
}

fn with_other(fixture: &Fixture, mut objects: Vec<ManagedObject>) -> Result<ManagedObjectManifest> {
    let s = fixture.schema();
    objects.push(ManagedObject::trigger(
        QualifiedName::new(s, "other")?,
        Identifier::new("other_touch")?,
        format!(
            "CREATE OR REPLACE TRIGGER other_touch BEFORE UPDATE ON {s}.other
             FOR EACH ROW EXECUTE FUNCTION {s}.touch_updated_at()"
        ),
    )?);
    Ok(fixture
        .objects_with(PublicExecute::Revoke, objects, [])?
        .manifest)
}

async fn other_table(fixture: &Fixture, pool: &PgPool) -> Result<ManagedObjectManifest> {
    let s = fixture.schema();
    let first = fixture.objects(PublicExecute::Revoke);
    let _ = fixture.apply(pool, &first.manifest).await?;
    sqlx::query(AssertSqlSafe(format!(
        "CREATE TABLE {s}.other (LIKE {s}.records)"
    )))
    .execute(pool)
    .await?;
    let initial = with_other(fixture, fixture.standard_objects())?;
    let _ = fixture.apply(pool, &initial).await?;
    with_other(fixture, changed(fixture)?.objects().to_vec())
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_replan_rejects_a_new_target_before_grants() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Reader).await?;
        let next = other_table(fixture, &pool).await?;
        let s = fixture.schema();
        let ledger = ledger_rows(&pool, s).await?;
        let backend = super::pid(&pool).await?;
        let mut ddl = blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!(
            "LOCK TABLE {s}.records IN SHARE UPDATE EXCLUSIVE MODE"
        )))
        .execute(&mut *ddl)
        .await?;
        let mut ran = false;
        let apply = late(fixture, &pool, &next, async |_| {
            ran = true;
            Ok(())
        });
        let remove = async {
            super::trigger_drops::wait_for_any_lock_wait(&observer, backend, s, "records").await?;
            sqlx::query(AssertSqlSafe(format!(
                "DROP TRIGGER other_touch ON {s}.other"
            )))
            .execute(&mut *ddl)
            .await?;
            ddl.commit().await?;
            Ok::<_, batter_core::BoxError>(())
        };
        let (result, removed) = tokio::join!(apply, remove);
        removed?;
        require!(
            !ran && matches!(result, Err(ManagedApplyWithError::ManagedStateChanged))
                && ledger_rows(&pool, s).await? == ledger,
            "a newly required table must refuse before grants without inventing an object identity"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_accepts_unrelated_ddl_on_an_unchanged_table() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let other = fixture.pool(Role::Migrator).await?;
        let next = other_table(fixture, &pool).await?;
        let s = fixture.schema();
        let applied = late(fixture, &pool, &next, async |_| {
            sqlx::query(AssertSqlSafe(format!(
                "CREATE TRIGGER unrelated BEFORE UPDATE ON {s}.other
                 FOR EACH ROW EXECUTE FUNCTION {s}.touch_updated_at()"
            )))
            .execute(&other)
            .await?;
            Ok(())
        })
        .await?;
        let triggers: Vec<String> = sqlx::query_scalar(
            "SELECT tgname::text FROM pg_trigger WHERE tgrelid=$1::regclass ORDER BY 1",
        )
        .bind(format!("{s}.other"))
        .fetch_all(&pool)
        .await?;
        require!(
            triggers == ["other_touch", "unrelated"]
                && applied.created_or_replaced() == 2
                && applied.unchanged() == 4,
            "unrelated DDL or managed change lost"
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_flush_detects_deferred_enabled_drift_before_recording() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let next = changed(fixture)?;
        let s = fixture.schema().to_owned();
        let migrator = fixture.migrator().to_owned();
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TRIGGER unmanaged BEFORE UPDATE ON {s}.records
                FOR EACH ROW EXECUTE FUNCTION {s}.touch_updated_at();
             CREATE TABLE {s}.queued(id int);
             CREATE FUNCTION {s}.disable_later() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               IF (SELECT release_revision FROM {s}.managed_objects WHERE identity='manifest') <> 1
                  OR NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid='{s}.records'::regclass
                    AND tgname='records_touch' AND tgfoid='{s}.stamp()'::regprocedure)
               THEN RAISE EXCEPTION 'flush outside wiring-to-record window'; END IF;
               ALTER TABLE {s}.records DISABLE TRIGGER unmanaged;
               RETURN NULL;
             END $$;
             CREATE CONSTRAINT TRIGGER queued_check AFTER INSERT ON {s}.queued
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {s}.disable_later()"
        )))
        .execute(&pool)
        .await?;
        // Callback events are flushed by protected_work. Queue a separate
        // deferred event at trigger installation to exercise the final flush.
        // Dropping the fixture schema cascades to its event trigger.
        fixture
            .admin(&format!(
                "CREATE FUNCTION {s}.queue_check() RETURNS event_trigger LANGUAGE plpgsql AS $$
             BEGIN
               IF current_user = '{migrator}' THEN
                 SET CONSTRAINTS ALL DEFERRED;
                 INSERT INTO {s}.queued VALUES (1);
               END IF;
             END $$;
             CREATE EVENT TRIGGER {s}_queue ON ddl_command_end WHEN TAG IN ('CREATE TRIGGER')
             EXECUTE FUNCTION {s}.queue_check()"
            ))
            .await?;
        let ledger = ledger_rows(&pool, &s).await?;
        let result = late(fixture, &pool, &next, async |_| Ok(())).await;
        let restored: (String, i64) = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT tgenabled::text, (SELECT count(*) FROM {s}.queued) FROM pg_trigger
             WHERE tgrelid='{s}.records'::regclass AND tgname='unmanaged'"
        )))
        .fetch_one(&pool)
        .await?;
        require!(
            matches!(result, Err(ManagedApplyWithError::ManagedStateChanged))
                && restored == ("O".into(), 0)
                && ledger_rows(&pool, &s).await? == ledger
                && !fixture.exists(&pool, "stamp").await?,
            "deferred drift must abort and roll back before recording the new revision"
        )
    })
    .await
}
