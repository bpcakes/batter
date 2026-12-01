//! Decision reads against a scripted PostgreSQL protocol peer; no database.
//!
//! Every read runs on the canonical path, a `PgProfiledPool`, and the peer
//! answers the profile's reset, settings and verification statements as a
//! session that satisfies it. The peer records every frontend message on each
//! connection and how it ended. A complete retirement transcript records profile
//! verification, the decision through Sync and boundary EOF. The pool holds
//! nothing at once. The two deadline races that leave the reply unread can
//! observe a TCP reset. Those cases check the received messages, the deadline
//! decision and local pool disposition.
//! `statement.rs` adds what reaches the wire as that statement, the refusal of
//! drained query values before connecting, the physical cache requirement, empty
//! commands, deadline precedence, the shared budget and argument encoding errors.
//! `acknowledgement.rs` withholds the end of the response to check when rows
//! reach mappers. A pooled-query control shows the pool-return handshake.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[path = "decision_read/acknowledgement.rs"]
mod acknowledgement;
#[path = "decision_read/encode.rs"]
mod encode;
#[path = "decision_read/frontend.rs"]
mod frontend;
#[path = "support/observation.rs"]
mod observation;
#[path = "decision_read/peer.rs"]
mod peer;
#[path = "decision_read/protocol.rs"]
mod protocol;
// The adapter's own observation renderer, so the peer recognizes the profile
// verification by its exact text.
#[allow(dead_code, reason = "shared renderer; this suite uses part of it")]
#[path = "../src/profile/validation/render.rs"]
mod render;
#[path = "decision_read/statement.rs"]
mod statement;
#[path = "decision_read/verification.rs"]
mod verification;

use batter_core::operation::{Interruption, OperationContext, OperationOwner, RootDeadline};
use batter_sqlx::{
    FailureClass, PgDecisionError, PgDecisionRead, PgDecisionStage, PgProfiledPool, PgQueryHandle,
};
use frontend::Frontend;
use peer::{End, MARKER, OBSERVE, Peer, Script};
use sqlx::{
    Postgres, Row,
    postgres::{PgArguments, PgRow},
    query::QueryScalar,
};
use std::{error::Error, fmt::Debug, future::Future, pin::Pin, pin::pin, time::Duration};

const SQL: &str = "SELECT 42::bigint AS decision";
const BUDGET: Duration = Duration::from_secs(5);

fn query() -> QueryScalar<'static, Postgres, i64, PgArguments> {
    sqlx::query_scalar(SQL)
}

fn read<'pool>(
    database: &'pool PgProfiledPool,
    parent: &OperationContext,
) -> PgDecisionRead<'pool> {
    PgDecisionRead::within(database, parent, BUDGET, "decision.test").unwrap()
}

/// Every frontend message SQLx sends for one first-time prepared statement.
fn statement() -> Vec<Frontend> {
    vec![
        Frontend::NamedParse(SQL.into()),
        Frontend::Describe,
        Frontend::Sync,
        Frontend::Bind(Vec::new()),
        Frontend::Execute,
        Frontend::Close,
        Frontend::Sync,
    ]
}

fn sent_statement(messages: &[Frontend]) -> bool {
    messages.ends_with(&statement())
}

/// Check local disposition and every message the peer received through its
/// terminal read. The caller asserts the ending its scenario requires.
async fn statement_end(peer: &Peer, database: &PgProfiledPool, index: usize) -> End {
    assert_eq!(
        database.pool().size(),
        0,
        "the connection never returns to the pool"
    );
    let transcript = peer.ended(index).await;
    let messages = &transcript.messages;
    assert!(sent_statement(messages), "nothing follows: {messages:?}");
    let setup = &messages[..messages.len() - statement().len()];
    assert!(
        setup.iter().any(verification::sent),
        "profile verified first"
    );
    assert!(
        !setup.iter().any(|message| message.carries_sql(SQL)),
        "one statement"
    );
    transcript.end
}

async fn retired_after_statement(peer: &Peer, database: &PgProfiledPool, index: usize) {
    assert_eq!(
        statement_end(peer, database, index).await,
        End::BoundaryEof,
        "retired by dropping the socket"
    );
}

/// Dropping a socket with an unread reply can reset TCP. A reset is evidence
/// of the transport outcome in this race. Only EOF gives a complete transcript.
async fn ended_with_unread_reply(peer: &Peer, database: &PgProfiledPool) {
    let end = statement_end(peer, database, 0).await;
    assert!(
        matches!(end, End::BoundaryEof | End::BoundaryReset),
        "{end:?}"
    );
}

/// Poll `read` until connection `index` has recorded messages satisfying `done`.
async fn drive_until<F>(
    read: Pin<&mut F>,
    peer: &Peer,
    index: usize,
    done: impl Fn(&[Frontend]) -> bool,
) where
    F: Future,
    F::Output: Debug,
{
    tokio::select! {
        biased;
        () = peer.recorded(index, done) => {}
        result = read => panic!("decision read finished early: {result:?}"),
    }
}

async fn idle(database: &PgProfiledPool) {
    observation::before(tokio::time::Instant::now() + OBSERVE, async {
        while database.pool().num_idle() != 1 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

/// The executor drains a response before it returns a row, so the single-row
/// fetches must keep its first row, not the last one they read.
#[tokio::test]
async fn single_row_fetches_return_the_first_of_several_rows() {
    let peer = Peer::start(Script::Rows(1, 2)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let context = owner.context();
    let one = read(&database, context).fetch_one(query()).await.unwrap();
    assert_eq!(one, 1, "fetch_one returns the first row");
    let optional = read(&database, context).fetch_optional(query()).await;
    assert_eq!(
        optional.unwrap(),
        Some(1),
        "fetch_optional returns the first row"
    );
    let mapped = sqlx::query(SQL).map(|row: PgRow| row.get::<i64, _>(0));
    let first = read(&database, context).fetch_one(mapped).await.unwrap();
    assert_eq!(first, 1, "a mapped fetch_one returns the first row");
    let all = read(&database, context).fetch_all(query()).await;
    assert_eq!(all.unwrap(), [1, 2], "fetch_all keeps every row in order");
    assert_eq!(peer.accepted(), 4, "every read used its own connection");
    database.pool().close().await;
}

fn interrupted(error: &PgDecisionError, expected: Interruption, at: PgDecisionStage) {
    assert!(
        matches!(error, PgDecisionError::Interrupted { reason, stage } if *reason == expected && *stage == at),
        "{error:?}"
    );
}

#[tokio::test]
async fn every_fetch_shape_returns_its_result_and_retires_after_the_statement() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let context = owner.context();
    assert_eq!(
        read(&database, context).fetch_one(query()).await.unwrap(),
        42
    );
    retired_after_statement(&peer, &database, 0).await;
    let optional = read(&database, context).fetch_optional(query()).await;
    assert_eq!(optional.unwrap(), Some(42));
    retired_after_statement(&peer, &database, 1).await;
    let all = read(&database, context).fetch_all(query()).await;
    assert_eq!(all.unwrap(), [42]);
    retired_after_statement(&peer, &database, 2).await;
    let executed = read(&database, context).execute(sqlx::query(SQL)).await;
    assert_eq!(executed.unwrap().rows_affected(), 1);
    retired_after_statement(&peer, &database, 3).await;
    assert_eq!(peer.accepted(), 4, "every read used its own connection");
    assert!(
        context.check().is_ok(),
        "completion leaves the parent running"
    );
    database.pool().close().await;
}

#[tokio::test]
async fn pooled_query_control_records_its_pool_return_handshake() {
    let peer = Peer::start(Script::Row(7)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let queries =
        PgQueryHandle::within(database.pool(), owner.context(), BUDGET, "control", |e| e).unwrap();
    assert_eq!(queries.fetch_one(query()).await.unwrap(), 7);
    let handshake = [
        Frontend::Query("BEGIN".into()),
        Frontend::Query("ROLLBACK".into()),
    ];
    let after_statement = |messages: &[Frontend]| {
        let start = messages
            .iter()
            .position(|m| *m == Frontend::NamedParse(SQL.into()));
        start.is_some_and(|start| messages[start + statement().len()..].starts_with(&handshake))
    };
    peer.recorded(0, after_statement).await;
    assert_eq!(peer.transcript(0).end, End::Open, "returned, not retired");
    idle(&database).await;
    assert_eq!(queries.fetch_one(query()).await.unwrap(), 7);
    assert_eq!(peer.accepted(), 1, "the returned connection was reused");
    database.pool().close().await;
    assert_eq!(peer.ended(0).await.end, End::Terminated);
}

#[tokio::test]
async fn a_raw_transaction_returned_to_the_pool_is_rolled_back_before_the_decision() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let mut native = database.pool().acquire().await.unwrap();
    sqlx::raw_sql("BEGIN").execute(&mut *native).await.unwrap();
    drop(native);
    idle(&database).await;
    let owner = OperationOwner::new(BUDGET).unwrap();
    assert_eq!(
        read(&database, owner.context())
            .fetch_one(query())
            .await
            .unwrap(),
        42
    );
    retired_after_statement(&peer, &database, 0).await;
    assert_eq!(
        peer.accepted(),
        1,
        "the decision reused the returned session"
    );
    let messages = peer.transcript(0).messages;
    let begin = messages
        .iter()
        .position(|m| *m == Frontend::Query("BEGIN".into()));
    let decision = messages.len() - statement().len();
    let reset = &messages[begin.unwrap()..decision];
    assert!(
        reset.contains(&Frontend::Query("ROLLBACK".into())),
        "the release hook rolled the raw transaction back before the decision"
    );
}

#[tokio::test]
async fn native_statement_failure_is_redacted_and_retires() {
    let peer = Peer::start(Script::Error).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let error = read(&database, owner.context())
        .fetch_one(query())
        .await
        .unwrap_err();
    let PgDecisionError::Statement(failure) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(failure.class(), FailureClass::Database);
    let native = failure.native().as_database_error().unwrap();
    assert_eq!(native.code().as_deref(), Some("22012"));
    assert!(
        native.message().contains(MARKER),
        "the native cause is retained"
    );
    let text = format!("{error} {error:?}");
    assert!(!text.contains(MARKER), "{text}");
    assert_eq!(
        text,
        "PostgreSQL decision statement failed PostgreSQL decision statement failed"
    );
    assert!(error.source().is_some());
    retired_after_statement(&peer, &database, 0).await;
    database.pool().close().await;
}

#[tokio::test]
async fn acquisition_failures_never_send_the_statement() {
    let peer = Peer::start(Script::RejectLogin).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let error = read(&database, owner.context())
        .fetch_one(query())
        .await
        .unwrap_err();
    let PgDecisionError::Acquisition(failure) = &error else {
        panic!("{error:?}");
    };
    let native = failure.native().as_database_error().unwrap();
    assert_eq!(native.code().as_deref(), Some("28P01"));
    assert!(!format!("{error} {error:?}").contains(MARKER));
    assert_eq!(database.pool().size(), 0);
    let transcript = peer.ended(0).await;
    assert_eq!(transcript.messages, [Frontend::Startup]);
    assert_eq!(transcript.end, End::BoundaryEof);
    database.pool().close().await;
    let error = read(&database, owner.context())
        .fetch_one(query())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PgDecisionError::Acquisition(failure) if matches!(failure.native(), sqlx::Error::PoolClosed)),
        "{error:?}"
    );
    assert_eq!(peer.accepted(), 1, "a closed pool opens nothing");
}

#[tokio::test]
async fn interruptions_before_the_read_starts_never_connect() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let zero = PgDecisionRead::within(&database, owner.context(), Duration::ZERO, "zero");
    assert!(zero.is_err());
    drop(read(&database, owner.context()).fetch_one(query()));
    let expired = OperationOwner::at(RootDeadline::at(tokio::time::Instant::now()));
    let error = read(&database, expired.context())
        .fetch_one(query())
        .await
        .unwrap_err();
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Acquisition,
    );
    assert_eq!(
        error.to_string(),
        "PostgreSQL decision read exceeded its deadline before its statement was sent"
    );
    owner.cancel();
    let error = read(&database, owner.context())
        .execute(sqlx::query(SQL))
        .await
        .unwrap_err();
    interrupted(
        &error,
        Interruption::Cancelled,
        PgDecisionStage::Acquisition,
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(peer.accepted(), 0, "no connection was attempted");
    assert_eq!(database.pool().size(), 0);
}

#[tokio::test]
async fn interruption_while_acquiring_reports_the_acquisition_stage() {
    let started: fn(&[Frontend]) -> bool = |m| m.contains(&Frontend::Startup);
    let verifying: fn(&[Frontend]) -> bool = |m| m.iter().any(verification::sent);
    // Silent before the greeting, then silent at the profile verification,
    // whose one Query arrives and is never answered: both are acquisition,
    // before the decision statement exists.
    for (script, reached) in [
        (Script::SilentStartup, started),
        (Script::SilentVerification, verifying),
    ] {
        let peer = Peer::start(script).await;
        let database = peer.database();
        let owner = OperationOwner::new(BUDGET).unwrap();
        let mut pending = pin!(read(&database, owner.context()).fetch_one(query()));
        drive_until(pending.as_mut(), &peer, 0, reached).await;
        owner.cancel();
        let error = pending.await.unwrap_err();
        interrupted(
            &error,
            Interruption::Cancelled,
            PgDecisionStage::Acquisition,
        );
        let owner = OperationOwner::new(BUDGET).unwrap();
        let short = Duration::from_secs(2);
        let short = PgDecisionRead::within(&database, owner.context(), short, "short");
        let mut pending = pin!(short.unwrap().fetch_one(query()));
        drive_until(pending.as_mut(), &peer, 1, reached).await;
        let error = pending.await.unwrap_err();
        interrupted(
            &error,
            Interruption::DeadlineExceeded,
            PgDecisionStage::Acquisition,
        );
        assert_eq!(database.pool().size(), 0);
        for index in 0..2 {
            let transcript = peer.ended(index).await;
            assert!(
                !transcript
                    .messages
                    .iter()
                    .any(|message| message.carries_sql(SQL))
            );
            assert_eq!(transcript.end, End::BoundaryEof);
        }
    }
}

#[tokio::test]
async fn interruption_during_the_statement_reports_the_statement_stage() {
    let peer = Peer::start(Script::SilentExecution).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let mut pending = pin!(read(&database, owner.context()).fetch_one(query()));
    drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
    owner.cancel();
    let error = pending.await.unwrap_err();
    interrupted(&error, Interruption::Cancelled, PgDecisionStage::Statement);
    assert_eq!(
        error.to_string(),
        "PostgreSQL decision read cancelled after its statement may have been sent"
    );
    retired_after_statement(&peer, &database, 0).await;
    let owner = OperationOwner::new(BUDGET).unwrap();
    let short = PgDecisionRead::within(
        &database,
        owner.context(),
        Duration::from_secs(2),
        "decision.short",
    );
    let mut pending = pin!(short.unwrap().fetch_all(query()));
    drive_until(pending.as_mut(), &peer, 1, sent_statement).await;
    let error = pending.await.unwrap_err();
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Statement,
    );
    retired_after_statement(&peer, &database, 1).await;
}

#[tokio::test]
async fn result_observed_in_the_poll_that_cancels_or_expires_is_returned() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let cancelling = sqlx::query(SQL).map(|row: PgRow| {
        // SQLx has observed the whole result; cancel within this same poll.
        owner.cancel();
        row.get::<i64, _>(0)
    });
    let value = read(&database, owner.context()).fetch_one(cancelling).await;
    assert_eq!(value.unwrap(), 42);
    assert_eq!(owner.context().check(), Err(Interruption::Cancelled));
    retired_after_statement(&peer, &database, 0).await;
    let owner = OperationOwner::new(Duration::from_secs(2)).unwrap();
    let context = owner.context();
    let deadline = context.deadline().into_std();
    let expiring = sqlx::query(SQL).map(|row: PgRow| {
        // Block this poll until the deadline has passed, then return the value.
        std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(context.check(), Err(Interruption::DeadlineExceeded));
        row.get::<i64, _>(0)
    });
    let within = PgDecisionRead::within(&database, context, Duration::from_secs(20), "expiry");
    assert_eq!(within.unwrap().fetch_one(expiring).await.unwrap(), 42);
    retired_after_statement(&peer, &database, 1).await;
}

#[tokio::test]
async fn interruption_present_when_a_poll_begins_wins_over_an_unread_result() {
    let peer = Peer::start(Script::Withheld(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(2)).unwrap();
    let deadline = owner.context().deadline();
    let within = PgDecisionRead::within(
        &database,
        owner.context(),
        Duration::from_secs(20),
        "unread",
    );
    let mut pending = pin!(within.unwrap().fetch_one(query()));
    drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
    // Without polling the read, let the deadline pass and the result arrive.
    tokio::time::sleep_until(deadline + Duration::from_millis(20)).await;
    peer.release();
    peer.replied().await;
    let error = pending.await.unwrap_err();
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Statement,
    );
    ended_with_unread_reply(&peer, &database).await;
}
