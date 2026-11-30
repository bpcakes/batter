//! Decision reads against a scripted PostgreSQL protocol peer; no database.
//!
//! The peer records every frontend message on each connection and how the
//! connection ended. Each case shows that nothing follows the decision
//! statement on its session (the transcript ends at the statement's Sync and
//! the socket closes without Terminate) and that the connection never returns
//! to the pool (the pool holds nothing at once, and every read opens a new
//! connection). A pooled-query control on the same peer shows that a
//! pool-return handshake would appear in the transcript.
#![allow(clippy::unwrap_used, reason = "a panic fails the test")]
#![allow(clippy::missing_assert_message, reason = "test names locate failures")]

#[path = "decision_read/peer.rs"]
mod peer;

use batter_core::operation::{Interruption, OperationContext, OperationOwner, RootDeadline};
use batter_sqlx::{FailureClass, PgDecisionError, PgDecisionRead, PgDecisionStage, PgQueryHandle};
use peer::{End, Frontend, MARKER, Peer, Script};
use sqlx::{
    PgPool, Postgres, Row,
    postgres::{PgArguments, PgRow},
    query::QueryScalar,
};
use std::{error::Error, fmt::Debug, future::Future, pin::pin, time::Duration};

const SQL: &str = "SELECT 42::bigint AS decision";
const BUDGET: Duration = Duration::from_secs(5);

fn query() -> QueryScalar<'static, Postgres, i64, PgArguments> {
    sqlx::query_scalar(SQL)
}

fn read<'pool>(pool: &'pool PgPool, parent: &OperationContext) -> PgDecisionRead<'pool> {
    PgDecisionRead::within(pool, parent, BUDGET, "decision.test").unwrap()
}

/// Every frontend message SQLx sends for one first-time prepared statement.
fn statement() -> Vec<Frontend> {
    vec![
        Frontend::Startup,
        Frontend::Parse(SQL.into()),
        Frontend::Describe,
        Frontend::Sync,
        Frontend::Bind,
        Frontend::Execute,
        Frontend::Close,
        Frontend::Sync,
    ]
}

/// The pool holds nothing as soon as the read returns, and connection `index`
/// received the statement and nothing after it before its socket closed.
async fn retired_after_statement(peer: &Peer, pool: &PgPool, index: usize) {
    assert_eq!(pool.size(), 0, "the connection never returns to the pool");
    let transcript = peer.ended(index).await;
    assert_eq!(
        transcript.messages,
        statement(),
        "nothing follows the statement"
    );
    assert_eq!(
        transcript.end,
        End::Closed,
        "retired by dropping the socket"
    );
}

/// Poll `read` until connection `index` has recorded `count` messages.
async fn drive_until<F>(read: std::pin::Pin<&mut F>, peer: &Peer, index: usize, count: usize)
where
    F: Future,
    F::Output: Debug,
{
    tokio::select! {
        biased;
        () = peer.recorded(index, count) => {}
        result = read => panic!("decision read finished early: {result:?}"),
    }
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
    let pool = peer.pool();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let context = owner.context();
    assert_eq!(read(&pool, context).fetch_one(query()).await.unwrap(), 42);
    retired_after_statement(&peer, &pool, 0).await;
    let optional = read(&pool, context).fetch_optional(query()).await.unwrap();
    assert_eq!(optional, Some(42));
    retired_after_statement(&peer, &pool, 1).await;
    assert_eq!(read(&pool, context).fetch_all(query()).await.unwrap(), [42]);
    retired_after_statement(&peer, &pool, 2).await;
    let executed = read(&pool, context)
        .execute(sqlx::query(SQL))
        .await
        .unwrap();
    assert_eq!(executed.rows_affected(), 1);
    retired_after_statement(&peer, &pool, 3).await;
    assert_eq!(peer.accepted(), 4, "every read opened its own connection");
    assert!(
        context.check().is_ok(),
        "completion leaves the parent running"
    );
    pool.close().await;
}

#[tokio::test]
async fn pooled_query_control_records_its_pool_return_handshake() {
    let peer = Peer::start(Script::Row(7)).await;
    let pool = peer.pool();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let queries =
        PgQueryHandle::within(&pool, owner.context(), BUDGET, "decision.control", |e| e).unwrap();
    assert_eq!(queries.fetch_one(query()).await.unwrap(), 7);
    let mut handshake = statement();
    handshake.extend([
        Frontend::Query("BEGIN".into()),
        Frontend::Query("ROLLBACK".into()),
        Frontend::Sync,
    ]);
    peer.recorded(0, handshake.len()).await;
    let transcript = peer.transcript(0);
    assert_eq!(
        transcript.messages, handshake,
        "pool return follows the result"
    );
    assert_eq!(transcript.end, End::Open);
    tokio::time::timeout(BUDGET, async {
        while pool.num_idle() != 1 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(queries.fetch_one(query()).await.unwrap(), 7);
    assert_eq!(peer.accepted(), 1, "the returned connection was reused");
    pool.close().await;
    assert_eq!(peer.ended(0).await.end, End::Terminated);
}

#[tokio::test]
async fn native_statement_failure_is_redacted_and_retires() {
    let peer = Peer::start(Script::Error).await;
    let pool = peer.pool();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let error = read(&pool, owner.context())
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
    retired_after_statement(&peer, &pool, 0).await;
    pool.close().await;
}

#[tokio::test]
async fn acquisition_failures_never_send_the_statement() {
    let peer = Peer::start(Script::RejectLogin).await;
    let pool = peer.pool();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let error = read(&pool, owner.context())
        .fetch_one(query())
        .await
        .unwrap_err();
    let PgDecisionError::Acquisition(failure) = &error else {
        panic!("{error:?}");
    };
    let native = failure.native().as_database_error().unwrap();
    assert_eq!(native.code().as_deref(), Some("28P01"));
    assert!(!format!("{error} {error:?}").contains(MARKER));
    assert_eq!(pool.size(), 0);
    let transcript = peer.ended(0).await;
    assert_eq!(transcript.messages, [Frontend::Startup]);
    assert_eq!(transcript.end, End::Closed);
    pool.close().await;
    let error = read(&pool, owner.context())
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
    let pool = peer.pool();
    let owner = OperationOwner::new(BUDGET).unwrap();
    assert!(
        PgDecisionRead::within(&pool, owner.context(), Duration::ZERO, "decision.zero").is_err()
    );
    drop(read(&pool, owner.context()).fetch_one(query()));
    let expired = OperationOwner::at(RootDeadline::at(tokio::time::Instant::now()));
    let error = read(&pool, expired.context())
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
    let error = read(&pool, owner.context())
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
    assert_eq!(pool.size(), 0);
}

#[tokio::test]
async fn interruption_while_acquiring_reports_the_acquisition_stage() {
    let peer = Peer::start(Script::SilentStartup).await;
    let pool = peer.pool();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let mut pending = pin!(read(&pool, owner.context()).fetch_one(query()));
    drive_until(pending.as_mut(), &peer, 0, 1).await;
    owner.cancel();
    let error = pending.await.unwrap_err();
    interrupted(
        &error,
        Interruption::Cancelled,
        PgDecisionStage::Acquisition,
    );
    assert_eq!(pool.size(), 0);
    let owner = OperationOwner::new(BUDGET).unwrap();
    let short = PgDecisionRead::within(
        &pool,
        owner.context(),
        Duration::from_secs(2),
        "decision.short",
    );
    let mut pending = pin!(short.unwrap().fetch_one(query()));
    drive_until(pending.as_mut(), &peer, 1, 1).await;
    let error = pending.await.unwrap_err();
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Acquisition,
    );
    assert_eq!(pool.size(), 0);
    for index in 0..2 {
        let transcript = peer.ended(index).await;
        assert_eq!(transcript.messages, [Frontend::Startup]);
        assert_eq!(transcript.end, End::Closed);
    }
}

#[tokio::test]
async fn interruption_during_the_statement_reports_the_statement_stage() {
    let peer = Peer::start(Script::SilentExecution).await;
    let pool = peer.pool();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let mut pending = pin!(read(&pool, owner.context()).fetch_one(query()));
    drive_until(pending.as_mut(), &peer, 0, statement().len()).await;
    owner.cancel();
    let error = pending.await.unwrap_err();
    interrupted(&error, Interruption::Cancelled, PgDecisionStage::Statement);
    assert_eq!(
        error.to_string(),
        "PostgreSQL decision read cancelled after its statement may have been sent"
    );
    retired_after_statement(&peer, &pool, 0).await;
    let owner = OperationOwner::new(BUDGET).unwrap();
    let short = PgDecisionRead::within(
        &pool,
        owner.context(),
        Duration::from_secs(2),
        "decision.short",
    );
    let mut pending = pin!(short.unwrap().fetch_all(query()));
    drive_until(pending.as_mut(), &peer, 1, statement().len()).await;
    let error = pending.await.unwrap_err();
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Statement,
    );
    retired_after_statement(&peer, &pool, 1).await;
}

#[tokio::test]
async fn result_observed_in_the_poll_that_cancels_or_expires_is_returned() {
    let peer = Peer::start(Script::Row(42)).await;
    let pool = peer.pool();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let cancelling = sqlx::query(SQL).map(|row: PgRow| {
        // SQLx has observed the whole result; cancel within this same poll.
        owner.cancel();
        row.get::<i64, _>(0)
    });
    assert_eq!(
        read(&pool, owner.context())
            .fetch_one(cancelling)
            .await
            .unwrap(),
        42
    );
    assert_eq!(owner.context().check(), Err(Interruption::Cancelled));
    retired_after_statement(&peer, &pool, 0).await;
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
    let within = PgDecisionRead::within(&pool, context, Duration::from_secs(20), "decision.expiry");
    assert_eq!(within.unwrap().fetch_one(expiring).await.unwrap(), 42);
    retired_after_statement(&peer, &pool, 1).await;
}

#[tokio::test]
async fn interruption_present_when_a_poll_begins_wins_over_an_unread_result() {
    let peer = Peer::start(Script::Withheld(42)).await;
    let pool = peer.pool();
    let owner = OperationOwner::new(Duration::from_secs(2)).unwrap();
    let deadline = owner.context().deadline();
    let within = PgDecisionRead::within(
        &pool,
        owner.context(),
        Duration::from_secs(20),
        "decision.unread",
    );
    let mut pending = pin!(within.unwrap().fetch_one(query()));
    drive_until(pending.as_mut(), &peer, 0, statement().len()).await;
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
    retired_after_statement(&peer, &pool, 0).await;
}
