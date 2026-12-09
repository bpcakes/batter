use crate::verification::LockStatus;

use super::constraint_triggers::{DEFERRED, IMMEDIATE, check_function, check_log, check_trigger};
use super::trigger_drops::{RacePools, wait_for_any_lock_wait, with_sqlstate};
use super::verification::wait_for_lock;
use super::{Fixture, Role, catalog_state, pid, sqlstate};
use crate::support::{Result, bounded, require};
use batter_core::BoxError;
use batter_sqlx::managed::{
    ManagedApplyError, ManagedObject, ManagedObjectManifest, PublicExecute, Retirement,
};
use batter_sqlx::verification::{Identifier, QualifiedName};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use std::time::Duration;
use tokio::time::timeout;

pub(super) fn partitions(schema: &str) -> String {
    format!(
        "CREATE TABLE {schema}.parted (id bigint NOT NULL, region text NOT NULL)
             PARTITION BY LIST (region);
         CREATE TABLE {schema}.parted_east PARTITION OF {schema}.parted FOR VALUES IN ('east');
         CREATE TABLE {schema}.parted_west PARTITION OF {schema}.parted FOR VALUES IN ('west');"
    )
}

async fn held_table_locks(
    observer: &PgPool,
    backend: i32,
    schema: &str,
    ledger: &str,
) -> Result<Vec<String>> {
    Ok(bounded(
        sqlx::query_scalar(
            "SELECT c.relname::text || ':' || l.mode
             FROM pg_catalog.pg_locks AS l
             JOIN pg_catalog.pg_class AS c ON c.oid = l.relation
             JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
             WHERE l.pid = $1 AND l.granted AND n.nspname = $2
               AND c.relkind IN ('r', 'p') AND c.relname <> $3
             ORDER BY 1",
        )
        .bind(backend)
        .bind(schema)
        .bind(ledger)
        .fetch_all(observer),
    )
    .await??)
}

fn partition_reader(schema: &str) -> (String, String) {
    (
        format!("SELECT count(*) FROM {schema}.parted_east"),
        format!("INSERT INTO {schema}.parted (id, region) VALUES (1, 'east')"),
    )
}

pub(super) async fn concurrent_write(transaction: &mut PgConnection, write: String) -> Result {
    let written = timeout(
        Duration::from_secs(10),
        sqlx::query(AssertSqlSafe(write)).execute(transaction),
    )
    .await?;
    if let Err(error) = written {
        let code = error
            .as_database_error()
            .and_then(|error| error.code())
            .map(|code| code.into_owned());
        return Err(std::io::Error::other(format!(
            "the concurrent write failed with SQLSTATE {code:?}"
        ))
        .into());
    }
    Ok(())
}

fn require_waited_holding_nothing(table: &str, held: &[String]) -> Result {
    if held.is_empty() {
        return Ok(());
    }
    Err(std::io::Error::other(format!("apply waited for {table} while holding {held:?}")).into())
}

async fn lock_order_race(
    fixture: &mut Fixture,
    install: &ManagedObjectManifest,
    change: &ManagedObjectManifest,
    (table, mode): (&str, Option<&str>),
    statements: (String, String),
    expected: (usize, usize),
) -> Result {
    let (before, write) = statements;
    let pools = RacePools::new(fixture, &[]).await?;
    let _ = fixture
        .apply(&pools.applying, install)
        .await
        .map_err(with_sqlstate)?;
    let schema = fixture.schema();
    let apply_pid = pid(&pools.applying).await?;
    let ledger = change.ledger().name();
    let mut reader = pools.blocker.begin().await?;
    bounded(sqlx::query(AssertSqlSafe(before)).execute(&mut *reader)).await??;
    let apply = async {
        fixture
            .apply(&pools.applying, change)
            .await
            .map_err(with_sqlstate)
    };
    let writer = async {
        match mode {
            Some(mode) => {
                wait_for_lock(
                    &pools.observer,
                    apply_pid,
                    schema,
                    table,
                    mode,
                    LockStatus::Waiting,
                )
                .await?;
            }
            None => wait_for_any_lock_wait(&pools.observer, apply_pid, schema, table).await?,
        }
        let held = held_table_locks(&pools.observer, apply_pid, schema, ledger).await?;
        concurrent_write(&mut reader, write).await?;
        reader.commit().await?;
        Ok::<_, BoxError>(held)
    };
    let (applied, held) = tokio::try_join!(apply, writer)?;
    require_waited_holding_nothing(table, &held)?;
    require!(
        (applied.created_or_replaced(), applied.retired()) == expected,
        "apply did not execute exactly the changed entries and retirements",
    )
}

fn lock_order_objects(
    fixture: &Fixture,
    plain: (&str, &str),
    constraint: (&str, &str),
    events: &str,
    deferral: &str,
) -> Result<ManagedObjectManifest> {
    let schema = fixture.schema();
    let (plain_table, plain_name) = plain;
    let (constraint_table, constraint_name) = constraint;
    Ok(fixture
        .objects_with(
            PublicExecute::Revoke,
            [
                check_function(schema, "v1")?,
                ManagedObject::trigger(
                    QualifiedName::new(schema, plain_table)?,
                    Identifier::new(plain_name)?,
                    format!(
                        "CREATE OR REPLACE TRIGGER {plain_name} AFTER {events} ON {schema}.{plain_table}
                         FOR EACH ROW EXECUTE FUNCTION {schema}.check_record();"
                    ),
                )?,
                ManagedObject::constraint_trigger(
                    QualifiedName::new(schema, constraint_table)?,
                    Identifier::new(constraint_name)?,
                    format!(
                        "CREATE CONSTRAINT TRIGGER {constraint_name} AFTER INSERT
                         ON {schema}.{constraint_table}
                         {deferral} FOR EACH ROW EXECUTE FUNCTION {schema}.check_record();"
                    ),
                )?,
            ],
            [],
        )?
        .manifest)
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_drops_precede_replacements_on_one_table() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        let (plain, constraint) = (("records", "records_audit"), ("records", "records_check"));
        let install = lock_order_objects(fixture, plain, constraint, "INSERT", DEFERRED)?;
        let change = lock_order_objects(fixture, plain, constraint, "INSERT OR UPDATE", IMMEDIATE)?;
        lock_order_race(
            fixture,
            &install,
            &change,
            ("records", Some("AccessExclusiveLock")),
            (
                format!("SELECT count(*) FROM {schema}.records"),
                format!("INSERT INTO {schema}.records (note) VALUES ('raced')"),
            ),
            (2, 0),
        )
        .await
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_drops_precede_replacements_across_a_partition() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        let (plain, constraint) = (("parted", "parted_audit"), ("parted_east", "parted_check"));
        let install = lock_order_objects(fixture, plain, constraint, "INSERT", DEFERRED)?;
        let change = lock_order_objects(fixture, plain, constraint, "INSERT OR UPDATE", IMMEDIATE)?;
        lock_order_race(
            fixture,
            &install,
            &change,
            ("parted_east", Some("AccessExclusiveLock")),
            partition_reader(&schema),
            (2, 0),
        )
        .await
    })
    .await
}

fn partition_order_objects(
    fixture: &Fixture,
    child: Option<&str>,
    parent_deferral: &str,
) -> Result<ManagedObjectManifest> {
    let schema = fixture.schema();
    let constraint = |table: &str, name: &str, deferral: &str| {
        ManagedObject::constraint_trigger(
            QualifiedName::new(schema, table)?,
            Identifier::new(name)?,
            format!(
                "CREATE CONSTRAINT TRIGGER {name} AFTER INSERT ON {schema}.{table}
                 {deferral} FOR EACH ROW EXECUTE FUNCTION {schema}.check_record();"
            ),
        )
        .map_err(BoxError::from)
    };
    let mut objects = vec![
        check_function(schema, "v1")?,
        constraint("parted", "b_parent_check", parent_deferral)?,
    ];
    let mut retirements = Vec::new();
    match child {
        Some(deferral) => objects.push(constraint("parted_east", "a_child_check", deferral)?),
        None => retirements.push(Retirement::constraint_trigger(
            QualifiedName::new(schema, "parted_east")?,
            Identifier::new("a_child_check")?,
        )),
    }
    Ok(fixture
        .objects_with(PublicExecute::Revoke, objects, retirements)?
        .manifest)
}

fn routed_writes(schema: &str) -> (String, String) {
    (
        format!("INSERT INTO {schema}.parted (id, region) VALUES (1, 'west')"),
        format!("INSERT INTO {schema}.parted (id, region) VALUES (2, 'east')"),
    )
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_drops_lock_partitioned_tables_before_their_partitions() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        let install = partition_order_objects(fixture, Some(DEFERRED), DEFERRED)?;
        let change = partition_order_objects(fixture, Some(IMMEDIATE), IMMEDIATE)?;
        lock_order_race(
            fixture,
            &install,
            &change,
            ("parted", Some("AccessExclusiveLock")),
            routed_writes(&schema),
            (2, 0),
        )
        .await
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_retirements_lock_partitioned_tables_before_their_partitions() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        let install = partition_order_objects(fixture, Some(DEFERRED), DEFERRED)?;
        let change = partition_order_objects(fixture, None, IMMEDIATE)?;
        lock_order_race(
            fixture,
            &install,
            &change,
            ("parted", Some("AccessExclusiveLock")),
            routed_writes(&schema),
            (1, 1),
        )
        .await
    })
    .await
}

pub(super) fn parted_check_objects(
    fixture: &Fixture,
    deferral: Option<&str>,
) -> Result<ManagedObjectManifest> {
    let schema = fixture.schema();
    let table = QualifiedName::new(schema, "parted")?;
    let name = Identifier::new("parted_check")?;
    let mut objects = vec![check_function(schema, "v1")?];
    let mut retirements = Vec::new();
    match deferral {
        Some(deferral) => objects.push(ManagedObject::constraint_trigger(
            table,
            name,
            format!(
                "CREATE CONSTRAINT TRIGGER parted_check AFTER INSERT ON {schema}.parted
                 {deferral} FOR EACH ROW EXECUTE FUNCTION {schema}.check_record();"
            ),
        )?),
        None => retirements.push(Retirement::constraint_trigger(table, name)),
    }
    Ok(fixture
        .objects_with(PublicExecute::Revoke, objects, retirements)?
        .manifest)
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_drops_wait_for_one_partition_at_a_time() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        let install = parted_check_objects(fixture, Some(DEFERRED))?;
        let change = parted_check_objects(fixture, Some(IMMEDIATE))?;
        lock_order_race(
            fixture,
            &install,
            &change,
            ("parted_east", Some("AccessExclusiveLock")),
            partition_reader(&schema),
            (1, 0),
        )
        .await
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_retirements_wait_for_one_partition_at_a_time() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        let install = parted_check_objects(fixture, Some(DEFERRED))?;
        let change = parted_check_objects(fixture, None)?;
        lock_order_race(
            fixture,
            &install,
            &change,
            ("parted_east", Some("AccessExclusiveLock")),
            partition_reader(&schema),
            (0, 1),
        )
        .await
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_lock_set_follows_a_partition_attached_during_its_wait() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        fixture.add_migration(format!(
            "CREATE TABLE {schema}.parted_north (id bigint NOT NULL, region text NOT NULL)"
        ));
        let install = parted_check_objects(fixture, Some(DEFERRED))?;
        let change = parted_check_objects(fixture, Some(IMMEDIATE))?;
        let pools = RacePools::new(fixture, &[]).await?;
        let holding = fixture.pool(Role::Migrator).await?;
        let _ = fixture
            .apply(&pools.applying, &install)
            .await
            .map_err(with_sqlstate)?;
        let apply_pid = pid(&pools.applying).await?;
        let ledger = change.ledger().name();
        let (reader_sql, write) = partition_reader(&schema);
        let mut reader = pools.blocker.begin().await?;
        bounded(sqlx::query(AssertSqlSafe(reader_sql)).execute(&mut *reader)).await??;
        let apply = async {
            fixture
                .apply(&pools.applying, &change)
                .await
                .map_err(with_sqlstate)
        };
        let others = async {
            let observer = &pools.observer;
            wait_for_lock(
                observer,
                apply_pid,
                &schema,
                "parted_east",
                "AccessExclusiveLock",
                LockStatus::Waiting,
            )
            .await?;
            bounded(
                sqlx::query(AssertSqlSafe(format!(
                    "ALTER TABLE {schema}.parted ATTACH PARTITION {schema}.parted_north
                     FOR VALUES IN ('north')"
                )))
                .execute(observer),
            )
            .await??;
            let mut holder = holding.begin().await?;
            bounded(
                sqlx::query(AssertSqlSafe(format!(
                    "SELECT count(*) FROM {schema}.parted_north"
                )))
                .execute(&mut *holder),
            )
            .await??;
            reader.commit().await?;
            wait_for_lock(
                observer,
                apply_pid,
                &schema,
                "parted_north",
                "AccessExclusiveLock",
                LockStatus::Waiting,
            )
            .await?;
            let held = held_table_locks(observer, apply_pid, &schema, ledger).await?;
            concurrent_write(&mut holder, write.replace("'east'", "'north'")).await?;
            holder.commit().await?;
            Ok::<_, BoxError>(held)
        };
        let (applied, held) = tokio::try_join!(apply, others)?;
        require_waited_holding_nothing("parted_north", &held)?;
        require!(
            (applied.created_or_replaced(), applied.retired()) == (1, 0),
            "apply did not re-create exactly the changed constraint trigger",
        )?;
        let triggers: i64 = bounded(
            sqlx::query_scalar(
                "SELECT count(*) FROM pg_catalog.pg_trigger AS t
                 JOIN pg_catalog.pg_class AS c ON c.oid = t.tgrelid
                 JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
                 WHERE n.nspname = $1 AND t.tgname = 'parted_check' AND t.tginitdeferred = false",
            )
            .bind(&schema)
            .fetch_one(&pools.observer),
        )
        .await??;
        require!(
            triggers == 4,
            "the re-created trigger does not cover the partitioned table and all three partitions",
        )
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_mixed_partition_trigger_changes_let_a_routed_writer_finish() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        fixture.add_migration(partitions(&schema));
        let (plain, constraint) = (("parted", "parted_audit"), ("parted_east", "parted_check"));
        let install = lock_order_objects(fixture, plain, constraint, "INSERT", DEFERRED)?;
        let change = lock_order_objects(fixture, plain, constraint, "INSERT OR UPDATE", IMMEDIATE)?;
        lock_order_race(
            fixture,
            &install,
            &change,
            ("parted", None),
            routed_writes(&schema),
            (2, 0),
        )
        .await
    })
    .await
}

#[tokio::test]
#[ignore = "requires external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn managed_trigger_lock_wait_honours_the_session_lock_timeout() -> Result {
    Fixture::run(async |fixture| {
        let schema = fixture.schema().to_owned();
        fixture.add_migration(check_log(&schema));
        let declare = |deferral| {
            fixture.objects_with(
                PublicExecute::Revoke,
                [
                    check_function(&schema, "v1")?,
                    check_trigger(&schema, deferral)?,
                ],
                [],
            )
        };
        let (install, change) = (declare(DEFERRED)?, declare(IMMEDIATE)?);
        let applying = fixture
            .pool_with(Role::Migrator, &[("lock_timeout", "300ms")])
            .await?;
        let blocker = fixture.pool(Role::Migrator).await?;
        let observer = fixture.pool(Role::Migrator).await?;
        let _ = fixture
            .apply(&applying, &install.manifest)
            .await
            .map_err(with_sqlstate)?;
        let catalog = catalog_state(&observer, &schema).await?;
        let mut reader = blocker.begin().await?;
        bounded(
            sqlx::query(AssertSqlSafe(format!(
                "LOCK TABLE {schema}.records IN ACCESS SHARE MODE"
            )))
            .execute(&mut *reader),
        )
        .await??;
        let outcome = timeout(
            Duration::from_secs(10),
            fixture.apply(&applying, &change.manifest),
        )
        .await?;
        reader.rollback().await?;
        require!(
            matches!(&outcome, Err(error @ ManagedApplyError::Statement(_))
                if sqlstate(error).as_deref() == Some("55P03")),
            "the lock wait did not end at the session lock_timeout",
        )?;
        require!(
            catalog_state(&observer, &schema).await? == catalog,
            "an apply that timed out changed the catalog",
        )?;
        let applied = fixture
            .apply(&applying, &change.manifest)
            .await
            .map_err(with_sqlstate)?;
        require!(
            applied.created_or_replaced() == 1,
            "apply did not re-create the constraint trigger once the table was free",
        )
    })
    .await
}
