//! Protocol and runtime-guard tests for compile-time-checked decision query
//! macros (`decision_query_execute!`, `decision_query_scalar!`,
//! `decision_query_as!`).
use super::{
    End, Frontend, OperationOwner, Peer, PgDecisionError, PgProfiledPool, Script, VALIDATION, read,
};
use crate::{encode, peer::RowShape};
use batter_sqlx::{
    PgCheckedExecute, PgCheckedRow, PgCheckedScalar, PgDecisionQuery, decision_query_as,
    decision_query_execute, decision_query_scalar,
};
use std::{cell::Cell, time::Duration};

const BUDGET: Duration = Duration::from_secs(20);

mod nested {
    #[derive(Debug, Eq, PartialEq)]
    pub struct QualifiedRow {
        pub value: i64,
    }
}

#[derive(Debug, Eq, PartialEq)]
struct MultiRow {
    value: i64,
    note: Option<String>,
    r#type: String,
}

async fn assert_checked_wire(
    peer: &Peer,
    database: &PgProfiledPool,
    index: usize,
    expected_sql: &str,
    expected_oids: &[u32],
    expected_arg_count: usize,
) {
    assert_eq!(database.pool().size(), 0, "connection retired immediately");
    let transcript = peer.ended(index).await;
    assert_eq!(transcript.end, End::BoundaryEof);
    let parsed = Frontend::NamedParse(expected_sql.into());
    let start = transcript
        .messages
        .iter()
        .position(|message| *message == parsed)
        .expect("statement sent via named Parse");
    let setup = &transcript.messages[..start];
    assert!(
        setup.contains(&Frontend::NamedParse(VALIDATION.into())),
        "profile verified first"
    );
    let tail = &transcript.messages[start..];
    assert_eq!(tail.len(), 7, "extended protocol batch only: {tail:?}");
    assert_eq!(tail[0], parsed);
    assert_eq!(tail[1], Frontend::Describe);
    assert_eq!(tail[2], Frontend::Sync);
    match &tail[3] {
        Frontend::Bind(args) => assert_eq!(args.len(), expected_arg_count),
        other => panic!("expected Bind, got {other:?}"),
    }
    assert_eq!(tail[4], Frontend::Execute);
    assert_eq!(tail[5], Frontend::Close);
    assert_eq!(tail[6], Frontend::Sync);
    let (_, oids) = transcript
        .parsed
        .iter()
        .find(|(sql, _)| sql == expected_sql)
        .expect("parsed decision entry");
    assert_eq!(oids.as_slice(), expected_oids);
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
        0,
    )
    .await;

    // Concatenated literals and borrowed temporary arguments live cleanly across check + bind.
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
        1,
    )
    .await;

    // External SQL file source matches the exact same checked wire contract.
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
        1,
    )
    .await;
    database.pool().close().await;
}

#[tokio::test]
async fn checked_execute_macros_preserve_protocol_and_evaluation_order() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let context = owner.context();

    // Checked execute query with borrowed temporaries and exact-once left-to-right evaluation.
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
        read(&database, context)
            .execute(exec_query)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_checked_wire(
        &peer,
        &database,
        0,
        "SELECT pg_notify($1::text, $2::text)",
        &[encode::TEXT, encode::TEXT],
        2,
    )
    .await;

    // Void DO block execute query (zero parameters).
    let do_query = decision_query_execute!("DO $$ BEGIN NULL; END $$");
    assert_eq!(
        read(&database, context)
            .execute(do_query)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert_checked_wire(&peer, &database, 1, "DO $$ BEGIN NULL; END $$", &[], 0).await;
    database.pool().close().await;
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

    let row_err = read(&database, context)
        .fetch_optional(decision_query_as!(
            self::nested::QualifiedRow { value },
            file = "tests/decision_read/checked_scalar.sql",
            1_i64,
        ))
        .await
        .unwrap_err();
    assert!(matches!(row_err, PgDecisionError::MultipleRows));

    let all = read(&database, context)
        .fetch_all(decision_query_as!(
            self::nested::QualifiedRow { value },
            r#"SELECT 42::bigint AS "value!""#,
        ))
        .await
        .unwrap();
    assert_eq!(
        all,
        [
            nested::QualifiedRow { value: 10 },
            nested::QualifiedRow { value: 20 }
        ]
    );
    database.pool().close().await;

    let empty = Peer::start(Script::Empty).await;
    let database = empty.database();
    let no_cmd = read(&database, context)
        .execute(decision_query_execute!("DO $$ BEGIN NULL; END $$"))
        .await
        .unwrap_err();
    assert!(matches!(no_cmd, PgDecisionError::NoCommand));
    database.pool().close().await;
}

#[tokio::test]
async fn checked_row_decodes_override_and_raw_ident_columns_and_rejects_runtime_drift() {
    let multi_query = || -> PgDecisionQuery<PgCheckedRow<MultiRow>> {
        let local_note = String::from("ok");
        decision_query_as!(
            MultiRow {
                value,
                note,
                r#type,
            },
            r#"SELECT $1::bigint AS "value!", $2::text AS "note", $3::text AS "type!""#,
            42_i64,
            local_note.as_str(),
            format!("send-{}", 1).as_str(),
        )
    };

    let peer = Peer::start(Script::RowShape(RowShape::MultiValid)).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let row = read(&database, owner.context())
        .fetch_one(multi_query())
        .await
        .unwrap();
    assert_eq!(
        row,
        MultiRow {
            value: 42,
            note: None,
            r#type: "send".into(),
        }
    );
    assert_checked_wire(
        &peer,
        &database,
        0,
        r#"SELECT $1::bigint AS "value!", $2::text AS "note", $3::text AS "type!""#,
        &[encode::INT8, encode::TEXT, encode::TEXT],
        3,
    )
    .await;
    database.pool().close().await;

    for (shape, expected_not_found) in [
        (RowShape::ExtraColumn, None),
        (RowShape::MissingColumn, Some("type")),
        (RowShape::AmbiguousColumn, None),
        (RowShape::MalformedSuffix, Some("value")),
        (RowShape::WrongType, None),
        (RowShape::NullWrongType, None),
    ] {
        let peer = Peer::start(Script::RowShape(shape)).await;
        let database = peer.database();
        let error = read(&database, owner.context())
            .fetch_one(multi_query())
            .await
            .unwrap_err();
        let PgDecisionError::Statement(failure) = error else {
            panic!("expected Statement error for {shape:?}, got {error:?}");
        };
        match expected_not_found {
            Some(column) => assert!(
                matches!(failure.native(), sqlx::Error::ColumnNotFound(name) if name == column),
                "expected ColumnNotFound({column}) for {shape:?}, got {:?}",
                failure.native()
            ),
            None => assert!(
                matches!(failure.native(), sqlx::Error::ColumnDecode { .. }),
                "expected ColumnDecode for {shape:?}, got {:?}",
                failure.native()
            ),
        }
        assert_eq!(database.pool().size(), 0, "retired after {shape:?}");
        database.pool().close().await;
    }
}
