use super::{
    Fixture, Identifier, ManagedApplyWithError, ManagedObject, PublicExecute, QualifiedName,
    Result, Role, RoutineSignature, changed, late, ledger_rows, require,
};
use sqlx::AssertSqlSafe;

// A disposable foreign data wrapper and server, dropped after `body` whatever it returns.
async fn with_server(
    fixture: &mut Fixture,
    body: impl AsyncFnOnce(&Fixture, &str) -> Result,
) -> Result {
    let schema = fixture.schema().to_owned();
    let (wrapper, server) = (format!("{schema}_fdw"), format!("{schema}_srv"));
    fixture
        .admin(&format!(
            "CREATE FOREIGN DATA WRAPPER {wrapper};
             CREATE SERVER {server} FOREIGN DATA WRAPPER {wrapper};
             GRANT USAGE ON FOREIGN SERVER {server} TO PUBLIC"
        ))
        .await?;
    let outcome = body(fixture, &server).await;
    let cleanup = fixture
        .admin(&format!(
            "DROP SERVER {server} CASCADE; DROP FOREIGN DATA WRAPPER {wrapper} CASCADE"
        ))
        .await;
    outcome.and(cleanup)
}

fn parent_trigger(s: &str, table: &str) -> Result<ManagedObject> {
    Ok(ManagedObject::trigger(
        QualifiedName::new(s, table)?,
        Identifier::new("log_insert")?,
        format!(
            "CREATE OR REPLACE TRIGGER log_insert AFTER INSERT ON {s}.{table}
            FOR EACH ROW EXECUTE FUNCTION {s}.stamp('{table}')"
        ),
    )?)
}

// PostgreSQL replaces a same-named trigger on a partition with the parent's
// clone; the lock plan lists no foreign tables, so the check must not rely on it.
#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_parent_overwriting_a_declared_foreign_child() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        with_server(fixture, async |fixture, server| {
            let s = fixture.schema();
            sqlx::raw_sql(AssertSqlSafe(format!(
                "CREATE TABLE {s}.z_parent(id int) PARTITION BY LIST(id);
                 CREATE FOREIGN TABLE {s}.a_child PARTITION OF {s}.z_parent
                    FOR VALUES IN (1) SERVER {server}"
            )))
            .execute(&pool)
            .await?;
            let ledger = ledger_rows(&pool, s).await?;
            let mut objects = changed(fixture)?.objects().to_vec();
            for table in ["z_parent", "a_child"] {
                objects.push(parent_trigger(s, table)?);
            }
            let next = fixture.objects_with(PublicExecute::Revoke, objects, [])?;
            let res = late(fixture, &pool, &next.manifest, async |_| Ok(())).await;
            require!(
                matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                    && ledger_rows(&pool, s).await? == ledger,
                "certified a declared foreign child overwritten by its parent"
            )
        })
        .await
    })
    .await
}

// The child's own trigger is not declared: only the parent's new trigger is.
#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_a_new_parent_trigger_absorbing_a_foreign_childs() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        with_server(fixture, async |fixture, server| {
            let s = fixture.schema();
            sqlx::raw_sql(AssertSqlSafe(format!(
                "CREATE TABLE {s}.z_parent(id int) PARTITION BY LIST(id);
                 CREATE FOREIGN TABLE {s}.a_child PARTITION OF {s}.z_parent
                    FOR VALUES IN (1) SERVER {server};
                 CREATE TRIGGER log_insert AFTER INSERT ON {s}.a_child
                    FOR EACH ROW EXECUTE FUNCTION {s}.touch_updated_at()"
            )))
            .execute(&pool)
            .await?;
            let ledger = ledger_rows(&pool, s).await?;
            let mut objects = changed(fixture)?.objects().to_vec();
            objects.push(parent_trigger(s, "z_parent")?);
            let next = fixture.objects_with(PublicExecute::Revoke, objects, [])?;
            let res = late(fixture, &pool, &next.manifest, async |_| Ok(())).await;
            let child: (i64, String) = sqlx::query_as(
                "SELECT tgparentid::bigint, tgfoid::regproc::text FROM pg_trigger
                 WHERE tgrelid=$1::regclass AND tgname='log_insert'",
            )
            .bind(format!("{s}.a_child"))
            .fetch_one(&pool)
            .await?;
            require!(
                matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                    && child.0 == 0
                    && child.1.ends_with("touch_updated_at")
                    && ledger_rows(&pool, s).await? == ledger,
                "a new parent trigger silently replaced a foreign partition's trigger"
            )
        })
        .await
    })
    .await
}

// Apply already holds ACCESS EXCLUSIVE on its ledger; that is not a callback's lock.
#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_replaces_a_managed_trigger_on_the_ledger() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let s = fixture.schema();
        let manifest = |arg: &str| -> Result<_> {
            let mut objects = changed(fixture)?.objects().to_vec();
            objects.push(ManagedObject::function(
                RoutineSignature::new(s, "ledger_noop", [])?,
                format!(
                    "CREATE OR REPLACE FUNCTION {s}.ledger_noop() RETURNS trigger
                     LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$"
                ),
            )?);
            objects.push(ManagedObject::trigger(
                QualifiedName::new(s, "managed_objects")?,
                Identifier::new("audit")?,
                format!(
                    "CREATE OR REPLACE TRIGGER audit AFTER UPDATE ON {s}.managed_objects
                     FOR EACH STATEMENT EXECUTE FUNCTION {s}.ledger_noop('{arg}')"
                ),
            )?);
            fixture.objects_with(PublicExecute::Revoke, objects, [])
        };
        let _ = fixture.apply(&pool, &manifest("old")?.manifest).await?;
        let res = late(fixture, &pool, &manifest("new")?.manifest, async |_| Ok(())).await;
        let args: Vec<u8> = sqlx::query_scalar(
            "SELECT tgargs FROM pg_trigger WHERE tgrelid=$1::regclass AND tgname='audit'",
        )
        .bind(format!("{s}.managed_objects"))
        .fetch_one(&pool)
        .await?;
        require!(
            res.is_ok_and(|applied| applied.created_or_replaced() == 1) && args == b"new\0",
            "late apply refused its own ledger lock as a callback lock"
        )
    })
    .await
}
