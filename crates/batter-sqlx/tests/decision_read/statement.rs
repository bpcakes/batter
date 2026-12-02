//! What reaches the wire as the decision statement, what must answer it before
//! a result counts, single-row cardinality checks, and first-poll budget rules.
use super::{
    End, Frontend, Interruption, OBSERVE, OperationOwner, Peer, PgDecisionError, PgDecisionQuery,
    PgDecisionRead, PgDecisionStage, PgProfiledPool, PgRow, Row, SQL, Script, VALIDATION,
    drive_until, ended_with_unread_reply, interrupted, query, read, retired_after_statement,
    sent_statement, statement,
};
use std::{
    error::Error,
    pin::pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
    time::Duration,
};

/// Two commands in one text: only SQLx's simple query protocol would run both.
const TWO: &str = "SELECT 1::bigint; SELECT 2::bigint";

/// Single-row fetches (`fetch_one` and `fetch_optional`) drain the full
/// response and fail closed with `MultipleRows` without invoking row decoders.
#[tokio::test]
async fn single_row_fetches_fail_closed_on_multiple_rows_without_running_decoders() {
    let peer = Peer::start(Script::Rows(1, 2)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let context = owner.context();
    let decoded = AtomicUsize::new(0);

    let one = read(&database, context)
        .fetch_one(query())
        .await
        .unwrap_err();
    assert!(matches!(one, PgDecisionError::MultipleRows), "{one:?}");
    assert_eq!(
        one.to_string(),
        "PostgreSQL decision read returned more than one row for a single-row decision"
    );
    assert!(one.source().is_none());
    retired_after_statement(&peer, &database, 0).await;

    let optional = read(&database, context)
        .fetch_optional(query())
        .await
        .unwrap_err();
    assert!(
        matches!(optional, PgDecisionError::MultipleRows),
        "{optional:?}"
    );
    retired_after_statement(&peer, &database, 1).await;

    let mapped_one = PgDecisionQuery::new(SQL).map(|row: PgRow| {
        decoded.fetch_add(1, Ordering::SeqCst);
        row.get::<i64, _>(0)
    });
    let err = read(&database, context)
        .fetch_one(mapped_one)
        .await
        .unwrap_err();
    assert!(matches!(err, PgDecisionError::MultipleRows), "{err:?}");
    retired_after_statement(&peer, &database, 2).await;

    let mapped_opt = PgDecisionQuery::new(SQL).map(|row: PgRow| {
        decoded.fetch_add(1, Ordering::SeqCst);
        row.get::<i64, _>(0)
    });
    let err = read(&database, context)
        .fetch_optional(mapped_opt)
        .await
        .unwrap_err();
    assert!(matches!(err, PgDecisionError::MultipleRows), "{err:?}");
    assert_eq!(decoded.load(Ordering::SeqCst), 0, "no row decoder ran");
    retired_after_statement(&peer, &database, 3).await;

    let all = read(&database, context).fetch_all(query()).await;
    assert_eq!(all.unwrap(), [1, 2], "fetch_all keeps every row in order");
    retired_after_statement(&peer, &database, 4).await;
    assert_eq!(peer.accepted(), 5, "every read used its own connection");
    database.pool().close().await;
}

#[tokio::test]
async fn a_two_command_text_reaches_the_server_only_as_one_prepared_statement() {
    let peer = Peer::start(Script::Row(1)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decide = || read(&database, owner.context());
    // The peer answers whatever it is sent; PostgreSQL refuses such a Parse
    // with SQLSTATE 42601 before running either command (live-tested).
    decide().execute(PgDecisionQuery::new(TWO)).await.unwrap();
    one_prepared_statement(&peer, &database, 0).await;
    let mapped = PgDecisionQuery::new(TWO).map(|row: PgRow| row.get::<i64, _>(0));
    assert_eq!(decide().fetch_one(mapped).await.unwrap(), 1);
    one_prepared_statement(&peer, &database, 1).await;
    let scalar = PgDecisionQuery::scalar::<i64>(TWO);
    assert_eq!(decide().fetch_all(scalar).await.unwrap(), [1]);
    one_prepared_statement(&peer, &database, 2).await;
}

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
        "OID-bound decision queries never send simple Query messages after Parse"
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
    let verification = Frontend::NamedParse(VALIDATION.into());
    assert!(
        messages[..start].contains(&verification),
        "profile verified first"
    );
    assert_eq!(transcript.end, End::BoundaryEof);
}

/// Pool options can change after a checkout opens. The acquired connection
/// decides whether the read can run a named statement.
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
/// sees the deadline; the read must decide on that one poll.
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
    drop(database.pool().acquire().await.unwrap().detach());
    let acquisition = peer.ended(0).await.messages;
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decided = read(&database, owner.context()).fetch_one(query()).await;
    assert_eq!(decided.unwrap(), 42);
    retired_after_statement(&peer, &database, 1).await;
    let messages = peer.ended(1).await.messages;
    let before = &messages[..messages.len() - statement().len()];
    assert_eq!(
        before, acquisition,
        "only acquisition precedes the decision"
    );
}

#[tokio::test]
async fn a_text_without_a_command_is_no_decision() {
    let peer = Peer::start(Script::Empty).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let decide = || read(&database, owner.context());
    let mapped = PgDecisionQuery::new("").map(|row: PgRow| row.get::<i64, _>(0));
    let outcomes = [
        decide().execute(PgDecisionQuery::new("")).await.map(|_| ()),
        decide()
            .fetch_optional(PgDecisionQuery::scalar::<i64>(""))
            .await
            .map(|_| ()),
        decide().fetch_all(mapped).await.map(|_| ()),
        decide()
            .fetch_one(PgDecisionQuery::scalar::<i64>(""))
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

/// The child allowance starts on first poll (so waiting unpolled while the
/// parent remains live does not burn it), fixes its deadline at that first
/// poll, and still clamps to an already expired parent.
#[tokio::test]
async fn the_budget_starts_on_first_poll_and_clamps_to_the_parent() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    tokio::time::pause();
    let owner = OperationOwner::new(Duration::from_secs(60)).unwrap();
    let delayed =
        PgDecisionRead::within(&database, owner.context(), Duration::from_secs(2), "start")
            .unwrap()
            .fetch_one(query());
    // Five seconds elapse before first poll; the 2s decision allowance has not started yet.
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    assert_eq!(delayed.await.unwrap(), 42);
    retired_after_statement(&peer, &database, 0).await;
    database.pool().close().await;

    // If the parent itself expires while the read sits unpolled, first poll refuses immediately.
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    tokio::time::pause();
    let short_parent = OperationOwner::new(Duration::from_secs(1)).unwrap();
    let mut clamped = pin!(
        PgDecisionRead::within(
            &database,
            short_parent.context(),
            Duration::from_secs(30),
            "clamped",
        )
        .unwrap()
        .fetch_one(query())
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    let first = futures_util::poll!(clamped.as_mut());
    tokio::time::resume();
    let Poll::Ready(Err(error)) = first else {
        panic!("expired parent did not fail on first poll: {first:?}");
    };
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Acquisition,
    );
    assert_eq!(peer.accepted(), 0, "expired parent never connects");
    database.pool().close().await;
}

#[tokio::test]
async fn waiting_for_the_pool_slot_consumes_the_statement_budget() {
    let peer = Peer::start(Script::SilentExecution).await;
    let database = peer.database();
    let held = database.pool().acquire().await.unwrap();
    let owner = OperationOwner::new(Duration::from_secs(60)).unwrap();
    let budget = Duration::from_secs(30);
    tokio::time::pause();
    let read = PgDecisionRead::within(&database, owner.context(), budget, "decision.short");
    let mut pending = pin!(read.unwrap().fetch_all(query()));
    // Advance before first poll: deadline must anchor at first poll, not construction.
    tokio::time::advance(Duration::from_secs(5)).await;
    let deadline = tokio::time::Instant::now() + budget;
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
        panic!("statement did not expire at the first-poll deadline: {result:?}");
    };
    interrupted(
        &error,
        Interruption::DeadlineExceeded,
        PgDecisionStage::Statement,
    );
    retired_after_statement(&peer, &database, 0).await;
}

#[tokio::test]
async fn scalar_and_column_decoders_check_types_and_mapper_errors_report_statement() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();

    // Peer describes one INT8 column named "value"; decoding as String must fail closed.
    let wrong_scalar = read(&database, owner.context())
        .fetch_one(PgDecisionQuery::scalar::<String>(SQL))
        .await
        .unwrap_err();
    assert!(
        matches!(&wrong_scalar, PgDecisionError::Statement(failure)
            if matches!(failure.native(), sqlx::Error::ColumnDecode { .. })),
        "{wrong_scalar:?}"
    );
    retired_after_statement(&peer, &database, 0).await;

    let missing_col = read(&database, owner.context())
        .fetch_one(PgDecisionQuery::column::<i64>(SQL, "absent"))
        .await
        .unwrap_err();
    assert!(
        matches!(&missing_col, PgDecisionError::Statement(failure)
            if matches!(failure.native(), sqlx::Error::ColumnNotFound(name) if name == "absent")),
        "{missing_col:?}"
    );
    retired_after_statement(&peer, &database, 1).await;

    assert_eq!(
        read(&database, owner.context())
            .fetch_one(PgDecisionQuery::column::<i64>(SQL, "value"))
            .await
            .unwrap(),
        42
    );
    retired_after_statement(&peer, &database, 2).await;

    let mapped = PgDecisionQuery::new(SQL)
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
    retired_after_statement(&peer, &database, 3).await;
    assert_eq!(peer.accepted(), 4);
}

#[tokio::test]
async fn the_poll_that_reads_the_result_returns_it_with_the_connection_retired() {
    let peer = Peer::start(Script::Row(42)).await;
    let database = peer.database();
    let owner = OperationOwner::new(Duration::from_secs(20)).unwrap();
    let observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let marking = {
        let observed = observed.clone();
        let pool = database.pool().clone();
        PgDecisionQuery::new(SQL).map(move |row: PgRow| {
            assert_eq!(
                pool.size(),
                0,
                "the connection is already retired before the synchronous mapper runs"
            );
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
