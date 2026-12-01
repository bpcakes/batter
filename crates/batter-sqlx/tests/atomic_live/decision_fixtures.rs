//! The live decision fixtures' own contract: teardown drops only the objects
//! a case proves it created (see `decision_objects`), keeps every error, and
//! never takes a replacement or a separately created object attached to an
//! owned one with it.
use super::{
    decision_objects::{Created, Kind, Object, run},
    fixture,
    support::{Result, bounded, combine, require, retained},
};
use sqlx::{AssertSqlSafe, PgConnection};
use std::time::Duration;

/// Wait within the shared bound until the backend `pid` waits for a lock on
/// the relation `oid`.
async fn lock_awaited(session: &mut PgConnection, oid: i64, pid: i32) -> Result {
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks \
                   WHERE locktype = 'relation' AND relation = $1::bigint::oid \
                   AND pid = $2 AND NOT granted)";
    bounded(async {
        loop {
            let blocked: bool = sqlx::query_scalar(waiting)
                .bind(oid)
                .bind(pid)
                .fetch_one(&mut *session)
                .await?;
            if blocked {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
    .map_err(Into::into)
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
#[expect(
    clippy::too_many_lines,
    reason = "one live scenario keeps its steps in execution order"
)]
async fn decision_fixtures_never_drop_an_object_they_did_not_create() -> Result {
    let mut fixture = fixture().await?;
    let name = |label: &str| format!("public.batter_decision_{label}_{}", fixture.key);
    let (existing, view) = (name("existing"), name("dependent"));
    let (failed, aborted) = (name("failed"), name("aborted"));
    let (late, later) = (name("late"), name("later"));
    let (moved, renamed) = (name("moved"), name("renamed"));
    let (guarded, attached) = (name("guarded"), name("attached"));
    let (recovered, adopted) = (name("recovered"), name("adopted"));
    let schema = format!("batter_decision_owned_{}", fixture.key);
    let inner = format!("{schema}.batter_decision_inner");
    // `direct` owns what this case creates for itself; `created` is under test.
    let mut direct = Created::default();
    let mut created = Created::default();
    let body = async {
        let object = Object::new(Kind::Table, &existing);
        direct
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        run(
            &mut fixture.observer,
            format!("INSERT INTO {existing} VALUES ('kept')"),
        )
        .await?;
        // The existing table carries another nonce, so a colliding CREATE never owns it.
        let object = Object::new(Kind::Table, &existing);
        let collided = created
            .create(&mut fixture.observer, object, "(marker text)")
            .await;
        require!(
            collided.is_err() && created.is_empty(),
            "a colliding object is not owned"
        )?;
        // Rolled back after the local bound: the proof waits for that error,
        // which is not its own, and owns nothing.
        let object = Object::new(Kind::Table, &failed);
        let failing = "(marker text); SELECT pg_sleep(2.5); SELECT 1 / 0";
        let rolled_back = created.create(&mut fixture.observer, object, failing).await;
        let causes = rolled_back.as_ref().err().map(retained).unwrap_or_default();
        require!(
            created.is_empty()
                && causes.iter().any(|cause| cause == "22012")
                && causes.iter().any(|cause| cause.contains("two-second budget")),
            "a CREATE rolled back after the bound is not owned, and its timeout and late error are kept"
        )?;
        // Still running after the proof's bound too, then rolled back: it stays
        // recorded, and its late error is not the next statement's.
        let object = Object::new(Kind::Table, &aborted);
        let aborting = "(marker text); SELECT pg_sleep(5); SELECT 1 / 0";
        let unobserved = created
            .create(&mut fixture.observer, object, aborting)
            .await;
        require!(
            unobserved.is_err() && created.unresolved(&aborted),
            "an attempt whose outcome was not observed stays recorded"
        )?;
        // Acknowledged after the local bound: its nonce proves it ours.
        let object = Object::new(Kind::Table, &late);
        let slow = "(marker text); SELECT pg_sleep(2.5)";
        let acknowledged_late = created.create(&mut fixture.observer, object, slow).await;
        require!(
            acknowledged_late.is_err() && created.owns(&late),
            "a CREATE acknowledged after the bound is owned"
        )?;
        // Acknowledged after the proof's bound too: unresolved until teardown.
        let object = Object::new(Kind::Table, &later);
        let slower = "(marker text); SELECT pg_sleep(5)";
        let unproven = created.create(&mut fixture.observer, object, slower).await;
        require!(
            unproven.is_err() && created.unresolved(&later),
            "a CREATE acknowledged after both bounds stays recorded"
        )?;
        // Owned, then renamed away with a replacement under its name: teardown
        // finds the original by its nonce and never touches the replacement.
        let object = Object::new(Kind::Table, &moved);
        created
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        let away = format!("ALTER TABLE {moved} RENAME TO batter_decision_renamed_{}", fixture.key);
        run(&mut fixture.observer, away).await?;
        let object = Object::new(Kind::Table, &moved);
        direct
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        run(
            &mut fixture.observer,
            format!("INSERT INTO {moved} VALUES ('replacement')"),
        )
        .await?;
        // A sequence created separately and OWNED BY an owned table would be
        // dropped with the table even under RESTRICT, so its removal refuses.
        let object = Object::new(Kind::Table, &guarded);
        created
            .create(&mut fixture.observer, object, "(marker integer)")
            .await?;
        let object = Object::new(Kind::Sequence, &attached);
        let owned_by = format!("OWNED BY {guarded}.marker");
        direct
            .create(&mut fixture.observer, object, &owned_by)
            .await?;
        // Unresolved, then given an OWNED BY sequence before recovery: the drop
        // set recorded by its CREATE, not the one seen later, decides.
        let object = Object::new(Kind::Table, &recovered);
        let slowest = "(marker integer); SELECT pg_sleep(5)";
        let unobserved = created.create(&mut fixture.observer, object, slowest).await;
        require!(
            unobserved.is_err() && created.unresolved(&recovered),
            "a CREATE acknowledged after both bounds stays recorded"
        )?;
        let object = Object::new(Kind::Sequence, &adopted);
        let owned_by = format!("OWNED BY {recovered}.marker");
        direct
            .create(&mut fixture.observer, object, &owned_by)
            .await?;
        let object = Object::new(Kind::Schema, &schema);
        created.create(&mut fixture.observer, object, "").await?;
        let object = Object::new(Kind::Table, &inner);
        created
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        let object = Object::new(Kind::View, &view);
        let dependent = format!("AS SELECT marker FROM {inner}");
        direct
            .create(&mut fixture.observer, object, &dependent)
            .await?;
        // Teardown removes only the objects carrying the attempts' nonces: it
        // drops the late tables and the renamed original, forgets the
        // rolled-back attempt, and RESTRICT refuses to drop what an object the
        // fixture does not own depends on.
        let refused = created.remove(&mut fixture.observer).await;
        let settled = [&aborted, &late, &later, &moved]
            .into_iter()
            .all(|table| !created.owns(table) && !created.unresolved(table));
        require!(
            refused.is_err()
                && created.owns(&schema)
                && created.owns(&inner)
                && created.owns(&guarded)
                && created.owns(&recovered)
                && settled,
            "teardown drops proven objects, forgets the others and keeps what it may not drop"
        )?;
        let survivors = format!(
            "SELECT (SELECT count(*) FROM {existing} WHERE marker = 'kept') \
             + (SELECT count(*) FROM {moved} WHERE marker = 'replacement') \
             + (to_regclass($1) IS NOT NULL)::int + (to_regclass($2) IS NOT NULL)::int \
             + (to_regclass($3) IS NOT NULL)::int"
        );
        let kept: i64 = bounded(
            sqlx::query_scalar(AssertSqlSafe(survivors))
                .bind(&view)
                .bind(&attached)
                .bind(&adopted)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        require!(
            kept == 5,
            "the existing row, the replacement's row, the dependent view and both attached sequences survive"
        )?;
        let absent = "SELECT num_nulls(to_regclass($1), to_regclass($2), to_regclass($3), \
                      to_regclass($4), to_regclass($5)) = 5";
        let gone: bool = bounded(
            sqlx::query_scalar(absent)
                .bind(&failed)
                .bind(&aborted)
                .bind(&late)
                .bind(&later)
                .bind(&renamed)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        require!(
            gone,
            "the late tables and the renamed original were dropped; the rolled-back ones never committed"
        )?;
        Ok(())
    }
    .await;
    // This case's own objects first (the view holds the dependency), then the fixture's.
    let direct_removed = direct.remove(&mut fixture.observer).await;
    let removed = created.remove(&mut fixture.observer).await;
    fixture
        .finish(combine(combine(body, direct_removed), removed))
        .await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_keep_the_error_of_a_drop_completed_late() -> Result {
    let mut fixture = fixture().await?;
    let held = format!("public.batter_decision_held_{}", fixture.key);
    let mut created = Created::default();
    let body = async {
        let object = Object::new(Kind::Table, &held);
        created
            .create(&mut fixture.observer, object, "(marker text)")
            .await?;
        // Another session holds a lock on the table past the bound, then
        // releases it: the drop completes late.
        let mut holder = bounded(fixture.pool.acquire()).await??.detach();
        let lock = format!("BEGIN; LOCK TABLE {held} IN ACCESS SHARE MODE");
        bounded(sqlx::raw_sql(AssertSqlSafe(lock)).execute(&mut holder)).await??;
        let release = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            bounded(sqlx::raw_sql("COMMIT").execute(&mut holder)).await
        };
        let (late, released) = tokio::join!(created.remove(&mut fixture.observer), release);
        released??;
        drop(holder);
        let gone: bool = bounded(
            sqlx::query_scalar("SELECT to_regclass($1) IS NULL")
                .bind(&held)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        require!(
            late.is_err() && created.is_empty() && gone,
            "a drop completed after the bound is forgotten and its timeout is kept"
        )?;
        Ok(())
    }
    .await;
    let removed = created.remove(&mut fixture.observer).await;
    fixture.finish(combine(body, removed)).await
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_fixtures_refuse_an_attachment_committed_while_teardown_waits() -> Result {
    let mut fixture = fixture().await?;
    let table = format!("public.batter_decision_waited_{}", fixture.key);
    let sequence = format!("public.batter_decision_waiting_{}", fixture.key);
    // `direct` owns what this case creates for itself; `created` is under test.
    let mut direct = Created::default();
    let mut created = Created::default();
    let body = async {
        let object = Object::new(Kind::Table, &table);
        created
            .create(&mut fixture.observer, object, "(marker integer)")
            .await?;
        let object = Object::new(Kind::Sequence, &sequence);
        direct.create(&mut fixture.observer, object, "").await?;
        // A login whose transactions default to REPEATABLE READ.
        let repeatable = "SET default_transaction_isolation TO 'repeatable read'";
        run(&mut fixture.observer, repeatable.to_owned()).await?;
        // Another session locks the table, attaches the sequence to it and
        // commits only while the removal waits for that lock.
        let pid: i32 =
            bounded(sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut fixture.observer))
                .await??;
        let oid: i64 = bounded(
            sqlx::query_scalar("SELECT $1::regclass::oid::bigint")
                .bind(&table)
                .fetch_one(&mut fixture.observer),
        )
        .await??;
        let mut holder = bounded(fixture.pool.acquire()).await??.detach();
        let attach = format!(
            "BEGIN; LOCK TABLE {table} IN ACCESS SHARE MODE; \
             ALTER SEQUENCE {sequence} OWNED BY {table}.marker"
        );
        bounded(sqlx::raw_sql(AssertSqlSafe(attach)).execute(&mut holder)).await??;
        // Commit only once the removal waits for the table lock, so its
        // transaction has begun before the attachment is visible.
        let commit = async {
            lock_awaited(&mut holder, oid, pid).await?;
            bounded(sqlx::raw_sql("COMMIT").execute(&mut holder))
                .await?
                .map(|_| ())
                .map_err(Into::into)
        };
        let (refused, committed): (Result, Result) =
            tokio::join!(created.remove(&mut fixture.observer), commit);
        committed?;
        drop(holder);
        let kept: bool = bounded(
            sqlx::query_scalar(
                "SELECT to_regclass($1) IS NOT NULL AND to_regclass($2) IS NOT NULL",
            )
            .bind(&table)
            .bind(&sequence)
            .fetch_one(&mut fixture.observer),
        )
        .await??;
        let causes = refused.as_ref().err().map(retained).unwrap_or_default();
        let refusal = "dropping it would also remove objects the case did not create";
        require!(
            created.owns(&table) && kept && causes.iter().any(|cause| cause == refusal),
            "an attachment committed while teardown waits makes it refuse"
        )?;
        Ok(())
    }
    .await;
    // The sequence first: it depends on the table.
    let direct_removed = direct.remove(&mut fixture.observer).await;
    let removed = created.remove(&mut fixture.observer).await;
    fixture
        .finish(combine(combine(body, direct_removed), removed))
        .await
}
