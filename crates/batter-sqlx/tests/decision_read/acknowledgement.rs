//! Provisional rows cannot escape to a decision mapper before the response ends.
use super::{
    OperationOwner, Peer, PgDecisionError, PgDecisionQuery, PgRow, Row, SQL, Script, drive_until,
    query, read, retired_after_statement, sent_statement, unmapped,
};
use std::{pin::pin, time::Duration};

/// The row arrives before PostgreSQL acknowledges its command; the read
/// returns it only after the acknowledgement.
#[tokio::test]
async fn a_row_is_returned_only_after_its_command_is_acknowledged() {
    let peer = Peer::start(Script::RowThenCommit(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let mut pending = pin!(read(&database, owner.context()).fetch_one(query()));
    drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
    // The row was written; CommandComplete and ReadyForQuery are held.
    let early = tokio::time::timeout(Duration::from_millis(50), pending.as_mut()).await;
    assert!(early.is_err(), "returned before acknowledgement: {early:?}");
    peer.release();
    assert_eq!(pending.await.unwrap(), 42);
    retired_after_statement(&peer, &database, 0).await;
}

/// An error PostgreSQL reports after the row, as a deferred constraint does at
/// commit, is the outcome; the row is never returned.
#[tokio::test]
async fn an_error_after_the_row_is_the_outcome() {
    let peer = Peer::start(Script::RowThenDeferredError(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let mut pending = pin!(read(&database, owner.context()).fetch_optional(query()));
    drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
    let early = tokio::time::timeout(Duration::from_millis(50), pending.as_mut()).await;
    assert!(early.is_err(), "returned before acknowledgement: {early:?}");
    peer.release();
    let error = pending.await.unwrap_err();
    let code = match &error {
        PgDecisionError::Statement(failure) => failure
            .native()
            .as_database_error()
            .and_then(|error| error.code().map(|code| code.into_owned())),
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("23503"), "{error:?}");
    retired_after_statement(&peer, &database, 0).await;
}

/// Two rows arrive before a deferred commit error: `fetch_one` and
/// `fetch_optional` stay pending until Sync, run no mapper, and report the
/// server's `Statement` error rather than `MultipleRows` (which claims the
/// statement completed and committed).
#[tokio::test]
async fn deferred_error_after_two_rows_reports_statement_not_multiple_rows() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for is_optional in [false, true] {
        let peer = Peer::start(Script::RowsThenDeferredError(1, 2)).await;
        let database = peer.database();
        let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
        let calls = AtomicUsize::new(0);
        let mapped = || {
            PgDecisionQuery::new(SQL).map(|row: PgRow| {
                calls.fetch_add(1, Ordering::SeqCst);
                row.get::<i64, _>(0)
            })
        };
        let error = if is_optional {
            let mut pending = pin!(read(&database, owner.context()).fetch_optional(mapped()));
            drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(50), pending.as_mut())
                    .await
                    .is_err(),
                "fetch_optional returned MultipleRows before ReadyForQuery"
            );
            peer.release();
            pending.await.unwrap_err()
        } else {
            let mut pending = pin!(read(&database, owner.context()).fetch_one(mapped()));
            drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(50), pending.as_mut())
                    .await
                    .is_err(),
                "fetch_one returned MultipleRows before ReadyForQuery"
            );
            peer.release();
            pending.await.unwrap_err()
        };
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no row mapper ran");
        let code = match &error {
            PgDecisionError::Statement(failure) => failure
                .native()
                .as_database_error()
                .and_then(|err| err.code().map(|code| code.into_owned())),
            _ => None,
        };
        assert_eq!(code.as_deref(), Some("23503"), "{error:?}");
        retired_after_statement(&peer, &database, 0).await;
        database.pool().close().await;
    }
}

#[tokio::test]
async fn fetch_all_only_maps_rows_from_an_acknowledged_response() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for script in [Script::RowThenCommit(42), Script::RowThenDeferredError(42)] {
        let peer = Peer::start(script).await;
        let database = peer.database();
        let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
        let calls = AtomicUsize::new(0);
        let mapped = PgDecisionQuery::new(SQL).map(|row: PgRow| {
            calls.fetch_add(1, Ordering::SeqCst);
            row.get::<i64, _>(0)
        });
        let mut pending = pin!(read(&database, owner.context()).fetch_all(mapped));
        drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), pending.as_mut())
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        peer.release();
        match pending.await {
            Ok(rows) => {
                assert_eq!(script, Script::RowThenCommit(42));
                assert_eq!(rows, [42]);
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
            Err(PgDecisionError::Statement(failure)) => {
                assert_eq!(script, Script::RowThenDeferredError(42));
                assert_eq!(
                    failure
                        .native()
                        .as_database_error()
                        .unwrap()
                        .code()
                        .as_deref(),
                    Some("23503")
                );
                assert_eq!(calls.load(Ordering::SeqCst), 0);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        retired_after_statement(&peer, &database, 0).await;
    }
}

/// `execute` returns the affected-row result only after the response ends, so
/// an error that follows CommandComplete, as a deferred constraint's does at
/// commit, is its outcome; a result taken at CommandComplete would claim a
/// write that never committed.
#[tokio::test]
async fn execute_reports_an_error_after_its_command_completed() {
    let peer = Peer::start(Script::RowThenDeferredError(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let mut pending = pin!(read(&database, owner.context()).execute(unmapped()));
    drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
    let early = tokio::time::timeout(Duration::from_millis(50), pending.as_mut()).await;
    assert!(early.is_err(), "returned before acknowledgement: {early:?}");
    peer.release();
    let error = pending.await.unwrap_err();
    let code = match &error {
        PgDecisionError::Statement(failure) => failure
            .native()
            .as_database_error()
            .and_then(|error| error.code().map(|code| code.into_owned())),
        _ => None,
    };
    assert_eq!(code.as_deref(), Some("23503"), "{error:?}");
    retired_after_statement(&peer, &database, 0).await;
}
