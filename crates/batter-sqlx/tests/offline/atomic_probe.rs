//! Controlled loopback PostgreSQL 3.0 wire-peer tests for atomic continuity
//! probes and low-level `PgAtomicTransaction::operation` retirement.
//!
//! Runs offline without an external PostgreSQL server and verifies:
//! - SQLx 0.9.1 unresolved errors on the probe's final `ROLLBACK` (`Database`
//!   and `Protocol`) keep `run_atomic` uncertain (`ScopeLost`), never
//!   `CommitNotSubmitted`.
//! - SQLx 0.9.1 drops unbuffered `NotificationResponse` before `ROLLBACK`
//!   completes (`Ok(())`), which also stays `ScopeLost`.
//! - A transport EOF during the probe's final `ROLLBACK` yields `UnexpectedEof`
//!   (`Disconnected`) and classifies as `CommitNotSubmitted` (control).
//! - Low-level `PgAtomicTransaction::operation` retires immediately without
//!   issuing continuity probe statements when validation or recovery fails.
use batter_sqlx::{
    PgAtomicError, PgAtomicUncertainty, PgScopeFailure, low_level::PgAtomicTransaction, run_atomic,
};
use sqlx::{
    Connection, PgConnection,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{
    io::ErrorKind,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const SSL_REQUEST: [u8; 4] = 80_877_103_i32.to_be_bytes();

#[derive(Clone, Copy, Debug)]
enum RollbackReply {
    ServerError,
    ProtocolError,
    NotificationThenOk,
    DisconnectEof,
}

#[derive(Clone, Copy, Debug)]
enum Script {
    ProbeRollback(RollbackReply),
    DirectRollback(RollbackReply),
    FailValidation,
    FailRecoveryRewind,
}

struct WirePeer {
    address: SocketAddr,
    queries: Arc<Mutex<Vec<String>>>,
    accept: JoinHandle<()>,
}

impl WirePeer {
    async fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let recorded = queries.clone();
        let accept = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let _ = serve(socket, script, recorded).await;
                });
            }
        });
        Self {
            address,
            queries,
            accept,
        }
    }

    fn options(&self) -> PgConnectOptions {
        PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .hostaddr(self.address.ip())
            .port(self.address.port())
            .username("probe")
            .database("probe")
            .ssl_mode(PgSslMode::Disable)
    }

    fn pool(&self) -> sqlx::PgPool {
        PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .test_before_acquire(false)
            .connect_lazy_with(self.options())
    }

    fn queries(&self) -> Vec<String> {
        self.queries.lock().unwrap().clone()
    }
}

impl Drop for WirePeer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn serve(
    mut stream: TcpStream,
    script: Script,
    queries: Arc<Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    handshake(&mut stream).await?;
    let mut in_transaction = false;
    while let Some((tag, payload)) = read_message(&mut stream).await? {
        match tag {
            b'X' => return Ok(()),
            b'S' => {
                let status = if in_transaction { b'T' } else { b'I' };
                stream.write_all(&frame(b'Z', &[status])).await?;
            }
            b'Q' => {
                let end = payload
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(payload.len());
                let sql = std::str::from_utf8(&payload[..end]).unwrap();
                queries.lock().unwrap().push(sql.to_owned());
                if !handle_query(&mut stream, script, &mut in_transaction, sql).await? {
                    return Ok(());
                }
            }
            _ => return Ok(()),
        }
    }
    Ok(())
}

async fn handle_query(
    stream: &mut TcpStream,
    script: Script,
    in_transaction: &mut bool,
    sql: &str,
) -> std::io::Result<bool> {
    if let Script::DirectRollback(reply) = script
        && sql == "ROLLBACK"
    {
        return write_rollback_reply(stream, reply).await;
    }
    if sql == "ROLLBACK" && !*in_transaction {
        write_complete(stream, "ROLLBACK", b'I').await?;
        return Ok(true);
    }
    if sql == "DISCARD ALL" || sql == "DEALLOCATE ALL" {
        write_complete(stream, sql, b'I').await?;
        return Ok(true);
    }
    if sql.starts_with("BEGIN ") {
        *in_transaction = true;
        write_complete(stream, "BEGIN", b'T').await?;
        return Ok(true);
    }
    if sql.starts_with("SELECT pg_catalog.pg_current_xact_id()::") {
        let mut reply = row_description_text("xid");
        reply.extend_from_slice(&data_row("42"));
        reply.extend_from_slice(&command_complete("SELECT 1"));
        reply.extend_from_slice(&frame(b'Z', b"T"));
        stream.write_all(&reply).await?;
        return Ok(true);
    }
    if sql.starts_with("SAVEPOINT ") {
        write_complete(stream, "SAVEPOINT", b'T').await?;
        return Ok(true);
    }
    match script {
        Script::FailValidation if sql.contains("pg_current_xact_id_if_assigned") => {
            write_error(stream, "25P02", "current transaction is aborted", b'E').await?;
        }
        Script::FailRecoveryRewind if sql.starts_with("ROLLBACK TO SAVEPOINT ") => {
            write_error(stream, "3B001", "savepoint does not exist", b'E').await?;
        }
        Script::ProbeRollback(reply) => {
            if sql.contains("pg_current_xact_id_if_assigned") {
                write_error(stream, "25P02", "current transaction is aborted", b'E').await?;
            } else if sql.starts_with("ROLLBACK TO SAVEPOINT ") {
                write_error(stream, "3B001", "savepoint does not exist", b'E').await?;
            } else if sql == "ROLLBACK" {
                return write_rollback_reply(stream, reply).await;
            } else {
                write_complete(stream, "SELECT 0", b'T').await?;
            }
        }
        _ => write_complete(stream, "SELECT 0", b'T').await?,
    }
    Ok(true)
}

async fn write_rollback_reply(
    stream: &mut TcpStream,
    reply: RollbackReply,
) -> std::io::Result<bool> {
    match reply {
        RollbackReply::ServerError => {
            write_error(stream, "XX000", "synthetic rollback failure", b'I').await?;
            Ok(true)
        }
        RollbackReply::ProtocolError => {
            // CopyInResponse is invalid for ROLLBACK -> sqlx::Error::Protocol.
            stream.write_all(&frame(b'G', &[0_u8, 0, 0])).await?;
            Ok(true)
        }
        RollbackReply::NotificationThenOk => {
            let mut bytes = frame(b'A', &[0, 0, 0, 1, b'c', b'h', 0, 0]);
            bytes.extend_from_slice(&command_complete("ROLLBACK"));
            bytes.extend_from_slice(&frame(b'Z', b"I"));
            stream.write_all(&bytes).await?;
            Ok(true)
        }
        RollbackReply::DisconnectEof => Ok(false),
    }
}

async fn handshake(stream: &mut TcpStream) -> std::io::Result<()> {
    let mut header = [0_u8; 8];
    stream.read_exact(&mut header).await?;
    let mut length = i32::from_be_bytes(header[0..4].try_into().unwrap());
    if header[4..8] == SSL_REQUEST {
        stream.write_all(b"N").await?;
        stream.read_exact(&mut header).await?;
        length = i32::from_be_bytes(header[0..4].try_into().unwrap());
    }
    let mut rest = vec![0_u8; usize::try_from(length - 8).unwrap()];
    stream.read_exact(&mut rest).await?;

    let mut reply = frame(b'R', &0_i32.to_be_bytes());
    for pair in [
        &b"server_version\x0018.0\0"[..],
        &b"client_encoding\0UTF8\0"[..],
        &b"DateStyle\0ISO, MDY\0"[..],
        &b"integer_datetimes\0on\0"[..],
    ] {
        reply.extend_from_slice(&frame(b'S', pair));
    }
    reply.extend_from_slice(&frame(b'K', &[0, 0, 0, 1, 0, 0, 0, 2]));
    reply.extend_from_slice(&frame(b'Z', b"I"));
    stream.write_all(&reply).await
}

async fn read_message(stream: &mut TcpStream) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0_u8; 1];
    match stream.read_exact(&mut tag).await {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut len_bytes = [0_u8; 4];
    stream.read_exact(&mut len_bytes).await?;
    let body_len = usize::try_from(i32::from_be_bytes(len_bytes) - 4).unwrap();
    let mut body = vec![0_u8; body_len];
    stream.read_exact(&mut body).await?;
    Ok(Some((tag[0], body)))
}

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let len = i32::try_from(body.len() + 4).unwrap();
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn command_complete(tag: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(tag.len() + 1);
    body.extend_from_slice(tag.as_bytes());
    body.push(0);
    frame(b'C', &body)
}

async fn write_complete(stream: &mut TcpStream, tag: &str, status: u8) -> std::io::Result<()> {
    let mut reply = command_complete(tag);
    reply.extend_from_slice(&frame(b'Z', &[status]));
    stream.write_all(&reply).await
}

async fn write_error(
    stream: &mut TcpStream,
    code: &str,
    message: &str,
    status: u8,
) -> std::io::Result<()> {
    let mut body = b"SERROR\0C".to_vec();
    body.extend_from_slice(code.as_bytes());
    body.extend_from_slice(b"\0M");
    body.extend_from_slice(message.as_bytes());
    body.extend_from_slice(b"\0\0");
    let mut reply = frame(b'E', &body);
    reply.extend_from_slice(&frame(b'Z', &[status]));
    stream.write_all(&reply).await
}

fn row_description_text(name: &str) -> Vec<u8> {
    let mut body = 1_i16.to_be_bytes().to_vec();
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    body.extend_from_slice(&0_i32.to_be_bytes());
    body.extend_from_slice(&0_i16.to_be_bytes());
    body.extend_from_slice(&25_i32.to_be_bytes()); // TEXT OID
    body.extend_from_slice(&(-1_i16).to_be_bytes());
    body.extend_from_slice(&(-1_i32).to_be_bytes());
    body.extend_from_slice(&0_i16.to_be_bytes());
    frame(b'T', &body)
}

fn data_row(value: &str) -> Vec<u8> {
    let mut body = 1_i16.to_be_bytes().to_vec();
    body.extend_from_slice(&i32::try_from(value.len()).unwrap().to_be_bytes());
    body.extend_from_slice(value.as_bytes());
    frame(b'D', &body)
}

#[tokio::test]
async fn unresolved_probe_rollback_errors_stay_uncertain_while_eof_is_not_submitted() {
    // Self-check: prove each scripted wire reply produces the exact SQLx 0.9.1
    // outcome we claim to test on `raw_sql("ROLLBACK")`.
    for reply in [
        RollbackReply::ServerError,
        RollbackReply::ProtocolError,
        RollbackReply::NotificationThenOk,
        RollbackReply::DisconnectEof,
    ] {
        let peer = WirePeer::start(Script::DirectRollback(reply)).await;
        let mut conn = PgConnection::connect_with(&peer.options()).await.unwrap();
        let outcome = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
        match reply {
            RollbackReply::ServerError => assert!(matches!(outcome, Err(sqlx::Error::Database(_)))),
            RollbackReply::ProtocolError => {
                assert!(matches!(outcome, Err(sqlx::Error::Protocol(_))));
            }
            RollbackReply::NotificationThenOk => assert!(outcome.is_ok()),
            RollbackReply::DisconnectEof => assert!(
                matches!(outcome, Err(sqlx::Error::Io(ref e)) if e.kind() == ErrorKind::UnexpectedEof)
            ),
        }
        let _ = conn.close().await;
    }

    for reply in [
        RollbackReply::ServerError,
        RollbackReply::ProtocolError,
        RollbackReply::NotificationThenOk,
    ] {
        let peer = WirePeer::start(Script::ProbeRollback(reply)).await;
        let pool = peer.pool();
        let error = run_atomic(&pool, async |scope| {
            let _ = scope
                .application(async |_| Ok::<(), std::io::Error>(()))
                .await;
            Ok::<_, std::io::Error>(1_i32)
        })
        .await
        .unwrap_err();
        pool.close().await;
        assert!(
            matches!(
                error,
                PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost { .. })
            ),
            "reply {reply:?} must remain ScopeLost, got {error:?}"
        );
        assert_eq!(peer.queries().last().map(String::as_str), Some("ROLLBACK"));
    }

    let peer = WirePeer::start(Script::ProbeRollback(RollbackReply::DisconnectEof)).await;
    let pool = peer.pool();
    let error = run_atomic(&pool, async |scope| {
        let _ = scope
            .application(async |_| Ok::<(), std::io::Error>(()))
            .await;
        Ok::<_, std::io::Error>(1_i32)
    })
    .await
    .unwrap_err();
    pool.close().await;
    assert!(matches!(error, PgAtomicError::CommitNotSubmitted(_)));
    assert_eq!(peer.queries().last().map(String::as_str), Some("ROLLBACK"));
}

#[tokio::test]
async fn low_level_operation_retires_without_probing_after_validation_or_recovery_failure() {
    let peer = WirePeer::start(Script::FailValidation).await;
    let pool = peer.pool();
    let tx = PgAtomicTransaction::begin(&pool).await.unwrap();
    let error = tx
        .operation(async |_| Ok::<(), std::io::Error>(()))
        .await
        .unwrap_err();
    pool.close().await;
    assert!(matches!(error, PgScopeFailure::Transaction(_)));
    let queries = peer.queries();
    assert_eq!(
        queries
            .iter()
            .filter(|q| q.contains("pg_current_xact_id_if_assigned"))
            .count(),
        1,
        "low-level operation must not probe continuity: {queries:?}"
    );
    assert!(
        !queries
            .iter()
            .any(|q| q.starts_with("ROLLBACK TO SAVEPOINT"))
    );
    assert_eq!(
        queries.iter().filter(|q| q.as_str() == "ROLLBACK").count(),
        1
    );

    let peer = WirePeer::start(Script::FailRecoveryRewind).await;
    let pool = peer.pool();
    let tx = PgAtomicTransaction::begin(&pool).await.unwrap();
    let error = tx
        .operation(async |_| Err::<(), _>(std::io::Error::other("body rejected")))
        .await
        .unwrap_err();
    pool.close().await;
    assert!(matches!(error, PgScopeFailure::Recovery { .. }));
    let queries = peer.queries();
    assert!(
        !queries
            .iter()
            .any(|q| q.contains("pg_current_xact_id_if_assigned"))
    );
    assert_eq!(
        queries
            .iter()
            .filter(|q| q.starts_with("ROLLBACK TO SAVEPOINT"))
            .count(),
        1
    );
    assert_eq!(
        queries.iter().filter(|q| q.as_str() == "ROLLBACK").count(),
        1
    );
}
