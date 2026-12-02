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
