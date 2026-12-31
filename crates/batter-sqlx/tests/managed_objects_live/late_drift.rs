use super::{
    Fixture, Identifier, ManagedApplyWithError, ManagedObject, PublicExecute, QualifiedName,
    Result, Retirement, Role, RoutineSignature, changed, late, ledger_rows, require,
};
use sqlx::AssertSqlSafe;

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_retirement_appearing_during_routine_setup() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Reader).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        let ledger = ledger_rows(&pool, s).await?;
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TABLE {s}.barrier(x int);
             CREATE TABLE {s}.other (LIKE {s}.records)"
        ))).execute(&pool).await?;
        let mut objects = changed(fixture)?.objects().to_vec();
        // BEGIN ATOMIC resolves the table while creating the function, after
        // reservation but before grants. Holding barrier pins this interval.
        objects.push(ManagedObject::function(
            RoutineSignature::new(s, "gate", [])?,
            format!("CREATE OR REPLACE FUNCTION {s}.gate() RETURNS int
                     LANGUAGE sql BEGIN ATOMIC SELECT x FROM {s}.barrier; END"),
        )?);
        let next = fixture.objects_with(PublicExecute::Revoke, objects, [
            Retirement::trigger(QualifiedName::new(s, "other")?, Identifier::new("other_touch")?)
        ])?;
        let backend = super::super::pid(&pool).await?;
        let mut ddl = blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!("LOCK TABLE {s}.barrier IN ACCESS EXCLUSIVE MODE")))
            .execute(&mut *ddl).await?;
        let mut granted = false;
        let apply = late(fixture, &pool, &next.manifest, async |_| {
            granted = true;
            Ok(())
        });
        let add = async {
            super::super::trigger_drops::wait_for_any_lock_wait(&observer, backend, s, "barrier").await?;
            sqlx::query(AssertSqlSafe(format!(
                "CREATE TRIGGER other_touch BEFORE UPDATE ON {s}.other
                 FOR EACH ROW EXECUTE FUNCTION {s}.touch_updated_at()"
            ))).execute(&mut *ddl).await?;
            ddl.commit().await?;
            Ok::<_, batter_core::BoxError>(())
        };
        let (res, added) = tokio::join!(apply, add);
        added?;
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM pg_trigger WHERE tgrelid=$1::regclass AND tgname='other_touch')"
        ).bind(format!("{s}.other")).fetch_one(&pool).await?;
        require!(matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                 && !granted && present && ledger_rows(&pool, s).await? == ledger
                 && !fixture.exists(&pool,"gate").await?, "unreserved retirement applied")
    }).await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_disabled_clone_of_an_unchanged_root() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TABLE {s}.parent (id int, note text) PARTITION BY LIST (id);
             CREATE TABLE {s}.leaf PARTITION OF {s}.parent FOR VALUES IN (1);
             CREATE TRIGGER unrelated BEFORE UPDATE ON {s}.leaf
                FOR EACH ROW EXECUTE FUNCTION {s}.touch_updated_at();
             ALTER TABLE {s}.leaf DISABLE TRIGGER unrelated"
        )))
        .execute(&pool)
        .await?;
        let base = changed(fixture)?;
        let manifest = |arg: &str| -> Result<_> {
            let mut objects = base.objects().to_vec();
            for (name, value) in [("one", arg), ("two", "two")] {
                objects.push(ManagedObject::trigger(
                    QualifiedName::new(s, "parent")?,
                    Identifier::new(name)?,
                    format!(
                        "CREATE OR REPLACE TRIGGER {name} BEFORE INSERT ON {s}.parent
                        FOR EACH ROW EXECUTE FUNCTION {s}.stamp('{value}')"
                    ),
                )?);
            }
            fixture.objects_with(PublicExecute::Revoke, objects, [])
        };
        let installed = manifest("one")?;
        let _ = late(fixture, &pool, &installed.manifest, async |_| Ok(())).await?;
        let ledger = ledger_rows(&pool, s).await?;
        sqlx::query(AssertSqlSafe(format!(
            "ALTER TABLE {s}.leaf DISABLE TRIGGER two"
        )))
        .execute(&pool)
        .await?;
        let next = manifest("new")?;
        let res = late(fixture, &pool, &next.manifest, async |_| Ok(())).await;
        let note: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO {s}.parent(id) VALUES (1) RETURNING note"
        )))
        .fetch_one(&pool)
        .await?;
        require!(
            matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                && note == "one"
                && ledger_rows(&pool, s).await? == ledger,
            "disabled managed clone certified or sibling replacement escaped rollback"
        )
    })
    .await
}
