//! What reaches the wire as the decision statement, and when the clock wins.
use super::{
    End, Frontend, Interruption, OperationOwner, Peer, PgDecisionError, PgDecisionRead,
    PgDecisionStage, PgProfiledPool, PgRow, Row, Script, VALIDATION, drive_until, interrupted,
    query, read, retired_after_statement, sent_statement,
};
use std::{pin::pin, time::Duration};

/// Two commands in one text: only SQLx's simple query protocol would run both.
const TWO: &str = "SELECT 1::bigint; SELECT 2::bigint";

#[tokio::test]
async fn values_whose_arguments_were_taken_are_refused_before_anything_is_sent() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let context = owner.context();
    let mut plain = sqlx::query(TWO);
    let mut mapped = sqlx::query(TWO).map(|row: PgRow| row.get::<i64, _>(0));
    let mut scalar = sqlx::query_scalar::<_, i64>(TWO);
    // Any caller can drain a sealed value through SQLx's public `Execute` trait.
    assert!(sqlx::Execute::take_arguments(&mut plain).unwrap().is_some());
    assert!(
        sqlx::Execute::take_arguments(&mut mapped)
            .unwrap()
            .is_some()
    );
    assert!(
        sqlx::Execute::take_arguments(&mut scalar)
            .unwrap()
            .is_some()
    );
    let refusals = [
        read(&database, context).execute(plain).await.unwrap_err(),
        read(&database, context)
            .fetch_optional(mapped)
            .await
            .unwrap_err(),
        read(&database, context)
            .fetch_one(scalar)
            .await
            .unwrap_err(),
    ];
    for error in refusals {
        assert!(
            matches!(error, PgDecisionError::ArgumentsTaken),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "PostgreSQL decision read refused a query without bind arguments; nothing was sent"
        );
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(peer.accepted(), 0, "nothing was acquired or sent");
    assert_eq!(database.pool().size(), 0);
    assert!(context.check().is_ok());
}

#[tokio::test]
async fn a_two_command_text_with_arguments_reaches_the_server_only_as_one_prepared_statement() {
    let peer = Peer::start(Script::Row(1)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decide = || read(&database, owner.context());
    // The peer answers whatever it is sent; PostgreSQL refuses such a Parse
    // with SQLSTATE 42601 before running either command (live-tested).
    decide().execute(sqlx::query(TWO)).await.unwrap();
    one_prepared_statement(&peer, &database, 0).await;
    let mapped = sqlx::query(TWO).map(|row: PgRow| row.get::<i64, _>(0));
    assert_eq!(decide().fetch_one(mapped).await.unwrap(), 1);
    one_prepared_statement(&peer, &database, 1).await;
    let scalar = sqlx::query_scalar::<_, i64>(TWO);
    assert_eq!(decide().fetch_all(scalar).await.unwrap(), [1]);
    one_prepared_statement(&peer, &database, 2).await;
}

/// Connection `index` verified the profile, then received `TWO` only through
/// Parse, Bind and Execute, wrote no simple Query after it and closed, and the
/// pool holds nothing.
async fn one_prepared_statement(peer: &Peer, database: &PgProfiledPool, index: usize) {
    assert_eq!(database.pool().size(), 0, "the connection never returns");
    let transcript = peer.ended(index).await;
    let messages = &transcript.messages;
    let parsed = Frontend::Parse(TWO.into());
    assert!(
        messages.contains(&parsed),
        "extended protocol: {messages:?}"
    );
    let start = messages.iter().position(|m| *m == parsed).unwrap();
    assert!(
        !messages[start..]
            .iter()
            .any(|m| matches!(m, Frontend::Query(_))),
        "a decision read writes no simple Query message"
    );
    let prepared = [
        parsed,
        Frontend::Describe,
        Frontend::Sync,
        Frontend::Bind,
        Frontend::Execute,
        Frontend::Close,
        Frontend::Sync,
    ];
    assert_eq!(messages[start..], prepared, "one statement, then nothing");
    let verification = Frontend::Parse(VALIDATION.into());
    assert!(
        messages[..start].contains(&verification),
        "profile verified first"
    );
    assert_eq!(transcript.end, End::Closed);
}

/// The deadline passes by less than a timer tick while the whole result waits
/// in the socket. Tokio rounds a timer up to its next millisecond tick, so the
/// boundary's own timer has not fired and only the exact check before the poll
/// sees the deadline. A deadline that falls exactly on a tick leaves no such gap
/// (the timer fires with it), so that attempt is repeated with a new deadline.
#[tokio::test]
async fn a_deadline_passed_within_a_timer_tick_wins_over_a_written_result() {
    for _ in 0..3 {
        let peer = Peer::start(Script::Withheld(42)).await;
        let database = peer.database();
        let owner = OperationOwner::new(Duration::from_secs(30)).unwrap();
        let deadline = owner.context().deadline();
        let within =
            PgDecisionRead::within(&database, owner.context(), Duration::from_secs(60), "tick");
        let mut pending = pin!(within.unwrap().fetch_one(query()));
        drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
        // The whole result is in the client's socket; the read has not polled since.
        peer.release();
        peer.replied().await;
        tokio::time::pause();
        let mut timer = pin!(tokio::time::sleep_until(deadline));
        tokio::time::advance(deadline - tokio::time::Instant::now()).await;
        assert_eq!(owner.context().check(), Err(Interruption::DeadlineExceeded));
        if futures_util::poll!(timer.as_mut()).is_ready() {
            tokio::time::resume();
            continue;
        }
        let error = pending.await.unwrap_err();
        tokio::time::resume();
        interrupted(
            &error,
            Interruption::DeadlineExceeded,
            PgDecisionStage::Statement,
        );
        retired_after_statement(&peer, &database, 0).await;
        return;
    }
    panic!("three deadlines fell exactly on a timer tick");
}
