//! What reaches the wire as the decision statement, what must answer it before
//! a result counts, and when the clock wins.
use super::{
    End, Frontend, Interruption, OBSERVE, OperationOwner, Peer, PgDecisionError, PgDecisionRead,
    PgDecisionStage, PgProfiledPool, PgRow, Row, SQL, Script, drive_until, ended_with_unread_reply,
    interrupted, query, read, retired_after_statement, sent_statement, statement, verification,
};
use sqlx::{
    Postgres,
    encode::IsNull,
    error::BoxDynError,
    postgres::{PgArgumentBuffer, PgTypeInfo},
};
use std::{error::Error, pin::pin, task::Poll, time::Duration};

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
/// pool holds nothing. No simple Query follows Parse because these values bind
/// no type declared by name. SQLx checks types nested in a composite or array
/// argument between Parse and Bind on every execution and looks one up with a
/// simple query only when it has not cached it, which the named statement
/// survives; the live case
/// `decision_read_resolves_types_nested_in_arguments_between_parse_and_bind`
/// covers both the lookup and a cached control.
async fn one_prepared_statement(peer: &Peer, database: &PgProfiledPool, index: usize) {
    assert_eq!(database.pool().size(), 0, "the connection never returns");
    let transcript = peer.ended(index).await;
    let messages = &transcript.messages;
    let parsed = Frontend::NamedParse(TWO.into());
    assert!(
        messages.contains(&parsed),
        "extended protocol: {messages:?}"
    );
    let start = messages
        .iter()
        .position(|message| message.carries_sql(TWO))
        .unwrap();
    assert!(
        !messages[start..]
            .iter()
            .any(|m| matches!(m, Frontend::Query(_))),
        "a decision read binding no type declared by name writes no simple Query after Parse"
    );
    let prepared = [
        parsed,
        Frontend::Describe,
        Frontend::Sync,
        Frontend::Bind(Vec::new()),
        Frontend::Execute,
        Frontend::Close,
        Frontend::Sync,
    ];
    assert_eq!(messages[start..], prepared, "one statement, then nothing");
    assert!(
        messages[..start].iter().any(verification::sent),
        "profile verified first"
    );
    assert_eq!(transcript.end, End::BoundaryEof);
}

/// Pool options can change after a checkout opens. The acquired connection
/// decides whether the executor can run a named statement.
#[tokio::test]
async fn cache_requirement_follows_the_physical_connection() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let pool = database.pool();
    let original = (*pool.connect_options()).clone();
    pool.set_connect_options(original.clone().statement_cache_capacity(0));
    let zero_cache = pool.acquire().await.unwrap();
    pool.set_connect_options(original);
    drop(zero_cache);
    super::idle(&database).await;

    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let refused = read(&database, owner.context()).fetch_one(query()).await;
    assert!(
        matches!(refused, Err(PgDecisionError::StatementCacheDisabled)),
        "{refused:?}"
    );
    assert_eq!(pool.size(), 0, "the zero-cache checkout was retired");
    let transcript = peer.ended(0).await;
    assert_eq!(transcript.end, End::BoundaryEof);
    assert!(
        !transcript
            .messages
            .iter()
            .any(|message| message.carries_sql(SQL))
    );
    assert_eq!(
        read(&database, owner.context())
            .fetch_one(query())
            .await
            .unwrap(),
        42
    );
    retired_after_statement(&peer, &database, 1).await;
}

/// The deadline passes by less than a timer tick while the whole result waits
/// in the socket. Tokio rounds a timer up to its next millisecond tick, so the
/// boundary's own timer has not fired and only the exact check before the poll
/// sees the deadline; the read must decide on that one poll, before a later
/// timer could. A deadline that falls exactly on a tick leaves no such gap (the
/// timer fires with it), so that attempt is repeated with a new deadline.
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
        let first = futures_util::poll!(pending.as_mut());
        tokio::time::resume();
        let Poll::Ready(Err(error)) = first else {
            panic!("the first poll after the deadline did not decide: {first:?}");
        };
        interrupted(
            &error,
            Interruption::DeadlineExceeded,
            PgDecisionStage::Statement,
        );
        ended_with_unread_reply(&peer, &database).await;
        return;
    }
    panic!("three deadlines fell exactly on a timer tick");
}

#[tokio::test]
async fn only_acquisition_precedes_the_decision_statement() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    // Control: a new connection, acquired and detached so no release hook runs.
    drop(database.pool().acquire().await.unwrap().detach());
    let acquisition = peer.ended(0).await.messages;
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decided = read(&database, owner.context()).fetch_one(query()).await;
    assert_eq!(decided.unwrap(), 42);
    retired_after_statement(&peer, &database, 1).await;
    let messages = peer.ended(1).await.messages;
    let before = &messages[..messages.len() - statement().len()];
    // Each verification draws its own random delimiter part.
    let fixed = |messages: &[Frontend]| -> Vec<Frontend> {
        messages.iter().map(verification::fixed_random).collect()
    };
    assert_eq!(
        fixed(before),
        fixed(&acquisition),
        "only acquisition precedes the decision"
    );
}

/// A text with no command completes none: PostgreSQL answers
/// EmptyQueryResponse, which SQLx ignores. The read reports that instead of an
/// empty result, which would look like a genuine negative decision.
#[tokio::test]
async fn a_text_without_a_command_is_no_decision() {
    let peer = Peer::start(Script::Empty).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decide = || read(&database, owner.context());
    let mapped = sqlx::query("").map(|row: PgRow| row.get::<i64, _>(0));
    let outcomes = [
        decide().execute(sqlx::query("")).await.map(|_| ()),
        decide()
            .fetch_optional(sqlx::query_scalar::<_, i64>(""))
            .await
            .map(|_| ()),
        decide().fetch_all(mapped).await.map(|_| ()),
        decide()
            .fetch_one(sqlx::query_scalar::<_, i64>(""))
            .await
            .map(|_| ()),
    ];
    for (index, outcome) in outcomes.into_iter().enumerate() {
        let error = outcome.unwrap_err();
        assert!(matches!(error, PgDecisionError::NoCommand), "{error:?}");
        assert_eq!(
            error.to_string(),
            "PostgreSQL decision statement held no command; nothing ran"
        );
        assert!(error.source().is_none());
        let transcript = peer.ended(index).await;
        let parsed = Frontend::NamedParse(String::new());
        assert!(
            transcript.messages.contains(&parsed),
            "one prepared statement"
        );
        assert_eq!(transcript.end, End::BoundaryEof);
    }
    assert_eq!(database.pool().size(), 0);
}

/// The budget is fixed when the read is constructed: a read whose maximum has
/// elapsed before its first poll never connects, although its parent is live.
#[tokio::test]
async fn the_budget_starts_when_the_read_is_constructed() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    tokio::time::pause();
    let owner = OperationOwner::new(Duration::from_secs(60)).unwrap();
    let within =
        PgDecisionRead::within(&database, owner.context(), Duration::from_secs(1), "start");
    let mut pending = pin!(within.unwrap().fetch_one(query()));
    tokio::time::advance(Duration::from_secs(2)).await;
    // The first poll decides, before any acquisition could start or a later
    // timer could fire.
    let first = futures_util::poll!(pending.as_mut());
    tokio::time::resume();
    let Poll::Ready(Err(error)) = first else {
        panic!("the first poll after the budget elapsed did not decide: {first:?}");
    };
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Acquisition,
    );
    assert!(owner.context().check().is_ok(), "the parent is still live");
    assert_eq!(peer.accepted(), 0, "nothing was acquired or sent");
}

#[tokio::test]
async fn waiting_for_the_pool_slot_consumes_the_statement_budget() {
    let peer = Peer::start(Script::SilentExecution).await;
    let database = peer.database();
    let held = database.pool().acquire().await.unwrap();
    let owner = OperationOwner::new(Duration::from_secs(60)).unwrap();
    let budget = Duration::from_secs(30);
    tokio::time::pause();
    let deadline = tokio::time::Instant::now() + budget;
    let read = PgDecisionRead::within(&database, owner.context(), budget, "decision.short");
    let mut pending = pin!(read.unwrap().fetch_all(query()));
    assert!(futures_util::poll!(pending.as_mut()).is_pending());
    // Spend two seconds waiting for the only slot, then allow real socket I/O.
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    drop(held);
    drive_until(pending.as_mut(), &peer, 0, sent_statement).await;
    tokio::time::pause();
    tokio::time::advance(deadline - tokio::time::Instant::now()).await;
    // A fresh statement budget would still have at least two seconds left.
    let result = futures_util::poll!(pending.as_mut());
    tokio::time::resume();
    let Poll::Ready(Err(error)) = result else {
        panic!("statement did not expire at the original deadline: {result:?}");
    };
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Statement,
    );
    retired_after_statement(&peer, &database, 0).await;
}

/// A value whose encoding always fails, as a failing `bind` records.
struct Unencodable;

impl sqlx::Type<Postgres> for Unencodable {
    fn type_info() -> PgTypeInfo {
        <i64 as sqlx::Type<Postgres>>::type_info()
    }
}

impl sqlx::Encode<'_, Postgres> for Unencodable {
    fn encode_by_ref(&self, _: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        Err("this value cannot be encoded".into())
    }
}

/// A bind that failed to encode is found before acquisition, as its own
/// never-sent outcome; the same encode error from a mapper after the statement
/// ran is a `Statement` diagnostic, which says nothing about dispatch.
#[tokio::test]
async fn an_unencodable_argument_is_never_sent_unlike_a_mapper_error() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let unencodable = sqlx::query_scalar::<_, i64>("SELECT $1::bigint").bind(Unencodable);
    let error = read(&database, owner.context())
        .fetch_one(unencodable)
        .await
        .unwrap_err();
    assert!(matches!(error, PgDecisionError::Arguments(_)), "{error:?}");
    assert_eq!(
        error.to_string(),
        "PostgreSQL decision read could not encode its arguments; nothing was sent"
    );
    assert!(error.source().is_some());
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(peer.accepted(), 0, "nothing was acquired or sent");
    let mapped = sqlx::query("SELECT 42::bigint AS decision")
        .try_map(|_: PgRow| Err::<i64, _>(sqlx::Error::Encode("after the statement ran".into())));
    let error = read(&database, owner.context())
        .fetch_one(mapped)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, PgDecisionError::Statement(failure)
            if matches!(failure.native(), sqlx::Error::Encode(_))),
        "{error:?}"
    );
    assert_eq!(peer.accepted(), 1, "the mapped read sent its statement");
}

#[tokio::test]
async fn the_poll_that_reads_the_result_returns_it_with_the_connection_retired() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let marking = {
        let observed = observed.clone();
        sqlx::query(SQL).map(move |row: PgRow| {
            // SQLx has read the whole result: mark the poll that maps it.
            observed.store(true, std::sync::atomic::Ordering::SeqCst);
            row.get::<i64, _>(0)
        })
    };
    let mut pending = pin!(read(&database, owner.context()).fetch_one(marking));
    let deadline = tokio::time::Instant::now() + OBSERVE;
    loop {
        let polled = futures_util::poll!(pending.as_mut());
        assert!(
            tokio::time::Instant::now() < deadline,
            "the result never arrived"
        );
        if observed.load(std::sync::atomic::Ordering::SeqCst) {
            // Nothing yields between the decision and its caller.
            let Poll::Ready(value) = polled else {
                panic!("the poll that read the result returned Pending");
            };
            assert_eq!(value.unwrap(), 42);
            assert_eq!(database.pool().size(), 0, "retired within that poll");
            break;
        }
        assert!(polled.is_pending(), "a result without its row: {polled:?}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    retired_after_statement(&peer, &database, 0).await;
}

async fn stale_bind_retires_at_the_first_dispatch(
    reason: crate::peer::StalePlan,
    code: &str,
    routine: Option<&str>,
) {
    let peer = Peer::start(Script::StalePlan(reason)).await;
    let database = peer.database();
    let owner = OperationOwner::new(OBSERVE).unwrap();
    let result = read(&database, owner.context()).fetch_one(query()).await;
    retired_after_statement(&peer, &database, 0).await;
    assert_eq!(peer.accepted(), 1, "no resend on a replacement connection");
    let Err(PgDecisionError::Statement(failure)) = result else {
        panic!("the first Bind error must be returned");
    };
    let server = failure
        .native()
        .as_database_error()
        .unwrap()
        .downcast_ref::<sqlx::postgres::PgDatabaseError>();
    assert_eq!(server.code(), code);
    assert_eq!(server.routine(), routine);
}

#[tokio::test]
async fn changed_plan_result_type_is_reported_without_resending() {
    stale_bind_retires_at_the_first_dispatch(
        crate::peer::StalePlan::ChangedResultType,
        "0A000",
        Some("RevalidateCachedQuery"),
    )
    .await;
}

#[tokio::test]
async fn missing_prepared_statement_is_reported_without_resending() {
    stale_bind_retires_at_the_first_dispatch(
        crate::peer::StalePlan::MissingStatement,
        "26000",
        None,
    )
    .await;
}
