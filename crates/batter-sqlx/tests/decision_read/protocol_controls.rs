use super::*;

/// Drive decoded frontend bodies through the same reply machine as the socket.
fn send(peer: &mut Conversation, tag: u8, body: &[u8]) -> Vec<u8> {
    let wire = Wire::decode(tag, body).unwrap();
    let mut out = Vec::new();
    peer.respond(&wire, &mut out);
    out
}

fn parse(name: &str, sql: &str, oids: &[u32]) -> Vec<u8> {
    let mut body = format!("{name}\0{sql}\0").into_bytes();
    body.extend_from_slice(&u16::try_from(oids.len()).unwrap().to_be_bytes());
    for oid in oids {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    body
}

fn bind(count: u16, result_formats: &[u16]) -> Vec<u8> {
    let mut body = vec![0, 0, 0, 0]; // unnamed portal and statement, default input formats
    body.extend_from_slice(&count.to_be_bytes());
    for _ in 0..count {
        body.extend_from_slice(&(-1_i32).to_be_bytes()); // SQL NULL
    }
    body.extend_from_slice(&u16::try_from(result_formats.len()).unwrap().to_be_bytes());
    for format in result_formats {
        body.extend_from_slice(&format.to_be_bytes());
    }
    body
}

fn failure(code: &str) -> Vec<u8> {
    let mut out = Vec::new();
    error(&mut out, "ERROR", code);
    out
}

#[test]
fn bind_must_match_the_prepared_parameters_and_served_columns() {
    let (mut peer, _) = Conversation::start(Script::Row(1));
    for (sql, oids, count, formats, refusal) in [
        (PARAMETERIZED, &[][..], 0, &[1][..], Some("08P01")),
        (PARAMETERIZED, &[INT8], 1, &[1], None),
        (VALIDATION, &[], 2, &[1], Some("08P01")),
        (VALIDATION, &[], 4, &[1], Some("08P01")),
        (VALIDATION, &[], 3, &[1], None),
        (VALIDATION, &[], 3, &[1; 10], None),
        (VALIDATION, &[], 3, &[1; 2], Some("08P01")),
        (VALIDATION, &[], 3, &[], Some("0A000")),
        (VALIDATION, &[], 3, &[0], Some("0A000")),
        (
            VALIDATION,
            &[],
            3,
            &[1, 1, 1, 1, 1, 0, 1, 1, 1, 1],
            Some("0A000"),
        ),
    ] {
        assert_eq!(send(&mut peer, b'P', &parse("", sql, oids)), b"1\0\0\0\x04");
        let reply = send(&mut peer, b'B', &bind(count, formats));
        match refusal {
            Some(code) => assert_eq!(reply, failure(code)),
            None => assert_eq!(reply, b"2\0\0\0\x04"),
        }
        send(&mut peer, b'S', b"");
    }
}

#[test]
fn named_parse_preserves_an_occupied_statement_and_unnamed_parse_replaces_it() {
    for name in ["s", ""] {
        let (mut peer, _) = Conversation::start(Script::Row(1));
        let describe = format!("S{name}\0");
        assert_eq!(
            send(&mut peer, b'P', &parse(name, VALIDATION, &[])),
            b"1\0\0\0\x04"
        );
        let original = send(&mut peer, b'D', describe.as_bytes());
        let reply = send(&mut peer, b'P', &parse(name, "SELECT 1", &[]));
        if name.is_empty() {
            assert_eq!(reply, b"1\0\0\0\x04");
            assert_ne!(send(&mut peer, b'D', describe.as_bytes()), original);
        } else {
            assert_eq!(reply, failure("42P05"));
            assert!(send(&mut peer, b'D', describe.as_bytes()).is_empty());
            send(&mut peer, b'S', b"");
            assert_eq!(send(&mut peer, b'D', describe.as_bytes()), original);
        }
    }
}

#[tokio::test]
async fn decision_read_resupplies_the_parameter_required_by_its_sql() {
    use crate::{OperationOwner, Peer, PgDecisionError, PgDecisionQuery, read};
    use std::time::Duration;
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decide = || read(&database, owner.context());
    let query = || PgDecisionQuery::scalar::<i64>(PARAMETERIZED);
    assert_eq!(decide().fetch_one(query().bind(42_i64)).await.unwrap(), 42);
    let transcript = peer.ended(0).await;
    assert_eq!(transcript.end, crate::End::BoundaryEof);
    let bind = transcript
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            crate::Frontend::Bind(arguments) => Some(arguments),
            _ => None,
        });
    assert_eq!(
        bind.unwrap().as_slice(),
        [crate::frontend::Argument {
            format: crate::frontend::Format::Binary,
            value: Some(42_i64.to_be_bytes().to_vec())
        }]
    );
    let Err(PgDecisionError::Statement(failure)) = decide().fetch_one(query()).await else {
        panic!("missing parameter must fail");
    };
    assert_eq!(
        failure
            .native()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("08P01")
    );
}

#[tokio::test]
async fn parameter_count_overflow_reports_arguments_without_connecting() {
    use crate::{OperationOwner, Peer, PgDecisionError, PgDecisionQuery, read};
    use std::time::Duration;
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let overflow = (0..=usize::from(u16::MAX))
        .fold(PgDecisionQuery::scalar::<i64>(PARAMETERIZED), |query, _| {
            query.bind(1_i16)
        });
    let error = read(&database, owner.context())
        .fetch_one(overflow)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PgDecisionError::Arguments(failure)
            if matches!(failure.native(), sqlx::Error::Encode(_))),
        "{error:?}"
    );
    assert_eq!(peer.accepted(), 0, "never connects when arguments overflow");
    assert_eq!(database.pool().size(), 0);
    database.pool().close().await;
}

#[tokio::test]
async fn checked_constructors_outlive_temporary_sql_strings_when_executed() {
    use crate::{OperationOwner, Peer, PgDecisionQuery, read};
    use batter_sqlx::{PgDecisionColumn, PgDecisionScalar};
    use std::time::Duration;

    fn make_scalar() -> PgDecisionQuery<PgDecisionScalar<i64>> {
        let local = String::from(PARAMETERIZED);
        PgDecisionQuery::scalar::<i64>(sqlx::AssertSqlSafe(local.as_str())).bind(42_i64)
    }

    fn make_column() -> PgDecisionQuery<PgDecisionColumn<i64>> {
        let local = String::from(PARAMETERIZED);
        PgDecisionQuery::column::<i64>(sqlx::AssertSqlSafe(local.as_str()), "value").bind(42_i64)
    }

    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let scalar = make_scalar();
    let column = make_column();
    assert_eq!(
        read(&database, owner.context())
            .fetch_one(scalar)
            .await
            .unwrap(),
        42
    );
    assert_eq!(
        read(&database, owner.context())
            .fetch_one(column)
            .await
            .unwrap(),
        42
    );
    database.pool().close().await;
}

#[test]
fn discard_all_releases_named_statements_while_other_simple_queries_keep_them() {
    let (mut peer, _) = Conversation::start(Script::Row(1));
    let named = parse("s", "SELECT 1", &[]);
    for name in ["s", ""] {
        send(&mut peer, b'P', &parse(name, "SELECT 1", &[]));
    }
    send(&mut peer, b'S', b"");
    send(&mut peer, b'Q', b"ROLLBACK\0");
    assert_eq!(send(&mut peer, b'D', b"S\0"), failure("26000"));
    send(&mut peer, b'S', b"");
    assert_eq!(send(&mut peer, b'P', &named), failure("42P05"));
    send(&mut peer, b'S', b"");
    send(&mut peer, b'Q', b"DISCARD ALL\0");
    assert_eq!(send(&mut peer, b'D', b"Ss\0"), failure("26000"));
    send(&mut peer, b'S', b"");
    assert_eq!(send(&mut peer, b'P', &named), b"1\0\0\0\x04");
}

fn jsonb_wire(value: &serde_json::Value) -> Vec<u8> {
    let mut out = vec![1_u8];
    out.extend_from_slice(&serde_json::to_vec(value).unwrap());
    out
}

async fn baseline_acquisition() -> Vec<crate::Frontend> {
    let peer = crate::Peer::start(Script::Row(1)).await;
    let database = peer.database();
    drop(database.pool().acquire().await.unwrap().detach());
    let messages = peer.ended(0).await.messages;
    database.pool().close().await;
    messages
}

fn assert_exact_decision_transcript(
    messages: &[crate::Frontend],
    acquisition: &[crate::Frontend],
    sql: &str,
    expected_bind: Vec<crate::frontend::Argument>,
) {
    use crate::Frontend;
    let mut expected = acquisition.to_vec();
    expected.extend([
        Frontend::NamedParse(sql.into()),
        Frontend::Describe,
        Frontend::Sync,
        Frontend::Bind(expected_bind),
        Frontend::Execute,
        Frontend::Close,
        Frontend::Sync,
    ]);
    assert_eq!(messages, expected.as_slice());
}

#[tokio::test]
async fn jsonb_parameters_null_arrays_and_large_documents_dispatch_once_without_catalog_queries() {
    use crate::{
        End, OperationOwner, Peer, PgDecisionQuery,
        encode::{JSONB, JSONB_ARRAY, array},
        frontend::{Argument, Format},
        read,
    };
    use serde_json::{Value, json};
    use std::time::Duration;

    const JSONB_SQL: &str = "SELECT decide_authority($1, $2, $3, $4, $5)";

    let acquisition = baseline_acquisition().await;
    let small = json!({"channel": "primary", "attempt": 2});
    let entries: Vec<Value> = (0..4_096)
        .map(|i| json!({"index": i, "token": "0123456789abcdef0123456789abcdef0123456789abcdef", "active": i % 2 == 0}))
        .collect();
    let large = json!({"kind": "authority_context", "items": entries});
    let expected_large = jsonb_wire(&large);
    assert!(expected_large.len() > 256 * 1024, "large jsonb > 256 KiB");
    let array_items = [Some(json!({"step": 1})), None];
    let binary = |bytes| Argument {
        format: Format::Binary,
        value: bytes,
    };
    let expected_bind = vec![
        binary(Some(jsonb_wire(&small))),
        binary(None),
        binary(Some(b"\x01null".to_vec())),
        binary(Some(expected_large)),
        binary(Some(array(
            JSONB,
            &[Some(b"\x01{\"step\":1}".to_vec()), None],
        ))),
    ];

    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let query = PgDecisionQuery::scalar::<i64>(JSONB_SQL)
        .bind(&small)
        .bind(None::<Value>)
        .bind(Value::Null)
        .bind(&large)
        .bind(&array_items[..]);
    assert_eq!(
        read(&database, owner.context())
            .fetch_one(query)
            .await
            .unwrap(),
        42
    );
    assert_eq!(database.pool().size(), 0, "connection retired immediately");
    assert_eq!(peer.accepted(), 1, "single physical session");

    let transcript = peer.ended(0).await;
    assert_eq!(transcript.end, End::BoundaryEof);
    assert_eq!(
        transcript.parsed.last(),
        Some(&(
            JSONB_SQL.into(),
            vec![JSONB, JSONB, JSONB, JSONB, JSONB_ARRAY]
        ))
    );
    assert_exact_decision_transcript(&transcript.messages, &acquisition, JSONB_SQL, expected_bind);
    database.pool().close().await;
}

#[tokio::test]
async fn jsonb_stale_plan_execute_errors_dispatch_once_and_retire() {
    use crate::{
        End, OBSERVE, OperationOwner, Peer, PgDecisionError, PgDecisionQuery,
        frontend::{Argument, Format},
        peer::StalePlan,
        read,
    };
    use serde_json::{Value, json};

    const JSONB_DECIDE: &str = "SELECT decide_authority($1, $2)";
    let acquisition = baseline_acquisition().await;
    let gate = json!({"gate": "open"});
    let two_args = vec![
        Argument {
            format: Format::Binary,
            value: Some(jsonb_wire(&gate)),
        },
        Argument {
            format: Format::Binary,
            value: None,
        },
    ];

    for (reason, expected_code) in [
        (StalePlan::ChangedResultType, "0A000"),
        (StalePlan::MissingStatement, "26000"),
    ] {
        // Execute-phase error after BindComplete must never resend.
        let peer = Peer::start(Script::StalePlanExecute(reason)).await;
        let database = peer.database();
        let owner = OperationOwner::new(OBSERVE).unwrap();
        let outcome = read(&database, owner.context())
            .fetch_one(
                PgDecisionQuery::scalar::<i64>(JSONB_DECIDE)
                    .bind(&gate)
                    .bind(None::<Value>),
            )
            .await;
        let transcript = peer.ended(0).await;
        assert_eq!(transcript.end, End::BoundaryEof);
        assert_eq!(database.pool().size(), 0);
        assert_eq!(
            peer.accepted(),
            1,
            "jsonb bind never opens a second session"
        );
        assert_exact_decision_transcript(
            &transcript.messages,
            &acquisition,
            JSONB_DECIDE,
            two_args.clone(),
        );
        let Err(PgDecisionError::Statement(failure)) = outcome else {
            panic!("expected Execute-phase failure, got {outcome:?}");
        };
        assert_eq!(
            failure
                .native()
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some(expected_code)
        );
        database.pool().close().await;
    }
}

#[tokio::test]
async fn jsonb_stale_plan_bind_reprepares_at_most_once_and_retires() {
    use crate::{
        End, Frontend, OBSERVE, OperationOwner, Peer, PgDecisionError, PgDecisionQuery,
        frontend::{Argument, Format},
        peer::{StaleBindFailures, StalePlan},
        read,
    };
    use serde_json::{Value, json};

    const JSONB_DECIDE: &str = "SELECT decide_authority($1, $2)";
    let acquisition = baseline_acquisition().await;
    let gate = json!({"gate": "open"});
    let two_args = vec![
        Argument {
            format: Format::Binary,
            value: Some(jsonb_wire(&gate)),
        },
        Argument {
            format: Format::Binary,
            value: None,
        },
    ];

    for (reason, expected_code) in [
        (StalePlan::ChangedResultType, "0A000"),
        (StalePlan::MissingStatement, "26000"),
    ] {
        let peer = Peer::start(Script::StalePlanBind(reason, StaleBindFailures::Always)).await;
        let database = peer.database();
        let owner = OperationOwner::new(OBSERVE).unwrap();
        let outcome = read(&database, owner.context())
            .fetch_one(
                PgDecisionQuery::scalar::<i64>(JSONB_DECIDE)
                    .bind(&gate)
                    .bind(None::<Value>),
            )
            .await;
        let transcript = peer.ended(0).await;
        assert_eq!(transcript.end, End::BoundaryEof);
        assert_eq!(database.pool().size(), 0);
        assert_eq!(peer.accepted(), 1);
        let single_attempt = [
            Frontend::NamedParse(JSONB_DECIDE.into()),
            Frontend::Describe,
            Frontend::Sync,
            Frontend::Bind(two_args.clone()),
            Frontend::Execute,
            Frontend::Close,
            Frontend::Sync,
        ];
        let mut expected = acquisition.clone();
        expected.extend(single_attempt.clone());
        if matches!(reason, StalePlan::ChangedResultType) {
            expected.extend([Frontend::Close, Frontend::Sync]);
        }
        expected.extend(single_attempt);
        assert_eq!(transcript.messages, expected);
        let Err(PgDecisionError::Statement(failure)) = outcome else {
            panic!("expected second Bind failure without further retry, got {outcome:?}");
        };
        assert_eq!(
            failure
                .native()
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some(expected_code)
        );
        database.pool().close().await;
    }
}

#[tokio::test]
async fn jsonb_empty_sql_and_truncated_describe_dispatch_once_and_retire() {
    use crate::{
        End, OBSERVE, OperationOwner, Peer, PgDecisionError, PgDecisionQuery,
        frontend::{Argument, Format},
        read,
    };
    use serde_json::json;

    let acquisition = baseline_acquisition().await;
    let gate = json!({"gate": "open"});
    let one_arg = vec![Argument {
        format: Format::Binary,
        value: Some(jsonb_wire(&gate)),
    }];

    // PostgreSQL 18 retains declared Parse parameter OIDs on empty SQL, so Bind
    // succeeds and Execute returns EmptyQueryResponse -> NoCommand.
    let peer = Peer::start(Script::Empty).await;
    let database = peer.database();
    let owner = OperationOwner::new(OBSERVE).unwrap();
    let empty = read(&database, owner.context())
        .execute(PgDecisionQuery::new("").bind(&gate))
        .await;
    assert!(
        matches!(empty, Err(PgDecisionError::NoCommand)),
        "{empty:?}"
    );
    let transcript = peer.ended(0).await;
    assert_eq!(transcript.end, End::BoundaryEof);
    assert_eq!(database.pool().size(), 0);
    assert_eq!(peer.accepted(), 1, "empty SQL never opens a second session");
    assert_exact_decision_transcript(&transcript.messages, &acquisition, "", one_arg.clone());
    database.pool().close().await;

    // Fault script: Describe omits parameter OIDs, exercising apply_patches(&[])
    // without panicking before Bind refuses with 08P01.
    let peer = Peer::start(Script::TruncatedDescribe).await;
    let database = peer.database();
    let owner = OperationOwner::new(OBSERVE).unwrap();
    let truncated = read(&database, owner.context())
        .execute(PgDecisionQuery::new("SELECT $1").bind(&gate))
        .await;
    let transcript = peer.ended(0).await;
    assert_eq!(transcript.end, End::BoundaryEof);
    assert_eq!(database.pool().size(), 0);
    assert_eq!(
        peer.accepted(),
        1,
        "truncated Describe never opens a second session"
    );
    assert_exact_decision_transcript(&transcript.messages, &acquisition, "SELECT $1", one_arg);
    let Err(PgDecisionError::Statement(failure)) = truncated else {
        panic!("expected 08P01 refusal after truncated Describe, got {truncated:?}");
    };
    assert_eq!(
        failure
            .native()
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("08P01")
    );
    database.pool().close().await;

    let peer = Peer::start(Script::Row(1)).await;
    let database = peer.database();
    let owner = OperationOwner::new(OBSERVE).unwrap();
    let over_deep = (0..128).fold(serde_json::Value::Null, |v, _| {
        serde_json::Value::Array(vec![v])
    });
    let deep_err = read(&database, owner.context())
        .fetch_one(PgDecisionQuery::scalar::<i64>("SELECT $1").bind(over_deep))
        .await;
    assert!(matches!(deep_err, Err(PgDecisionError::Arguments(_))));
    assert_eq!(peer.accepted(), 0, "over-deep jsonb never connects");
    database.pool().close().await;
}

#[test]
fn describe_encodes_unsigned_parameter_counts_past_i16_max() {
    const COUNT: usize = 40_000;
    let (mut peer, _) = Conversation::start(Script::Row(1));
    let oids = vec![INT8; COUNT];
    assert_eq!(
        send(&mut peer, b'P', &parse("wide", "SELECT 1", &oids)),
        b"1\0\0\0\x04"
    );
    let described = send(&mut peer, b'D', b"Swide\0");
    assert_eq!(described[0], b't');
    let body_len =
        usize::try_from(i32::from_be_bytes(described[1..5].try_into().unwrap())).unwrap();
    assert_eq!(body_len, 4 + 2 + COUNT * 4);
    assert_eq!(
        u16::from_be_bytes(described[5..7].try_into().unwrap()),
        u16::try_from(COUNT).unwrap()
    );
}
