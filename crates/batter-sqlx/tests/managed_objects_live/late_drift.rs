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

// Holds gate's BEGIN ATOMIC on barrier, after reservation and before grants,
// while another session commits `drift` against unchanged record_total(bigint).
// `left` is what record_total(1) returns afterwards, None once dropped.
async fn routine_drift_during_setup(
    policy: PublicExecute,
    drift: &str,
    left: Option<i64>,
) -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Reader).await?;
        let initial = fixture.objects(policy);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        let ledger = ledger_rows(&pool, s).await?;
        sqlx::raw_sql(AssertSqlSafe(format!("CREATE TABLE {s}.barrier(x int)")))
            .execute(&pool)
            .await?;
        let mut objects = changed(fixture)?.objects().to_vec();
        objects.push(ManagedObject::function(
            RoutineSignature::new(s, "gate", [])?,
            format!(
                "CREATE OR REPLACE FUNCTION {s}.gate() RETURNS int
                     LANGUAGE sql BEGIN ATOMIC SELECT x FROM {s}.barrier; END"
            ),
        )?);
        let next = fixture.objects_with(policy, objects, [])?;
        let backend = super::super::pid(&pool).await?;
        let mut ddl = blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!(
            "LOCK TABLE {s}.barrier IN ACCESS EXCLUSIVE MODE"
        )))
        .execute(&mut *ddl)
        .await?;
        let mut granted = false;
        let apply = late(fixture, &pool, &next.manifest, async |_| {
            granted = true;
            Ok(())
        });
        let change = async {
            super::super::trigger_drops::wait_for_any_lock_wait(&observer, backend, s, "barrier")
                .await?;
            sqlx::raw_sql(AssertSqlSafe(drift.replace("{s}", s)))
                .execute(&mut *ddl)
                .await?;
            ddl.commit().await?;
            Ok::<_, batter_core::BoxError>(())
        };
        let (res, changed) = tokio::join!(apply, change);
        changed?;
        let total: Option<i64> = if fixture.exists(&pool, "record_total").await? {
            Some(
                sqlx::query_scalar(AssertSqlSafe(format!("SELECT {s}.record_total(1)")))
                    .fetch_one(&pool)
                    .await?,
            )
        } else {
            None
        };
        require!(
            matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                && !granted
                && total == left
                && ledger_rows(&pool, s).await? == ledger
                && !fixture.exists(&pool, "gate").await?,
            "grants ran against drifted routines or apply wrote state"
        )
    })
    .await
}

const DROP_TOTAL: &str = "DROP FUNCTION {s}.record_total(bigint)";
const REPLACE_TOTAL: &str =
    "CREATE OR REPLACE FUNCTION {s}.record_total(extra bigint) RETURNS bigint
    LANGUAGE sql STABLE AS $$ SELECT extra + 1 $$";

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_routine_dropped_during_setup_under_revoke() -> Result {
    routine_drift_during_setup(PublicExecute::Revoke, DROP_TOTAL, None).await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_routine_dropped_during_setup_when_unmanaged() -> Result {
    routine_drift_during_setup(PublicExecute::Unmanaged, DROP_TOTAL, None).await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_routine_body_replaced_during_setup() -> Result {
    routine_drift_during_setup(PublicExecute::Revoke, REPLACE_TOTAL, Some(2)).await
}

// A writer's ROW EXCLUSIVE on records holds the upgrade back after the grants;
// that writer then replaces unchanged record_total(bigint) and commits.
#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_routine_replaced_during_the_upgrade_wait() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Reader).await?;
        let initial = fixture.objects(PublicExecute::Unmanaged);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        let ledger = ledger_rows(&pool, s).await?;
        let next = fixture.objects_with(
            PublicExecute::Unmanaged,
            changed(fixture)?.objects().to_vec(),
            [],
        )?;
        let backend = super::super::pid(&pool).await?;
        let mut writer = blocker.begin().await?;
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {s}.records(note) VALUES ('writer')"
        )))
        .execute(&mut *writer)
        .await?;
        let mut granted = false;
        let apply = late(fixture, &pool, &next.manifest, async |_| {
            granted = true;
            Ok(())
        });
        let change = async {
            super::super::trigger_drops::wait_for_any_lock_wait(&observer, backend, s, "records")
                .await?;
            sqlx::raw_sql(AssertSqlSafe(REPLACE_TOTAL.replace("{s}", s)))
                .execute(&mut *writer)
                .await?;
            writer.commit().await?;
            Ok::<_, batter_core::BoxError>(())
        };
        let (res, changed) = tokio::join!(apply, change);
        changed?;
        let total: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT {s}.record_total(1)")))
            .fetch_one(&pool)
            .await?;
        require!(
            matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                && granted
                && total == 2
                && ledger_rows(&pool, s).await? == ledger
                && !fixture.exists(&pool, "stamp").await?,
            "apply planned trigger DDL from a read changed during the upgrade wait"
        )
    })
    .await
}

// Root, intermediate and leaf: replacing `one` re-enables its leaf clone, while
// the disabled clone of unchanged `two` is left to managed verification as on
// the normal path.
#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_certifies_written_clones_and_leaves_unchanged_root_clones() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TABLE {s}.parent (id int, note text) PARTITION BY LIST (id);
             CREATE TABLE {s}.mid PARTITION OF {s}.parent FOR VALUES IN (1) PARTITION BY LIST (id);
             CREATE TABLE {s}.leaf PARTITION OF {s}.mid FOR VALUES IN (1)"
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
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER TABLE {s}.leaf DISABLE TRIGGER one; ALTER TABLE {s}.leaf DISABLE TRIGGER two"
        )))
        .execute(&pool)
        .await?;
        let next = manifest("new")?;
        let res = late(fixture, &pool, &next.manifest, async |_| Ok(())).await?;
        let enabled: Vec<(String, String)> = sqlx::query_as(
            "SELECT tgname::text, tgenabled::text FROM pg_trigger
             WHERE tgrelid=$1::regclass AND tgname IN ('one','two') ORDER BY 1",
        )
        .bind(format!("{s}.leaf"))
        .fetch_all(&pool)
        .await?;
        let note: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO {s}.parent(id) VALUES (1) RETURNING note"
        )))
        .fetch_one(&pool)
        .await?;
        require!(
            res.created_or_replaced() == 1
                && note == "new"
                && enabled == [("one".into(), "O".into()), ("two".into(), "D".into())],
            "written clone left disabled or unchanged clone rewritten"
        )
    })
    .await
}

// Recording the release fires this ledger trigger after the grant guard's
// PUBLIC check, so only certification can see the restored EXECUTE.
#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_certification_refuses_public_execute_restored_by_recording() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let s = fixture.schema();
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE FUNCTION {s}.publish() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN GRANT EXECUTE ON FUNCTION {s}.touch_updated_at() TO PUBLIC; RETURN NULL; END $$;
             CREATE TRIGGER publish AFTER INSERT OR UPDATE ON {s}.managed_objects
                FOR EACH STATEMENT EXECUTE FUNCTION {s}.publish()"
        )))
        .execute(&pool)
        .await?;
        let ledger = ledger_rows(&pool, s).await?;
        let res = late(fixture, &pool, &changed(fixture)?, async |_| Ok(())).await;
        let public: bool =
            sqlx::query_scalar("SELECT has_function_privilege('public', $1, 'EXECUTE')")
                .bind(format!("{s}.touch_updated_at()"))
                .fetch_one(&pool)
                .await?;
        require!(
            matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                && !public
                && ledger_rows(&pool, s).await? == ledger,
            "certified a release that restored PUBLIC EXECUTE"
        )
    })
    .await
}

// PostgreSQL replaces a same-named trigger on a partition with the parent's
// clone; the inventory lists no foreign tables, so the check must not rely on it.
#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn late_trigger_rejects_parent_overwriting_a_declared_foreign_child() -> Result {
    Fixture::run(async |fixture| {
        let pool = fixture.pool(Role::Migrator).await?;
        let initial = fixture.objects(PublicExecute::Revoke);
        let _ = fixture.apply(&pool, &initial.manifest).await?;
        let schema = fixture.schema().to_owned();
        let s = schema.as_str();
        let (wrapper, server) = (format!("{s}_fdw"), format!("{s}_srv"));
        fixture
            .admin(&format!(
                "CREATE FOREIGN DATA WRAPPER {wrapper};
                 CREATE SERVER {server} FOREIGN DATA WRAPPER {wrapper};
                 GRANT USAGE ON FOREIGN SERVER {server} TO PUBLIC"
            ))
            .await?;
        let outcome = async {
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
            let res = late(fixture, &pool, &next.manifest, async |_| Ok(())).await;
            require!(
                matches!(res, Err(ManagedApplyWithError::ManagedStateChanged))
                    && ledger_rows(&pool, s).await? == ledger,
                "certified a declared foreign child overwritten by its parent"
            )
        }
        .await;
        let cleanup = fixture
            .admin(&format!(
                "DROP SERVER {server} CASCADE; DROP FOREIGN DATA WRAPPER {wrapper} CASCADE"
            ))
            .await;
        outcome.and(cleanup)
    })
    .await
}
