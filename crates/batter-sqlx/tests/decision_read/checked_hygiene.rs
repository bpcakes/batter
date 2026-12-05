//! Macro hygiene, temporary drop ordering, source-borrow erasure, and
//! deferred-error precedence tests for checked decision queries.
use super::{
    Frontend, OperationOwner, Peer, PgDecisionError, Script,
    checked::{BUDGET, assert_checked_wire},
    drive_until, read,
};
use crate::encode;
use batter_sqlx::decision_query_execute;
use std::{cell::RefCell, pin::pin, sync::Mutex, time::Duration};

#[tokio::test]
async fn checked_execute_deferred_commit_error_wins_over_non_void_row() {
    let owner = OperationOwner::new(BUDGET).unwrap();
    let peer = Peer::start(Script::RowThenDeferredError(42)).await;
    let database = peer.database();
    let sql = "SELECT pg_notify($1::text, $2::text)";
    let mut pending = pin!(
        read(&database, owner.context()).execute(decision_query_execute!(
            "SELECT pg_notify($1::text, $2::text)",
            "chan",
            "msg",
        ))
    );
    drive_until(pending.as_mut(), &peer, 0, |messages| {
        messages
            .iter()
            .any(|msg| *msg == Frontend::NamedParse(sql.into()))
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), pending.as_mut())
            .await
            .is_err(),
        "checked execute returned before ReadyForQuery"
    );
    peer.release();
    let deferred_err = pending.await.unwrap_err();
    let PgDecisionError::Statement(failure) = deferred_err else {
        panic!("expected Statement error on deferred 23503, got {deferred_err:?}");
    };
    assert!(
        matches!(failure.native(), sqlx::Error::Database(db) if db.code().as_deref() == Some("23503")),
        "deferred commit error must win over non-VOID row validation: {:?}",
        failure.native()
    );
    assert_eq!(database.pool().size(), 0, "retired after deferred error");
    database.pool().close().await;
}

#[tokio::test]
async fn checked_macros_erase_borrows_and_avoid_caller_item_collisions() {
    #[allow(non_camel_case_types, dead_code, reason = "colliding caller item")]
    struct w;
    #[allow(non_camel_case_types, dead_code, reason = "colliding caller item")]
    struct w0;
    #[allow(non_upper_case_globals, dead_code, reason = "colliding caller const")]
    const w1: () = ();
    #[allow(non_camel_case_types, dead_code, reason = "colliding caller item")]
    struct arg;
    #[allow(non_camel_case_types, dead_code, reason = "colliding caller item")]
    struct row;
    #[allow(non_camel_case_types, dead_code, reason = "colliding caller item")]
    struct sql;
    #[allow(non_camel_case_types, dead_code, reason = "colliding caller item")]
    struct args;

    let peer = Peer::start(Script::VoidRow).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let context = owner.context();

    // Borrow then move the same String across two binds.
    let owned = String::from("same-value");
    let move_query = decision_query_execute!(
        "SELECT pg_notify($1::text, $2::text)",
        owned.as_str(),
        owned,
    );
    let _ = read(&database, context).execute(move_query).await.unwrap();
    assert_checked_wire(
        &peer,
        &database,
        0,
        "SELECT pg_notify($1::text, $2::text)",
        &[encode::TEXT, encode::TEXT],
        &[Some(b"same-value"), Some(b"same-value")],
    )
    .await;

    // Borrow then mutate the same String across two binds.
    let mut mutable = String::from("v1");
    let mutate_query =
        decision_query_execute!("SELECT pg_notify($1::text, $2::text)", mutable.as_str(), {
            mutable.push_str("-v2");
            mutable.as_str()
        },);
    let _ = read(&database, context)
        .execute(mutate_query)
        .await
        .unwrap();
    assert_checked_wire(
        &peer,
        &database,
        1,
        "SELECT pg_notify($1::text, $2::text)",
        &[encode::TEXT, encode::TEXT],
        &[Some(b"v1"), Some(b"v1-v2")],
    )
    .await;
    database.pool().close().await;
}

#[tokio::test]
async fn checked_macros_drop_temporaries_before_next_bind_and_across_await() {
    let peer = Peer::start(Script::VoidRow).await;
    let database = peer.database();
    let owner = OperationOwner::new(BUDGET).unwrap();
    let context = owner.context();

    // Temporary RefCell borrow drops before borrow_mut in the next bind.
    let cell = RefCell::new(String::from("before"));
    let refcell_query = decision_query_execute!(
        "SELECT pg_notify($1::text, $2::text)",
        cell.borrow().as_str(),
        {
            let mut slot = cell.borrow_mut();
            slot.push_str("-after");
            slot.clone()
        },
    );
    let _ = read(&database, context)
        .execute(refcell_query)
        .await
        .unwrap();
    assert_checked_wire(
        &peer,
        &database,
        0,
        "SELECT pg_notify($1::text, $2::text)",
        &[encode::TEXT, encode::TEXT],
        &[Some(b"before"), Some(b"before-after")],
    )
    .await;

    // Temporary MutexGuard drops before an `.await` in the next bind, keeping the spawned future Send.
    let spawned = tokio::spawn(async {
        let mutex = Mutex::new(String::from("locked"));
        decision_query_execute!(
            "SELECT pg_notify($1::text, $2::text)",
            mutex.lock().unwrap().as_str(),
            async {
                tokio::task::yield_now().await;
                "awaited"
            }
            .await,
        )
    });
    let awaited_query = spawned.await.unwrap();
    let _ = read(&database, context)
        .execute(awaited_query)
        .await
        .unwrap();
    assert_checked_wire(
        &peer,
        &database,
        1,
        "SELECT pg_notify($1::text, $2::text)",
        &[encode::TEXT, encode::TEXT],
        &[Some(b"locked"), Some(b"awaited")],
    )
    .await;
    database.pool().close().await;
}
