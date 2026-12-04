//! A scripted PostgreSQL protocol 3.0 peer for SQLx 0.9 on loopback.
//!
//! It records, per accepted connection, every frontend message in arrival
//! order and how the connection ended, and answers through
//! [`crate::protocol::Conversation`]. It is evidence about what the client
//! sent on a socket, not a PostgreSQL server.

use crate::{
    frontend::{Frontend, Wire, startup},
    observation,
    protocol::{Conversation, Flush, LOGIN},
};
use batter_sqlx::{PgProfiledPool, PgSessionProfile, PgSessionTimeouts};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use std::{
    io::ErrorKind,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
};

/// How the peer answers the decision statement, or the login before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    /// Answer every decision execution with one `int8` row holding this value.
    Row(i64),
    /// Answer every decision execution with two `int8` rows, in this order.
    Rows(i64, i64),
    /// As `Row`, but hold the execution's replies until the test releases them.
    Withheld(i64),
    /// Write the decision's row at once and hold its CommandComplete and
    /// ReadyForQuery until the test releases them.
    RowThenCommit(i64),
    /// As `RowThenCommit`, but the released replies end with SQLSTATE 23503 at
    /// commit, as a deferred constraint does.
    RowThenDeferredError(i64),
    /// Write two decision rows at once, then hold CommandComplete and a
    /// deferred SQLSTATE 23503 commit error until the test releases them.
    RowsThenDeferredError(i64, i64),
    /// Answer the decision with one PostgreSQL `VOID` column and one empty row.
    VoidRow,
    /// Answer the decision with zero columns (`NoData`) and `CommandComplete("DO")`.
    CommandDone,
    /// Answer the decision as a text with no command: NoData at Describe and
    /// EmptyQueryResponse at Execute.
    Empty,
    /// Describe the decision with zero parameter OIDs regardless of Parse, so
    /// post-Describe parameter patching sees an empty slice before Bind refuses.
    TruncatedDescribe,
    /// Refuse decision Bind with a stale-plan error, either once (then answer
    /// with a row) or on every Bind attempt.
    StalePlanBind(StalePlan, StaleBindFailures),
    /// Succeed at Bind (`BindComplete`), then fail Execute with a stale-plan
    /// error (`0A000` or `26000`).
    StalePlanExecute(StalePlan),
    /// Answer the decision with a scripted multi-column row shape to test
    /// runtime schema-drift guards on checked row decoders.
    RowShape(RowShape),
    /// Answer every decision execution with SQLSTATE 22012 and [`MARKER`].
    Error,
    /// Answer the startup message with SQLSTATE 28P01.
    RejectLogin,
    /// Never answer the startup message.
    SilentStartup,
    /// Answer startup, never the profile verification's execution.
    SilentVerification,
    /// Answer startup and the profile, never a decision execution.
    SilentExecution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleBindFailures {
    Once,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StalePlan {
    ChangedResultType,
    MissingStatement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowShape {
    MultiValid,
    CommentOverride,
    ExtraColumn,
    MissingColumn,
    AmbiguousColumn,
    MalformedSuffix,
    EmptyTypeOverride,
    InvalidTypeOverride,
    SpaceBeforeColon,
    KeywordTypeOverride,
    WrongType,
    NullWrongType,
}

/// Message text the `Error` and `RejectLogin` scripts send; diagnostics must omit it.
pub const MARKER: &str = "secret-decision-marker";

/// Bound for every wait on the peer; exceeding it fails the test.
pub const OBSERVE: Duration = Duration::from_secs(5);
const SSL_REQUEST: [u8; 4] = 80_877_103_i32.to_be_bytes();
const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// How a recorded connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Still open when observed.
    Open,
    /// The peer read EOF at a frame boundary without a Terminate message.
    BoundaryEof,
    /// TCP reported a reset while waiting for the first byte of a frame.
    BoundaryReset,
    /// The frame length was invalid or EOF arrived partway through a frame.
    RejectedFrame,
    /// A socket operation failed.
    IoError,
    /// The client sent Terminate.
    Terminated,
}

/// Everything one connection received, in order, and how it ended.
#[derive(Clone, Debug)]
pub struct Transcript {
    pub messages: Vec<Frontend>,
    pub parsed: Vec<(String, Vec<u32>)>,
    pub end: End,
}

pub(super) async fn baseline_acquisition() -> Vec<Frontend> {
    let peer = Peer::start(Script::Row(1)).await;
    let database = peer.database();
    drop(database.pool().acquire().await.unwrap().detach());
    let messages = peer.ended(0).await.messages;
    database.pool().close().await;
    messages
}

pub(super) fn assert_exact_decision_transcript(
    messages: &[Frontend],
    acquisition: &[Frontend],
    sql: &str,
    expected_bind: Vec<crate::frontend::Argument>,
) {
    let mut expected = acquisition.to_vec();
    expected.extend([
        Frontend::NamedParse(sql.into()),
        Frontend::Describe,
        Frontend::Sync,
        Frontend::Bind(expected_bind),
        Frontend::Execute,
        Frontend::Close,
        Frontend::Sync,
    ]);
    assert_eq!(messages, expected.as_slice());
}

type Transcripts = Arc<Mutex<Vec<Transcript>>>;

/// Gates a `Withheld` or staged conversation waits on and signals.
#[derive(Clone)]
struct Gates {
    release: Arc<Notify>,
    replied: Arc<Notify>,
    reply: Arc<Mutex<Reply>>,
}

/// What became of the replies a conversation held until its release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reply {
    /// Still held, or not yet reported since the last check.
    Held,
    /// Every held reply reached the socket.
    Complete,
    /// The write failed: the client was gone or the socket broke.
    Failed,
}

pub struct Peer {
    address: SocketAddr,
    transcripts: Transcripts,
    gates: Gates,
    accept: JoinHandle<()>,
}

impl Peer {
    pub async fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let transcripts = Transcripts::default();
        let gates = Gates {
            release: Arc::new(Notify::new()),
            replied: Arc::new(Notify::new()),
            reply: Arc::new(Mutex::new(Reply::Held)),
        };
        let (log, shared) = (transcripts.clone(), gates.clone());
        let accept = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let connection = Connection::open(&log, script, shared.clone());
                tokio::spawn(connection.serve(socket));
            }
        });
        Self {
            address,
            transcripts,
            gates,
            accept,
        }
    }

    /// A lazy one-connection profiled pool for this peer, whose sessions the
    /// peer answers as satisfying the profile; the caller closes it.
    pub fn database(&self) -> PgProfiledPool {
        let options = PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .hostaddr(self.address.ip())
            .port(self.address.port())
            .username(LOGIN)
            .database(LOGIN)
            .ssl_mode(PgSslMode::Disable);
        let profile = PgSessionProfile::new(
            LOGIN,
            LOGIN,
            vec!["public".into()],
            PgSessionTimeouts::disabled(),
        )
        .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(OBSERVE);
        batter_sqlx::low_level::connect_profiled_pool_lazy(options, profile, pool).unwrap()
    }

    pub fn accepted(&self) -> usize {
        self.transcripts.lock().unwrap().len()
    }

    pub fn transcript(&self, index: usize) -> Transcript {
        self.transcripts.lock().unwrap()[index].clone()
    }

    /// Wait until connection `index` exists and its messages satisfy `done`.
    pub async fn recorded(&self, index: usize, done: impl Fn(&[Frontend]) -> bool) {
        self.until(|all| all.get(index).is_some_and(|t| done(&t.messages)))
            .await;
    }

    /// Wait until connection `index` has ended, and return its transcript.
    pub async fn ended(&self, index: usize) -> Transcript {
        self.until(|all| all.get(index).is_some_and(|t| t.end != End::Open))
            .await;
        self.transcript(index)
    }

    /// Let a `Withheld` conversation write the replies it holds.
    pub fn release(&self) {
        self.gates.release.notify_one();
    }

    /// Wait until a released conversation has written its held replies, and
    /// require that every byte reached the socket: a failed write must not
    /// pass for the response the test then races against.
    pub async fn replied(&self) {
        let reply = observation::before(tokio::time::Instant::now() + OBSERVE, async {
            self.gates.replied.notified().await;
            std::mem::replace(&mut *self.gates.reply.lock().unwrap(), Reply::Held)
        })
        .await
        .expect("peer flushed the held replies within the bound");
        assert_eq!(
            reply,
            Reply::Complete,
            "the held replies reached the socket"
        );
    }

    async fn until(&self, done: impl Fn(&[Transcript]) -> bool) {
        observation::before(tokio::time::Instant::now() + OBSERVE, async {
            while !done(&self.transcripts.lock().unwrap()) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("peer observation within its bound");
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

struct Connection {
    transcripts: Transcripts,
    index: usize,
    script: Script,
    gates: Gates,
}

impl Connection {
    fn open(transcripts: &Transcripts, script: Script, gates: Gates) -> Self {
        let mut all = transcripts.lock().unwrap();
        all.push(Transcript {
            messages: Vec::new(),
            parsed: Vec::new(),
            end: End::Open,
        });
        Self {
            transcripts: transcripts.clone(),
            index: all.len() - 1,
            script,
            gates,
        }
    }

    fn record(&self, wire: &Wire) {
        let mut transcripts = self.transcripts.lock().unwrap();
        let entry = &mut transcripts[self.index];
        if let Wire::Parse {
            sql, parameters, ..
        } = wire
        {
            entry.parsed.push((sql.clone(), parameters.clone()));
        }
        entry.messages.push(wire.recorded());
    }

    async fn serve(self, mut socket: impl AsyncRead + AsyncWrite + Unpin) {
        let end = self.converse(&mut socket).await;
        self.transcripts.lock().unwrap()[self.index].end = end;
    }

    async fn converse(&self, socket: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> End {
        if let Err(end) = read_startup(socket).await {
            return end;
        }
        self.transcripts.lock().unwrap()[self.index]
            .messages
            .push(Frontend::Startup);
        let (mut conversation, greeting) = Conversation::start(self.script);
        if socket.write_all(&greeting).await.is_err() {
            return End::IoError;
        }
        let mut out = Vec::new();
        loop {
            let wire = match read_message(socket).await {
                Ok(wire) => wire,
                Err(end) => return end,
            };
            self.record(&wire);
            if matches!(wire, Wire::Terminate) {
                return End::Terminated;
            }
            let flush = conversation.respond(&wire, &mut out);
            match flush {
                Flush::Later => continue,
                Flush::Now => {}
                Flush::AfterRelease => self.gates.release.notified().await,
            }
            let written = socket.write_all(&out).await;
            out.clear();
            if matches!(flush, Flush::AfterRelease) {
                *self.gates.reply.lock().unwrap() = match written {
                    Ok(()) => Reply::Complete,
                    Err(_) => Reply::Failed,
                };
                self.gates.replied.notify_one();
            }
            if written.is_err() {
                return End::IoError;
            }
        }
    }
}

async fn first_byte(socket: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> Result<u8, End> {
    socket.read_u8().await.map_err(|error| match error.kind() {
        ErrorKind::UnexpectedEof => End::BoundaryEof,
        ErrorKind::ConnectionReset => End::BoundaryReset,
        _ => End::IoError,
    })
}

fn unfinished_frame(error: std::io::Error) -> End {
    match error.kind() {
        ErrorKind::UnexpectedEof => End::RejectedFrame,
        _ => End::IoError,
    }
}

// The startup frame begins with the length itself, without a message tag.
async fn read_startup(socket: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> Result<(), End> {
    loop {
        let mut length = [first_byte(socket).await?, 0, 0, 0];
        socket
            .read_exact(&mut length[1..])
            .await
            .map_err(unfinished_frame)?;
        let body = read_body(socket, i32::from_be_bytes(length)).await?;
        if body != SSL_REQUEST {
            return startup(&body, LOGIN).ok_or(End::RejectedFrame);
        }
        socket.write_all(b"N").await.map_err(|_| End::IoError)?;
    }
}

async fn read_message(socket: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> Result<Wire, End> {
    let kind = first_byte(socket).await?;
    let length = socket.read_i32().await.map_err(unfinished_frame)?;
    let body = read_body(socket, length).await?;
    Wire::decode(kind, &body).ok_or(End::RejectedFrame)
}

async fn read_body(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    length: i32,
) -> Result<Vec<u8>, End> {
    let length = usize::try_from(length).map_err(|_| End::RejectedFrame)?;
    if !(4..=MAX_FRAME_BYTES).contains(&length) {
        return Err(End::RejectedFrame);
    }
    let mut body = vec![0; length - 4];
    socket
        .read_exact(&mut body)
        .await
        .map_err(unfinished_frame)?;
    Ok(body)
}

#[tokio::test]
async fn oversized_startup_frame_closes_before_reading_its_body() {
    let peer = Peer::start(Script::SilentStartup).await;
    let mut socket = TcpStream::connect(peer.address).await.unwrap();
    let length = i32::try_from(MAX_FRAME_BYTES + 1).unwrap();
    socket.write_i32(length).await.unwrap();
    let transcript = peer.ended(0).await;
    assert_eq!(transcript.end, End::RejectedFrame);
    assert!(transcript.messages.is_empty());
}

#[tokio::test]
async fn only_boundary_eof_confirms_that_nothing_followed_sync() {
    let peer = Peer::start(Script::SilentStartup).await;
    for (index, (tail, expected)) in [
        (&[][..], End::BoundaryEof),
        (&b"Q\0\0"[..], End::RejectedFrame), // partial length
        (&b"Q\0\0\0\x06a"[..], End::RejectedFrame), // partial body
        (&b"S\0\0\0\x05!"[..], End::RejectedFrame), // nonempty Sync
        (&b"E\0\0\0\x09\0\0\0\0\x01"[..], End::RejectedFrame), // limited Execute
        (&b"X\0\0\0\x05!"[..], End::RejectedFrame), // nonempty Terminate
        (&b"Q\0\0\0\x03"[..], End::RejectedFrame), // invalid length
    ]
    .into_iter()
    .enumerate()
    {
        let mut socket = TcpStream::connect(peer.address).await.unwrap();
        socket.write_all(controls::STARTUP).await.unwrap();
        socket.write_all(b"S\0\0\0\x04").await.unwrap();
        socket.write_all(tail).await.unwrap();
        socket.shutdown().await.unwrap();
        let transcript = peer.ended(index).await;
        assert_eq!(transcript.messages, [Frontend::Startup, Frontend::Sync]);
        assert_eq!(transcript.end, expected);
    }
}

#[path = "peer_controls.rs"]
mod controls;
