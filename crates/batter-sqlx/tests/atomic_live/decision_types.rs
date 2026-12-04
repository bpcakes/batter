//! Live PostgreSQL verification of OID-bound `PgDecisionQuery` parameters
//! (without catalog type-name lookups) and strict `MultipleRows` refusal on
//! `fetch_one` and `fetch_optional`.
use super::{
    decision_read::{acquisition, profiled_on, statements},
    decision_schema::decision_case,
    support::{Result, require},
};
use batter_core::operation::OperationOwner;
use batter_sqlx::{
    PgDecisionError, PgDecisionQuery, PgDecisionRead, PgProfiledPool, decision_query_as,
    decision_query_execute, decision_query_scalar,
};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const BUDGET: Duration = Duration::from_secs(5);

async fn verify_large_and_empty_jsonb(
    database: &PgProfiledPool,
    owner: &OperationOwner,
    acquired: &[String],
) -> Result {
    let large_entries: Vec<Value> = (0..4_096)
        .map(|index| {
            json!({
                "index": index,
                "token": "0123456789abcdef0123456789abcdef0123456789abcdef",
                "active": index % 2 == 0,
            })
        })
        .collect();
    let large_doc = json!({"kind": "authority_context", "items": large_entries});
    let large_sql = "SELECT $1::text WHERE pg_typeof($1) = 'jsonb'::regtype";
    let large_read =
        PgDecisionRead::within(database, owner.context(), BUDGET, "decision.jsonb_large")?;
    let (round_tripped_text, large_executed) = statements(
        large_read.fetch_one(PgDecisionQuery::scalar::<String>(large_sql).bind(&large_doc)),
    )
    .await;
    let round_tripped: Value = serde_json::from_str(&round_tripped_text?)?;
    require!(
        round_tripped == large_doc,
        "large jsonb document round-tripped identically"
    )?;
    require!(
        matches!(large_executed.split_last(), Some((last, before))
            if last == large_sql && before == acquired),
        "large jsonb parameter ran zero catalog lookup queries"
    )?;
    require!(database.pool().size() == 0, "retired after large jsonb")?;

    // PostgreSQL 18 retains Parse parameter OIDs on empty SQL and returns EmptyQueryResponse -> NoCommand.
    let empty_jsonb =
        PgDecisionRead::within(database, owner.context(), BUDGET, "decision.jsonb_empty")?
            .execute(PgDecisionQuery::new("").bind(json!({"gate": "open"})))
            .await;
    require!(
        matches!(empty_jsonb, Err(PgDecisionError::NoCommand)),
        "empty SQL with jsonb bind reports NoCommand"
    )?;
    require!(
        database.pool().size() == 0,
        "retired after empty jsonb bind"
    )?;

    // Over-deep jsonb fails closed with Arguments before acquiring a connection.
    let mut over_deep = Value::Null;
    for _ in 0..128 {
        over_deep = Value::Array(vec![over_deep]);
    }
    let deep_read =
        PgDecisionRead::within(database, owner.context(), BUDGET, "decision.jsonb_deep")?;
    let (deep_err, deep_executed) = statements(
        deep_read.fetch_one(PgDecisionQuery::scalar::<String>("SELECT $1::text").bind(over_deep)),
    )
    .await;
    require!(
        matches!(deep_err, Err(PgDecisionError::Arguments(_))),
        "over-deep jsonb rejected before acquisition"
    )?;
    require!(
        deep_executed.is_empty(),
        "over-deep jsonb ran zero SQL statements (never acquired)"
    )?;
    require!(database.pool().size() == 0, "no connection retained")?;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_binds_builtin_oids_and_fails_closed_on_multiple_rows() -> Result {
    decision_case(profiled_on, async |_, _, database| {
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let acquired = acquisition(database.pool()).await?;

        let id = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        let ids = [id];
        let local = String::from("ready");
        let opt_owned = Some(local.clone());
        let opt_cow = Some(std::borrow::Cow::Borrowed(local.as_str()));
        let local_tags = vec![local.as_str(), "steady"];
        let json_doc = json!({"state": "ready", "attempt": 2});
        let json_items = [Some(json!({"step": 1})), None];
        let sql = "SELECT $1 AND $2 = 2::smallint AND $3 = 3 AND $4 = 4::bigint \
                   AND $5 > 1.0::real AND $6 > 2.0::double precision AND $7 = 'ready' \
                   AND octet_length($8) = 3 AND $9 = ANY($11) AND $10 IS NULL \
                   AND cardinality($12) = 2 AND $13 = 'ready' AND $14 = 'ready' \
                   AND $15 = ARRAY['ready', 'steady'] AND $16 = 'ready' \
                   AND $17->>'state' = 'ready' AND ($17->>'attempt')::int = 2 \
                   AND $18 IS NULL AND $19 IS NOT NULL AND jsonb_typeof($19) = 'null' \
                   AND cardinality($20) = 2 AND ($20[1]->>'step')::int = 1 AND $20[2] IS NULL";
        let query = PgDecisionQuery::scalar::<bool>(sql)
            .bind(true)
            .bind(2_i16)
            .bind(3_i32)
            .bind(4_i64)
            .bind(1.5_f32)
            .bind(2.5_f64)
            .bind("ready")
            .bind(&b"abc"[..])
            .bind(id)
            .bind(None::<i64>)
            .bind(&ids[..])
            .bind(vec![10_i64, 20])
            .bind(&opt_owned)
            .bind(&opt_cow)
            .bind(&local_tags)
            .bind(Some(local.as_str()))
            .bind(&json_doc)
            .bind(None::<Value>)
            .bind(Value::Null)
            .bind(&json_items[..]);

        let read = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.oids")?;
        let (matched, executed) = statements(read.fetch_one(query)).await;
        require!(matched?, "all OID-bound parameters decoded as expected")?;
        require!(
            matches!(executed.split_last(), Some((last, before))
                if last == sql && before == acquired.as_slice()),
            "OID-bound parameters ran zero catalog lookup queries around the statement"
        )?;
        require!(database.pool().size() == 0, "retired after OID-bound read")?;
        verify_large_and_empty_jsonb(database, &owner, &acquired).await?;

        let multi = "SELECT x FROM unnest($1::bigint[]) AS x ORDER BY x";
        let one_err = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.one")?
            .fetch_one(PgDecisionQuery::scalar::<i64>(multi).bind(vec![10_i64, 20]))
            .await;
        require!(
            matches!(one_err, Err(PgDecisionError::MultipleRows)),
            "fetch_one fails closed on >1 row"
        )?;
        require!(database.pool().size() == 0, "retired after MultipleRows")?;

        let opt_err = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.opt")?
            .fetch_optional(PgDecisionQuery::scalar::<i64>(multi).bind(vec![10_i64, 20]))
            .await;
        require!(
            matches!(opt_err, Err(PgDecisionError::MultipleRows)),
            "fetch_optional fails closed on >1 row"
        )?;
        require!(database.pool().size() == 0, "retired after MultipleRows")?;

        let all = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.all")?
            .fetch_all(PgDecisionQuery::scalar::<i64>(multi).bind(vec![10_i64, 20]))
            .await?;
        require!(all == [10, 20], "fetch_all returns both rows in order")?;
        require!(database.pool().size() == 0, "retired after fetch_all")?;
        Ok(())
    })
    .await
}

#[derive(Debug, Eq, PartialEq)]
struct CheckedDecisionRow {
    value: i64,
    note: Option<String>,
    r#type: String,
}

async fn verify_checked_execute_and_cardinality(
    database: &PgProfiledPool,
    owner: &OperationOwner,
    acquired: &[String],
) -> Result {
    let exec_sql = "SELECT pg_notify($1::text, $2::text)";
    let read = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.checked.exec")?;
    let (exec_res, executed) = statements(read.execute(decision_query_execute!(
        "SELECT pg_notify($1::text, $2::text)",
        "decision_channel",
        "ready",
    )))
    .await;
    let _ = exec_res?;
    require!(
        matches!(executed.split_last(), Some((last, before))
            if last == exec_sql && before == acquired),
        "checked execute ran zero catalog lookup queries"
    )?;
    require!(database.pool().size() == 0, "retired after checked execute")?;

    let multi_err = PgDecisionRead::within(
        database,
        owner.context(),
        BUDGET,
        "decision.checked.multi_one",
    )?
    .fetch_one(decision_query_scalar!(
        r#"SELECT value AS "value!" FROM generate_series(1::bigint, 3) AS value ORDER BY value"#,
    ))
    .await;
    require!(
        matches!(multi_err, Err(PgDecisionError::MultipleRows)),
        "checked fetch_one fails closed on >1 row"
    )?;
    require!(database.pool().size() == 0, "retired after MultipleRows")?;

    let all = PgDecisionRead::within(
        database,
        owner.context(),
        BUDGET,
        "decision.checked.multi_all",
    )?
    .fetch_all(decision_query_scalar!(
        r#"SELECT value AS "value!" FROM generate_series(1::bigint, 3) AS value ORDER BY value"#,
    ))
    .await?;
    require!(all == [1, 2, 3], "checked fetch_all returns all rows")?;
    require!(
        database.pool().size() == 0,
        "retired after checked fetch_all"
    )?;

    let do_res = PgDecisionRead::within(database, owner.context(), BUDGET, "decision.checked.do")?
        .execute(decision_query_execute!("DO $$ BEGIN NULL; END $$"))
        .await?;
    require!(do_res.rows_affected() == 0, "DO block reports zero rows")?;
    require!(database.pool().size() == 0, "retired after checked DO")?;

    // Legacy `json` routine lookup rejects bare jsonb OID 3802 (assignment-only cast),
    // while explicit `$1::json` succeeds.
    let bare_json =
        PgDecisionRead::within(database, owner.context(), BUDGET, "decision.json_bare")?
            .fetch_one(
                PgDecisionQuery::scalar::<String>("SELECT json_typeof($1)")
                    .bind(json!({"ok": true})),
            )
            .await;
    require!(
        matches!(
            &bare_json,
            Err(PgDecisionError::Statement(failure))
                if matches!(failure.native(), sqlx::Error::Database(db) if db.code().as_deref() == Some("42883"))
        ),
        "bare jsonb OID 3802 fails function lookup for legacy json parameter (42883)"
    )?;
    require!(database.pool().size() == 0, "retired after bare json error")?;

    let cast_json =
        PgDecisionRead::within(database, owner.context(), BUDGET, "decision.json_cast")?
            .fetch_one(
                PgDecisionQuery::scalar::<String>("SELECT json_typeof($1::json)")
                    .bind(json!({"ok": true})),
            )
            .await?;
    require!(cast_json == "object", "explicit $1::json cast succeeds")?;
    require!(database.pool().size() == 0, "retired after cast json")?;
    Ok(())
}

#[tokio::test]
#[ignore = "external PostgreSQL; scripts/test_sqlx_live.sh"]
async fn decision_read_checked_macros_run_live_and_preserve_retirement_and_cardinality() -> Result {
    decision_case(profiled_on, async |_, _, database| {
        let owner = OperationOwner::new(Duration::from_secs(30))?;
        let acquired = acquisition(database.pool()).await?;

        let read =
            PgDecisionRead::within(database, owner.context(), BUDGET, "decision.checked.scalar")?;
        let (scalar, executed) = statements(read.fetch_one(decision_query_scalar!(
            r#"SELECT $1::bigint AS "value!""#,
            42_i64,
        )))
        .await;
        require!(scalar? == 42, "checked scalar returned exact value")?;
        require!(
            matches!(executed.split_last(), Some((last, before))
                if last == r#"SELECT $1::bigint AS "value!""# && before == acquired.as_slice()),
            "checked scalar ran zero catalog lookup queries"
        )?;
        require!(database.pool().size() == 0, "retired after checked scalar")?;

        let from_file =
            PgDecisionRead::within(database, owner.context(), BUDGET, "decision.checked.file")?
                .fetch_one(decision_query_scalar!(
                    file = "tests/decision_read/checked_scalar.sql",
                    99_i64,
                ))
                .await?;
        require!(from_file == 99, "checked file scalar returned exact value")?;
        require!(database.pool().size() == 0, "retired after file scalar")?;

        let row_sql = r#"SELECT $1::bigint AS "value!", $2::text AS "note", $3::text AS "type!""#;
        let read =
            PgDecisionRead::within(database, owner.context(), BUDGET, "decision.checked.row")?;
        let (row, executed) = statements(read.fetch_one(decision_query_as!(
            CheckedDecisionRow {
                value,
                note,
                r#type,
            },
            r#"SELECT $1::bigint AS "value!", $2::text AS "note", $3::text AS "type!""#,
            7_i64,
            None::<&str>,
            "handoff",
        )))
        .await;
        require!(
            row? == CheckedDecisionRow {
                value: 7,
                note: None,
                r#type: "handoff".into(),
            },
            "checked row decoded exact fields including NULL and raw identifier"
        )?;
        require!(
            matches!(executed.split_last(), Some((last, before))
                if last == row_sql && before == acquired.as_slice()),
            "checked row ran zero catalog lookup queries"
        )?;
        require!(database.pool().size() == 0, "retired after checked row")?;

        super::checked_types::check_arrays_and_projection(database, &owner).await?;
        verify_checked_execute_and_cardinality(database, &owner, &acquired).await
    })
    .await
}
