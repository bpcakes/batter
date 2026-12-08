use super::{End, OperationOwner, Peer, PgDecisionError, PgProfiledPool, Script, read};
use crate::{
    encode,
    frontend::{Argument, Format},
    peer::{assert_exact_decision_transcript, baseline_acquisition},
};
use batter_sqlx::{
    PgCheckedExecute, PgCheckedScalar, PgDecisionQuery, decision_query_execute,
    decision_query_scalar,
};
use std::{cell::Cell, time::Duration};

pub(super) const BUDGET: Duration = Duration::from_secs(20);

pub(super) async fn assert_checked_wire(
    peer: &Peer,
    database: &PgProfiledPool,
    index: usize,
    expected_sql: &str,
    expected_oids: &[u32],
    expected_args: &[Option<&[u8]>],
) {
    assert_eq!(database.pool().size(), 0, "connection retired immediately");
    let transcript = peer.ended(index).await;
    assert_eq!(transcript.end, End::BoundaryEof);
    assert_eq!(peer.accepted(), index + 1, "one session per decision read");
    let expected_bind = expected_args
        .iter()
        .map(|value| Argument {
            format: Format::Binary,
            value: value.map(<[u8]>::to_vec),
        })
        .collect();
    assert_exact_decision_transcript(
        &transcript.messages,
        &baseline_acquisition().await,
        expected_sql,
        expected_bind,
    );
    let (sql, oids) = transcript.parsed.last().expect("decision Parse");
    assert_eq!(sql, expected_sql);
    assert_eq!(oids, expected_oids);
}

#[tokio::test]
async fn checked_scalar_macros_preserve_protocol_and_sources() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let context = owner.context();

    let scalar_no_args: PgDecisionQuery<PgCheckedScalar<i64>> =
        decision_query_scalar!(r#"SELECT 42::bigint AS "value!""#);
    assert_eq!(format!("{scalar_no_args:?}"), "PgDecisionQuery");
    assert_eq!(
        read(&database, context)
            .fetch_one(scalar_no_args)
            .await
            .unwrap(),
        42
    );
    assert_checked_wire(
        &peer,
        &database,
        0,
        r#"SELECT 42::bigint AS "value!""#,
        &[],
        &[],
    )
    .await;

    let label = 7_i64;
    let concat_query = decision_query_scalar!("SELECT " + r#"$1::bigint AS "value!""#, label,);
    assert_eq!(
        read(&database, context)
            .fetch_optional(concat_query)
            .await
            .unwrap(),
        Some(42)
    );
    assert_checked_wire(
        &peer,
        &database,
        1,
        r#"SELECT $1::bigint AS "value!""#,
        &[encode::INT8],
        &[Some(&7_i64.to_be_bytes()[..])],
    )
    .await;

    let file_query = decision_query_scalar!(file = "tests/decision_read/checked_scalar.sql", 9_i64);
    assert_eq!(
        read(&database, context)
            .fetch_all(file_query)
            .await
            .unwrap(),
        [42]
    );
    assert_checked_wire(
        &peer,
        &database,
        2,
        r#"SELECT $1::bigint AS "value!""#,
        &[encode::INT8],
        &[Some(&9_i64.to_be_bytes()[..])],
    )
    .await;
    database.pool().close().await;
}

#[tokio::test]
async fn checked_execute_accepts_void_and_no_rows_and_rejects_non_void_drift() {
    let owner = OperationOwner::new(BUDGET).unwrap();
    let context = owner.context();

    let void_peer = Peer::start(Script::VoidRow).await;
    let void_db = void_peer.database();
    let order = Cell::new(Vec::<u8>::new());
    let record = |step: u8| {
        let mut seen = order.take();
        seen.push(step);
        order.set(seen);
        format!("item-{step}")
    };
    let exec_query: PgDecisionQuery<PgCheckedExecute> = decision_query_execute!(
        "SELECT pg_notify($1::text, $2::text)",
        record(1).as_str(),
        record(2).as_str(),
    );
    assert_eq!(
        order.take(),
        [1, 2],
        "arguments evaluated once left-to-right"
    );
    assert_eq!(
        read(&void_db, context)
            .execute(exec_query)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_checked_wire(
        &void_peer,
        &void_db,
        0,
        "SELECT pg_notify($1::text, $2::text)",
        &[encode::TEXT, encode::TEXT],
        &[Some(b"item-1"), Some(b"item-2")],
    )
    .await;
    void_db.pool().close().await;

    let done_peer = Peer::start(Script::CommandDone).await;
    let done_db = done_peer.database();
    let do_query = decision_query_execute!("DO $$ BEGIN NULL; END $$");
    assert_eq!(
        read(&done_db, context)
            .execute(do_query)
            .await
            .unwrap()
            .rows_affected(),
        0
    );
    assert_checked_wire(
        &done_peer,
        &done_db,
        0,
        "DO $$ BEGIN NULL; END $$",
        &[],
        &[],
    )
    .await;
    done_db.pool().close().await;

    let drift_peer = Peer::start(Script::Row(42)).await;
    let drift_db = drift_peer.database();
    let err = read(&drift_db, context)
        .execute(decision_query_execute!(
            "SELECT pg_notify($1::text, $2::text)",
            "chan",
            "msg",
        ))
        .await
        .unwrap_err();
    let PgDecisionError::Statement(failure) = err else {
        panic!("expected Statement error on non-VOID checked execute drift, got {err:?}");
    };
    assert!(
        matches!(failure.native(), sqlx::Error::ColumnDecode { .. }),
        "expected ColumnDecode, got {:?}",
        failure.native()
    );
    assert_eq!(drift_db.pool().size(), 0, "retired after non-VOID drift");

    assert_eq!(
        read(&drift_db, context)
            .execute(PgDecisionQuery::new("SELECT 1"))
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    drift_db.pool().close().await;
}

#[tokio::test]
async fn checked_macros_preserve_multiple_rows_and_no_command_guards() {
    let multi = Peer::start(Script::Rows(10, 20)).await;
    let database = multi.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let context = owner.context();

    let scalar_err = read(&database, context)
        .fetch_one(decision_query_scalar!(r#"SELECT 42::bigint AS "value!""#))
        .await
        .unwrap_err();
    assert!(matches!(scalar_err, PgDecisionError::MultipleRows));

    let optional_err = read(&database, context)
        .fetch_optional(decision_query_scalar!(
            file = "tests/decision_read/checked_scalar.sql",
            1_i64,
        ))
        .await
        .unwrap_err();
    assert!(matches!(optional_err, PgDecisionError::MultipleRows));

    let all = read(&database, context)
        .fetch_all(decision_query_scalar!(r#"SELECT 42::bigint AS "value!""#,))
        .await
        .unwrap();
    assert_eq!(all, [10, 20]);
    database.pool().close().await;

    let empty = Peer::start(Script::Empty).await;
    let database = empty.database();
    let no_cmd = read(&database, context)
        .execute(decision_query_execute!("DO $$ BEGIN NULL; END $$"))
        .await
        .unwrap_err();
    assert!(matches!(no_cmd, PgDecisionError::NoCommand));
    assert_checked_wire(&empty, &database, 0, "DO $$ BEGIN NULL; END $$", &[], &[]).await;
    database.pool().close().await;
}

#[tokio::test]
async fn checked_nullable_scalar_distinguishes_sql_null_from_no_rows() {
    let owner = OperationOwner::new(BUDGET).unwrap();
    let context = owner.context();

    let value_peer = Peer::start(Script::Row(42)).await;
    let value_db = value_peer.database();
    let value_query: PgDecisionQuery<PgCheckedScalar<Option<i64>>> =
        decision_query_scalar!("SELECT $1::bigint AS value", Some(42_i64));
    assert_eq!(
        read(&value_db, context)
            .fetch_optional(value_query)
            .await
            .unwrap(),
        Some(Some(42))
    );
    assert_checked_wire(
        &value_peer,
        &value_db,
        0,
        "SELECT $1::bigint AS value",
        &[encode::INT8],
        &[Some(&42_i64.to_be_bytes()[..])],
    )
    .await;
    value_db.pool().close().await;

    let null_peer = Peer::start(Script::NullRow).await;
    let null_db = null_peer.database();
    let null_optional: PgDecisionQuery<PgCheckedScalar<Option<i64>>> =
        decision_query_scalar!("SELECT $1::bigint AS value", None::<i64>);
    assert_eq!(
        read(&null_db, context)
            .fetch_optional(null_optional)
            .await
            .unwrap(),
        Some(None)
    );
    assert_checked_wire(
        &null_peer,
        &null_db,
        0,
        "SELECT $1::bigint AS value",
        &[encode::INT8],
        &[None],
    )
    .await;
    assert_eq!(
        read(&null_db, context)
            .fetch_one(decision_query_scalar!(
                "SELECT $1::bigint AS value",
                None::<i64>,
            ))
            .await
            .unwrap(),
        None
    );
    null_db.pool().close().await;

    let empty_peer = Peer::start(Script::NoRows).await;
    let empty_db = empty_peer.database();
    let missing_optional: PgDecisionQuery<PgCheckedScalar<Option<i64>>> =
        decision_query_scalar!("SELECT $1::bigint AS value", None::<i64>);
    assert_eq!(
        read(&empty_db, context)
            .fetch_optional(missing_optional)
            .await
            .unwrap(),
        None
    );
    let missing_one = read(&empty_db, context)
        .fetch_one(decision_query_scalar!(
            "SELECT $1::bigint AS value",
            None::<i64>,
        ))
        .await
        .unwrap_err();
    let PgDecisionError::Statement(failure) = missing_one else {
        panic!("expected RowNotFound on zero rows, got {missing_one:?}");
    };
    assert!(
        matches!(failure.native(), sqlx::Error::RowNotFound),
        "expected RowNotFound, got {:?}",
        failure.native()
    );
    empty_db.pool().close().await;
}
