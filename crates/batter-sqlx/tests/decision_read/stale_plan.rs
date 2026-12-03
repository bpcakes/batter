//! Wire-protocol bounds on SQLx 0.9.1 stale-plan handling for `PgDecisionRead`.
//!
//! Outside an explicit transaction, SQLx 0.9.1 automatically invalidates and
//! reprepares/resends once when the first backend message after `Bind`/`Execute`
//! is a `Bind`-phase `0A000` (`RevalidateCachedQuery`) or `26000` error. A
//! second consecutive `Bind` failure, or any `0A000`/`26000` raised during
//! `Execute` after `BindComplete`, returns immediately without resending.
use super::{
    End, Frontend, OBSERVE, OperationOwner, Peer, PgDecisionError, SQL, Script, VALIDATION,
    peer::{StaleBindFailures, StalePlan, Transcript},
    query, read, retired_after_statement, statement,
};

fn assert_stale_bind_transcript(transcript: &Transcript, reason: StalePlan) {
    assert_eq!(transcript.end, End::BoundaryEof);
    let mut expected = statement();
    if matches!(reason, StalePlan::ChangedResultType) {
        expected.extend([Frontend::Close, Frontend::Sync]);
    }
    expected.extend(statement());
    let messages = &transcript.messages;
    assert!(
        messages.ends_with(&expected),
        "expected exactly one Bind-phase reprepare/resend: {messages:?}"
    );
    let setup = &messages[..messages.len() - expected.len()];
    assert!(setup.contains(&Frontend::NamedParse(VALIDATION.into())));
    assert!(!setup.iter().any(|message| message.carries_sql(SQL)));
}

async fn assert_stale_bind_reprepares_at_most_once(
    reason: StalePlan,
    code: &str,
    routine: Option<&str>,
) {
    let peer = Peer::start(Script::StalePlanBind(reason, StaleBindFailures::Once)).await;
    let database = peer.database();
    let owner = OperationOwner::new(OBSERVE).unwrap();
    let value = read(&database, owner.context())
        .fetch_one(query())
        .await
        .unwrap();
    assert_eq!(value, 42);
    assert_eq!(database.pool().size(), 0);
    assert_eq!(peer.accepted(), 1);
    assert_stale_bind_transcript(&peer.ended(0).await, reason);

    let peer = Peer::start(Script::StalePlanBind(reason, StaleBindFailures::Always)).await;
    let database = peer.database();
    let owner = OperationOwner::new(OBSERVE).unwrap();
    let Err(PgDecisionError::Statement(failure)) =
        read(&database, owner.context()).fetch_one(query()).await
    else {
        panic!("second stale-plan Bind failure must be returned without further retry");
    };
    let server = failure
        .native()
        .as_database_error()
        .unwrap()
        .downcast_ref::<sqlx::postgres::PgDatabaseError>();
    assert_eq!(server.code(), code);
    assert_eq!(server.routine(), routine);
    assert_eq!(database.pool().size(), 0);
    assert_eq!(peer.accepted(), 1);
    assert_stale_bind_transcript(&peer.ended(0).await, reason);
}

async fn assert_stale_execute_never_resends(reason: StalePlan, code: &str, routine: Option<&str>) {
    let peer = Peer::start(Script::StalePlanExecute(reason)).await;
    let database = peer.database();
    let owner = OperationOwner::new(OBSERVE).unwrap();
    let Err(PgDecisionError::Statement(failure)) =
        read(&database, owner.context()).fetch_one(query()).await
    else {
        panic!("Execute-phase error after BindComplete must be returned without resending");
    };
    retired_after_statement(&peer, &database, 0).await;
    assert_eq!(peer.accepted(), 1, "no resend on a replacement connection");
    let server = failure
        .native()
        .as_database_error()
        .unwrap()
        .downcast_ref::<sqlx::postgres::PgDatabaseError>();
    assert_eq!(server.code(), code);
    assert_eq!(server.routine(), routine);
}

#[tokio::test]
async fn changed_plan_bind_reprepares_at_most_once_and_execute_error_never_resends() {
    let reason = StalePlan::ChangedResultType;
    assert_stale_bind_reprepares_at_most_once(reason, "0A000", Some("RevalidateCachedQuery")).await;
    assert_stale_execute_never_resends(reason, "0A000", Some("RevalidateCachedQuery")).await;
}

#[tokio::test]
async fn missing_statement_bind_reprepares_at_most_once_and_execute_error_never_resends() {
    let reason = StalePlan::MissingStatement;
    assert_stale_bind_reprepares_at_most_once(reason, "26000", None).await;
    assert_stale_execute_never_resends(reason, "26000", None).await;
}
