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
    // The settings statement binds two text arrays and serves one column.
    for (sql, oids, count, formats, refusal) in [
        (PARAMETERIZED, &[][..], 0, &[1][..], Some("08P01")),
        (PARAMETERIZED, &[INT8], 1, &[1], None),
        (APPLY, &[], 1, &[1], Some("08P01")),
        (APPLY, &[], 3, &[1], Some("08P01")),
        (APPLY, &[], 2, &[1], None),
        (APPLY, &[], 2, &[1; 2], Some("08P01")),
        (APPLY, &[], 2, &[], Some("0A000")),
        (APPLY, &[], 2, &[0], Some("0A000")),
        (APPLY, &[], 2, &[0, 1], Some("08P01")),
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
            send(&mut peer, b'P', &parse(name, APPLY, &[])),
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
    use crate::{OperationOwner, Peer, PgDecisionError, read};
    use std::time::Duration;
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decide = || read(&database, owner.context());
    let query = || sqlx::query_scalar::<_, i64>(PARAMETERIZED);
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

fn query_body(sql: &str) -> Vec<u8> {
    format!("{sql}\0").into_bytes()
}

// What every other simple Query receives: its command tag, then ReadyForQuery.
fn completed(tag: &str) -> Vec<u8> {
    let mut out = Vec::new();
    message(&mut out, b'C', format!("{tag}\0").as_bytes());
    ready(&mut out, Status::Idle);
    out
}

#[test]
fn the_exact_verification_is_answered_and_a_one_character_change_is_not() {
    let sql = crate::verification::rendered();
    let mut answered = Vec::new();
    crate::verification::reply(&mut answered);
    ready(&mut answered, Status::Idle);
    let (mut peer, _) = Conversation::start(Script::Row(1));
    assert_eq!(send(&mut peer, b'Q', &query_body(&sql)), answered);
    assert!(
        answered.starts_with(b"T"),
        "the row description comes first"
    );
    // A changed value, a changed template character and a delimiter whose
    // random part differs from the others are all ordinary simple queries.
    let random = sql
        .split_once("$t")
        .unwrap()
        .1
        .get(..32)
        .unwrap()
        .to_owned();
    let mut other = random.clone().into_bytes();
    other[0] = if other[0] == b'a' { b'b' } else { b'a' };
    let other = String::from_utf8(other).unwrap();
    let last = sql.rfind(&random).unwrap();
    let mut changed_delimiter = sql.clone();
    changed_delimiter.replace_range(last..last + random.len(), &other);
    let changed_template = format!("{}X", &sql[..sql.len() - 1]);
    for variant in [
        sql.replacen("public", "publid", 1),
        changed_template,
        changed_delimiter,
    ] {
        assert_eq!(variant.len(), sql.len(), "one character differs");
        assert!(!crate::verification::observation(&variant));
        let (mut peer, _) = Conversation::start(Script::Row(1));
        assert_eq!(
            send(&mut peer, b'Q', &query_body(&variant)),
            completed("WITH")
        );
    }
}

#[test]
fn a_prepared_verification_is_refused_and_a_silent_one_never_answers() {
    for name in ["", "s"] {
        let (mut peer, _) = Conversation::start(Script::Row(1));
        assert_eq!(
            send(&mut peer, b'P', &parse(name, VALIDATION, &[])),
            failure(BOUND_VERIFICATION)
        );
    }
    let (mut peer, _) = Conversation::start(Script::SilentVerification);
    let sql = crate::verification::rendered();
    assert!(send(&mut peer, b'Q', &query_body(&sql)).is_empty());
    assert!(
        send(&mut peer, b'S', b"").is_empty(),
        "nothing more is answered"
    );
}
