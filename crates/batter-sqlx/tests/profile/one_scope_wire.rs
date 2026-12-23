use super::hook_events::HookEvents;
use batter_core::operation::{OperationContext, OperationError, OperationOwner};
use batter_sqlx::{
    FailureClass, PgAtomicError, PgProfiledPool, PgSessionProfile, PgSessionTimeouts,
    PgTransactionError, SqlxFailure,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tracing_subscriber::prelude::*;

const BOOL: u32 = 16;
const TEXT: u32 = 25;
const BOOL_ARRAY: u32 = 1000;
const TEXT_ARRAY: u32 = 1009;
const INT8_ARRAY: u32 = 1016;
const LOGIN: &str = "login";
const ROLE: &str = "serving";
const SEARCH_PATH: &str = "\"public\", pg_temp";
const OBS_COLS: &[(&str, u32, i16)] = &[
    ("login", TEXT, -1),
    ("role", TEXT, -1),
    ("can_set_role", BOOL, 1),
    ("path", TEXT, -1),
    ("schemas", BOOL_ARRAY, -1),
    ("timeouts", INT8_ARRAY, -1),
    ("settings", TEXT_ARRAY, -1),
    ("xid", TEXT, -1),
    ("isolation", TEXT, -1),
    ("read_only", TEXT, -1),
    ("server_version_num", TEXT, -1),
    ("server_version", TEXT, -1),
];

#[derive(Clone, Copy)]
enum Mode {
    Normal,
    ReadOnlyStandby,
    IdleSessionTimeoutOnce,
    Stall,
    ExtraRow,
    ErrorAfterXid,
    Revoked,
}

struct MockState {
    mode: Mutex<Mode>,
    connections: AtomicUsize,
    queries: Mutex<Vec<String>>,
}

impl MockState {
    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
}

fn frame(out: &mut Vec<u8>, kind: u8, body: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&i32::try_from(body.len() + 4).unwrap().to_be_bytes());
    out.extend_from_slice(body);
}

fn err_frame(out: &mut Vec<u8>, severity: &str, code: &str, message: &str) {
    let mut body = Vec::new();
    for (tag, val) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', code),
        (b'M', message),
    ] {
        body.push(tag);
        body.extend_from_slice(val.as_bytes());
        body.push(0);
    }
    body.push(0);
    frame(out, b'E', &body);
}

fn cols_desc(out: &mut Vec<u8>, cols: &[(&str, u32, i16)], format: i16) {
    let mut body = i16::try_from(cols.len()).unwrap().to_be_bytes().to_vec();
    for &(name, oid, size) in cols {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0_u32.to_be_bytes());
        body.extend_from_slice(&0_i16.to_be_bytes());
        body.extend_from_slice(&oid.to_be_bytes());
        body.extend_from_slice(&size.to_be_bytes());
        body.extend_from_slice(&(-1_i32).to_be_bytes());
        body.extend_from_slice(&format.to_be_bytes());
    }
    frame(out, b'T', &body);
}

fn data_row(out: &mut Vec<u8>, cols: &[Option<&[u8]>]) {
    let mut body = i16::try_from(cols.len()).unwrap().to_be_bytes().to_vec();
    for col in cols {
        match col {
            Some(bytes) => {
                body.extend_from_slice(&i32::try_from(bytes.len()).unwrap().to_be_bytes());
                body.extend_from_slice(bytes);
            }
            None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
        }
    }
    frame(out, b'D', &body);
}

fn bin_array(element: u32, items: &[&[u8]]) -> Vec<u8> {
    let mut body = [
        1_i32.to_be_bytes(),
        0_i32.to_be_bytes(),
        element.to_be_bytes(),
        i32::try_from(items.len()).unwrap().to_be_bytes(),
        1_i32.to_be_bytes(),
    ]
    .concat();
    for item in items {
        body.extend_from_slice(&i32::try_from(item.len()).unwrap().to_be_bytes());
        body.extend_from_slice(item);
    }
    body
}

fn obs_text(out: &mut Vec<u8>, xid: Option<&[u8]>) {
    data_row(
        out,
        &[
            Some(LOGIN.as_bytes()),
            Some(ROLE.as_bytes()),
            Some(b"t"),
            Some(SEARCH_PATH.as_bytes()),
            Some(b"{t}"),
            Some(b"{0,0,0,0}"),
            Some(b"{\"read committed\",off,off,on}"),
            xid,
            Some(b"read committed"),
            Some(b"off"),
            Some(b"180007"),
            Some(b"18.7"),
        ],
    );
}

fn obs_bin(out: &mut Vec<u8>) {
    let z = 0_i64.to_be_bytes();
    let schemas = bin_array(BOOL, &[&[1]]);
    let timeouts = bin_array(20, &[&z, &z, &z, &z]);
    let settings = bin_array(TEXT, &[b"read committed", b"off", b"off", b"on"]);
    data_row(
        out,
        &[
            Some(LOGIN.as_bytes()),
            Some(ROLE.as_bytes()),
            Some(&[1]),
            Some(SEARCH_PATH.as_bytes()),
            Some(&schemas),
            Some(&timeouts),
            Some(&settings),
            None,
            Some(b"read committed"),
            Some(b"off"),
            Some(b"180007"),
            Some(b"18.7"),
        ],
    );
}

fn write_open_prefix(out: &mut Vec<u8>) {
    frame(out, b'C', b"BEGIN\0");
    cols_desc(out, &[("pg_current_xact_id", TEXT, -1)], 0);
    data_row(out, &[Some(b"777")]);
    frame(out, b'C', b"SELECT 1\0");
    frame(out, b'C', b"SAVEPOINT\0");
}

fn write_query_reply(out: &mut Vec<u8>, sql: &str, mode: Mode) {
    let is_open = sql.starts_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE;");
    let is_obs = sql.contains("session_user::pg_catalog.text AS login");
    if matches!(mode, Mode::Revoked) && is_obs {
        err_frame(out, "ERROR", "42501", "permission denied");
        frame(out, b'Z', b"I");
    } else if is_open && matches!(mode, Mode::ReadOnlyStandby) {
        err_frame(out, "ERROR", "0A000", "read-write mode during recovery");
        frame(out, b'Z', b"I");
    } else if is_open && matches!(mode, Mode::ErrorAfterXid) {
        write_open_prefix(out);
        err_frame(out, "ERROR", "42501", "permission denied");
        frame(out, b'Z', b"E");
    } else if is_open {
        write_open_prefix(out);
        cols_desc(out, OBS_COLS, 0);
        obs_text(out, Some(b"777"));
        if matches!(mode, Mode::ExtraRow) {
            obs_text(out, Some(b"777"));
        }
        frame(out, b'C', b"SELECT 1\0");
        frame(out, b'Z', b"T");
    } else if is_obs {
        let in_tx = sql.contains("RELEASE SAVEPOINT");
        cols_desc(out, OBS_COLS, 0);
        obs_text(out, in_tx.then_some(b"777".as_slice()));
        frame(out, b'C', b"SELECT 1\0");
        if in_tx {
            frame(out, b'C', b"RELEASE\0");
            frame(out, b'Z', b"T");
        } else {
            frame(out, b'Z', b"I");
        }
    } else {
        frame(out, b'C', b"OK\0");
        frame(out, b'Z', b"I");
    }
}

fn write_extended_reply(out: &mut Vec<u8>, tag: u8, mode: Mode) {
    match tag {
        b'P' => frame(out, b'1', &[]),
        b'D' => {
            let mut params = 5_u16.to_be_bytes().to_vec();
            for _ in 0..5 {
                params.extend_from_slice(&TEXT_ARRAY.to_be_bytes());
            }
            frame(out, b't', &params);
            cols_desc(out, OBS_COLS, 1);
        }
        b'B' => frame(out, b'2', &[]),
        b'E' if matches!(mode, Mode::Revoked) => err_frame(out, "ERROR", "42501", "denied"),
        b'E' => {
            obs_bin(out);
            frame(out, b'C', b"SELECT 1\0");
        }
        b'C' => frame(out, b'3', &[]),
        b'S' => frame(out, b'Z', b"I"),
        _ => {}
    }
}

async fn read_frame(socket: &mut tokio::net::TcpStream, buf: &mut Vec<u8>) -> Option<u8> {
    let mut tag = [0_u8; 1];
    socket.read_exact(&mut tag).await.ok()?;
    let len = socket.read_i32().await.ok()?;
    buf.resize(usize::try_from(len - 4).unwrap(), 0);
    socket.read_exact(buf).await.ok()?;
    Some(tag[0])
}

async fn handle_conn(mut socket: tokio::net::TcpStream, state: Arc<MockState>) {
    let Ok(len) = socket.read_i32().await else {
        return;
    };
    let mut buf = vec![0_u8; usize::try_from(len - 4).unwrap()];
    if socket.read_exact(&mut buf).await.is_err() {
        return;
    }
    let mut out = Vec::new();
    frame(&mut out, b'R', &0_i32.to_be_bytes());
    frame(&mut out, b'S', b"server_version\x0018.7\0");
    frame(&mut out, b'S', b"client_encoding\0UTF8\0");
    frame(&mut out, b'Z', b"I");
    if socket.write_all(&out).await.is_err() {
        return;
    }
    while let Some(tag) = read_frame(&mut socket, &mut buf).await {
        let mode = *state.mode.lock().unwrap();
        out.clear();
        if tag == b'X' {
            break;
        }
        if tag == b'Q' {
            let sql = String::from_utf8_lossy(buf.strip_suffix(&[0]).unwrap_or(&buf)).into_owned();
            state.queries.lock().unwrap().push(sql.clone());
            if sql.starts_with("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE;") {
                if matches!(mode, Mode::Stall) {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    break;
                }
                if matches!(mode, Mode::IdleSessionTimeoutOnce) {
                    state.set(Mode::Normal);
                    err_frame(&mut out, "FATAL", "57P05", "idle-session timeout");
                    let _ = socket.write_all(&out).await;
                    break;
                }
            }
            write_query_reply(&mut out, &sql, mode);
        } else {
            write_extended_reply(&mut out, tag, mode);
        }
        if !out.is_empty() && socket.write_all(&out).await.is_err() {
            break;
        }
    }
}

async fn start_mock(
    options: PgPoolOptions,
) -> (
    Arc<MockState>,
    PgProfiledPool,
    OperationContext,
    tokio::task::JoinHandle<()>,
) {
    let state = Arc::new(MockState {
        mode: Mutex::new(Mode::Normal),
        connections: AtomicUsize::new(0),
        queries: Mutex::new(Vec::new()),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::clone(&state);
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            shared.connections.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(handle_conn(socket, Arc::clone(&shared)));
        }
    });
    let connect = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(port)
        .username(LOGIN)
        .database("db")
        .ssl_mode(PgSslMode::Disable);
    let profile = PgSessionProfile::new(
        LOGIN,
        ROLE,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .unwrap();
    let database =
        batter_sqlx::low_level::connect_profiled_pool_lazy(connect, profile, options).unwrap();
    let context = OperationOwner::new(Duration::from_secs(5))
        .unwrap()
        .into_context();
    (state, database, context, server)
}

fn db_code(cause: &SqlxFailure) -> Option<String> {
    cause
        .native()
        .as_database_error()
        .and_then(|db| db.code())
        .map(std::borrow::Cow::into_owned)
}

async fn warm_idle(database: &PgProfiledPool) {
    drop(database.pool().acquire().await.unwrap());
    tokio::time::timeout(Duration::from_secs(2), async {
        while database.pool().num_idle() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn expect_begin_failure(
    database: &PgProfiledPool,
    context: &OperationContext,
    operation: &'static str,
) -> (SqlxFailure, HookEvents) {
    let events = HookEvents::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(events.clone()));
    let mut entered = false;
    let result = tracing::dispatcher::with_default(&dispatch, || {
        batter_core::telemetry::with_current_dispatch(database.run_atomic_sql_in(
            context,
            operation,
            async |_| {
                entered = true;
                Ok::<_, sqlx::Error>(())
            },
        ))
    })
    .await;
    assert!(!entered);
    let Err(OperationError::Failed(PgAtomicError::Begin(PgTransactionError::Query(cause)))) =
        result
    else {
        panic!("expected Begin query error for {operation}, got {result:?}");
    };
    (cause, events)
}

#[tokio::test]
async fn one_scope_idle_checkout_uses_four_wire_messages_and_reuses_backend() {
    let (state, database, context, server) =
        start_mock(PgPoolOptions::new().max_connections(1)).await;
    warm_idle(&database).await;
    state.queries.lock().unwrap().clear();

    database
        .run_atomic_sql_in(&context, "wire.idle", async |sql| {
            sqlx::raw_sql("SELECT 1").execute(sql.executor()).await?;
            Ok::<_, sqlx::Error>(())
        })
        .await
        .unwrap();
    let foreground = state.queries.lock().unwrap().clone();
    assert_eq!(
        foreground.len(),
        4,
        "unexpected wire count: {foreground:#?}"
    );
    assert_eq!(state.connections.load(Ordering::SeqCst), 1);
    database.pool().close().await;
    server.abort();
}

#[tokio::test]
async fn one_scope_min_connections_idle_refusal_closes_without_hanging() {
    let (state, database, context, server) = start_mock(
        PgPoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .acquire_timeout(Duration::from_millis(200)),
    )
    .await;
    warm_idle(&database).await;
    state.set(Mode::Revoked);

    let (cause, _) = expect_begin_failure(&database, &context, "wire.min_conn").await;
    assert!(matches!(cause.native(), sqlx::Error::PoolTimedOut));
    tokio::time::timeout(Duration::from_secs(1), database.pool().close())
        .await
        .expect("pool.close() must not block on detached min_connections maintenance");
    server.abort();
}

#[tokio::test]
async fn one_scope_non_session_error_fails_fast_without_retrying_or_warning() {
    let (state, database, context, server) =
        start_mock(PgPoolOptions::new().max_connections(2)).await;
    warm_idle(&database).await;
    state.set(Mode::ReadOnlyStandby);

    let (cause, events) = expect_begin_failure(&database, &context, "wire.standby").await;
    assert_eq!(db_code(&cause).as_deref(), Some("0A000"));
    assert_eq!(state.connections.load(Ordering::SeqCst), 1);
    assert!(
        events
            .assert_hook_redacted("idle PostgreSQL session refused", &[])
            .is_err()
    );
    database.pool().close().await;
    server.abort();
}

#[tokio::test]
async fn one_scope_idle_session_timeout_57p05_replaces_dead_backend_and_warns() {
    let (state, database, context, server) =
        start_mock(PgPoolOptions::new().max_connections(1)).await;
    warm_idle(&database).await;
    state.set(Mode::IdleSessionTimeoutOnce);

    let events = HookEvents::default();
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(events.clone()));
    let mut entered = false;
    tracing::dispatcher::with_default(&dispatch, || {
        batter_core::telemetry::with_current_dispatch(database.run_atomic_sql_in(
            &context,
            "wire.57p05",
            async |sql| {
                entered = true;
                sqlx::raw_sql("SELECT 1").execute(sql.executor()).await?;
                Ok::<_, sqlx::Error>(())
            },
        ))
    })
    .await
    .unwrap();
    assert!(entered);
    assert_eq!(state.connections.load(Ordering::SeqCst), 2);
    events
        .assert_hook_redacted("idle PostgreSQL session refused", &[LOGIN, ROLE])
        .unwrap();
    database.pool().close().await;
    server.abort();
}

#[tokio::test]
async fn one_scope_stalled_idle_opening_times_out_warns_and_retires() {
    let (state, database, context, server) = start_mock(
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_millis(120)),
    )
    .await;
    warm_idle(&database).await;
    state.set(Mode::Stall);

    let (cause, events) = expect_begin_failure(&database, &context, "wire.stall").await;
    assert!(matches!(cause.native(), sqlx::Error::PoolTimedOut));
    assert_eq!(database.pool().num_idle(), 0);
    events
        .assert_hook_redacted("idle PostgreSQL session refused", &[LOGIN, ROLE])
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), database.pool().close())
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn one_scope_rejects_extra_rows_as_protocol_and_error_after_xid_as_begin() {
    let (state, database, context, server) =
        start_mock(PgPoolOptions::new().max_connections(1)).await;

    state.set(Mode::ExtraRow);
    let (cause, _) = expect_begin_failure(&database, &context, "wire.extra_row").await;
    assert_eq!(cause.class(), FailureClass::Transport);
    assert!(matches!(cause.native(), sqlx::Error::Protocol(_)));

    state.set(Mode::ErrorAfterXid);
    let (cause, _) = expect_begin_failure(&database, &context, "wire.after_xid").await;
    assert_eq!(db_code(&cause).as_deref(), Some("42501"));
    database.pool().close().await;
    server.abort();
}
