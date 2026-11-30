//! A scripted PostgreSQL protocol 3.0 peer for SQLx 0.9 on loopback.
//!
//! It answers only the frontend messages SQLx sends in these tests and records,
//! per accepted connection, every frontend message in arrival order and how the
//! connection ended. It is evidence about what the client sent on a socket, not
//! a PostgreSQL server: no SQL is parsed and every statement returns one `int8`.

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
};

/// Bound for every wait on the peer; exceeding it fails the test.
const OBSERVE: Duration = Duration::from_secs(5);
const SSL_REQUEST: [u8; 4] = 80_877_103_i32.to_be_bytes();

/// How the peer answers. Every connection follows the same script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    /// Answer every execution with one `int8` row holding this value.
    Row(i64),
    /// As `Row`, but hold the execution's replies until [`Peer::release`].
    Withheld(i64),
    /// Answer every execution with SQLSTATE 22012 and a marker message.
    Error,
    /// Answer the startup message with SQLSTATE 28P01.
    RejectLogin,
    /// Never answer the startup message.
    SilentStartup,
    /// Answer startup and preparation, never an execution.
    SilentExecution,
}

/// Message text the `Error` and `RejectLogin` scripts send; diagnostics must omit it.
pub const MARKER: &str = "secret-decision-marker";

/// One frontend message, as recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frontend {
    Startup,
    Parse(String),
    Describe,
    Bind,
    Execute,
    Close,
    Sync,
    Query(String),
    Terminate,
    Other(u8),
}

/// How a recorded connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Still open when observed.
    Open,
    /// The client closed the socket without sending Terminate.
    Closed,
    /// The client sent Terminate.
    Terminated,
}

/// Everything one connection received, in order, and how it ended.
#[derive(Clone, Debug)]
pub struct Transcript {
    pub messages: Vec<Frontend>,
    pub end: End,
}

type Transcripts = Arc<Mutex<Vec<Transcript>>>;

pub struct Peer {
    address: SocketAddr,
    transcripts: Transcripts,
    release: Arc<Notify>,
    replied: Arc<Notify>,
    accept: JoinHandle<()>,
}

impl Peer {
    pub async fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let transcripts = Transcripts::default();
        let (release, replied) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let gates = (release.clone(), replied.clone());
        let log = transcripts.clone();
        let accept = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let connection = Connection::open(&log, script, gates.clone());
                tokio::spawn(connection.serve(socket));
            }
        });
        Self {
            address,
            transcripts,
            release,
            replied,
            accept,
        }
    }

    /// A lazy one-connection pool for this peer, unaffected by ambient TLS settings.
    pub fn pool(&self) -> PgPool {
        let options = PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .port(self.address.port())
            .username("decision")
            .database("decision")
            .ssl_mode(PgSslMode::Disable);
        PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(OBSERVE)
            .connect_lazy_with(options)
    }

    pub fn accepted(&self) -> usize {
        self.transcripts.lock().unwrap().len()
    }

    pub fn transcript(&self, index: usize) -> Transcript {
        self.transcripts.lock().unwrap()[index].clone()
    }

    /// Wait until connection `index` has recorded at least `count` messages.
    pub async fn recorded(&self, index: usize, count: usize) {
        self.until(|all| all.get(index).is_some_and(|t| t.messages.len() >= count))
            .await;
    }

    /// Wait until connection `index` has ended, and return its transcript.
    pub async fn ended(&self, index: usize) -> Transcript {
        self.until(|all| all.get(index).is_some_and(|t| t.end != End::Open))
            .await;
        self.transcript(index)
    }

    /// Let a `Withheld` connection flush the replies it holds.
    pub fn release(&self) {
        self.release.notify_one();
    }

    /// Wait until a released connection has written its held replies.
    pub async fn replied(&self) {
        tokio::time::timeout(OBSERVE, self.replied.notified())
            .await
            .expect("peer flushed the held replies");
    }

    async fn until(&self, done: impl Fn(&[Transcript]) -> bool) {
        tokio::time::timeout(OBSERVE, async {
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

/// The transaction status a ReadyForQuery reports.
#[derive(Clone, Copy)]
enum Status {
    Idle,
    Block,
}

/// What a connection does with its next frontend message.
#[derive(Clone, Copy)]
enum Session {
    /// Replies are queued and written at Sync or after a simple query.
    Answering(Status),
    /// An execution's replies wait for the test's release at the next Sync.
    Withholding,
    /// An error was queued; PostgreSQL skips messages until Sync.
    Failed,
    /// Nothing more is answered; messages are only recorded.
    Silent,
}

/// When queued replies are written.
enum Flush {
    Later,
    Now,
    AfterRelease,
}

struct Connection {
    transcripts: Transcripts,
    index: usize,
    script: Script,
    release: Arc<Notify>,
    replied: Arc<Notify>,
}

impl Connection {
    fn open(transcripts: &Transcripts, script: Script, gates: (Arc<Notify>, Arc<Notify>)) -> Self {
        let mut all = transcripts.lock().unwrap();
        all.push(Transcript {
            messages: Vec::new(),
            end: End::Open,
        });
        Self {
            transcripts: transcripts.clone(),
            index: all.len() - 1,
            script,
            release: gates.0,
            replied: gates.1,
        }
    }

    fn record(&self, message: Frontend) {
        self.transcripts.lock().unwrap()[self.index]
            .messages
            .push(message);
    }

    async fn serve(self, mut socket: TcpStream) {
        let end = self.converse(&mut socket).await;
        self.transcripts.lock().unwrap()[self.index].end = end;
    }

    async fn converse(&self, socket: &mut TcpStream) -> End {
        if read_startup(socket).await.is_none() {
            return End::Closed;
        }
        self.record(Frontend::Startup);
        let mut out = Vec::new();
        let mut session = match self.script {
            Script::SilentStartup => Session::Silent,
            Script::RejectLogin => {
                error(&mut out, "FATAL", "28P01");
                Session::Silent
            }
            _ => {
                message(&mut out, b'R', &0_i32.to_be_bytes());
                ready(&mut out, Status::Idle);
                Session::Answering(Status::Idle)
            }
        };
        // A failed write means the client left; the next read observes it.
        let _ = socket.write_all(&out).await;
        out.clear();
        loop {
            let Some(frontend) = read_message(socket).await else {
                return End::Closed;
            };
            self.record(frontend.clone());
            if frontend == Frontend::Terminate {
                return End::Terminated;
            }
            let (next, flush) = respond(session, self.script, &frontend, &mut out);
            session = next;
            match flush {
                Flush::Later => continue,
                Flush::Now => {}
                Flush::AfterRelease => self.release.notified().await,
            }
            let _ = socket.write_all(&out).await;
            out.clear();
            if matches!(flush, Flush::AfterRelease) {
                self.replied.notify_one();
            }
        }
    }
}

// The peer's whole protocol: the next session state and when to write replies.
fn respond(
    session: Session,
    script: Script,
    frontend: &Frontend,
    out: &mut Vec<u8>,
) -> (Session, Flush) {
    match (session, frontend) {
        (Session::Silent, _) => (Session::Silent, Flush::Later),
        (Session::Failed, Frontend::Sync) => {
            ready(out, Status::Idle);
            (Session::Answering(Status::Idle), Flush::Now)
        }
        (Session::Withholding, Frontend::Sync) => {
            ready(out, Status::Idle);
            (Session::Answering(Status::Idle), Flush::AfterRelease)
        }
        (Session::Withholding, Frontend::Close) => {
            message(out, b'3', &[]);
            (session, Flush::Later)
        }
        (Session::Failed | Session::Withholding, _) => (session, Flush::Later),
        (Session::Answering(status), _) => answer(status, script, frontend, out),
    }
}

fn answer(
    status: Status,
    script: Script,
    frontend: &Frontend,
    out: &mut Vec<u8>,
) -> (Session, Flush) {
    let same = Session::Answering(status);
    match frontend {
        Frontend::Parse(_) => message(out, b'1', &[]),
        Frontend::Describe => {
            message(out, b't', &0_i16.to_be_bytes());
            message(out, b'T', &int8_column());
        }
        Frontend::Bind => message(out, b'2', &[]),
        Frontend::Execute => return execute(script, out),
        Frontend::Close => message(out, b'3', &[]),
        Frontend::Sync => {
            ready(out, status);
            return (same, Flush::Now);
        }
        Frontend::Query(sql) => {
            let tag = sql
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            let next = match tag.as_str() {
                "BEGIN" => Status::Block,
                "ROLLBACK" | "COMMIT" => Status::Idle,
                _ => status,
            };
            message(out, b'C', format!("{tag}\0").as_bytes());
            ready(out, next);
            return (Session::Answering(next), Flush::Now);
        }
        Frontend::Startup | Frontend::Terminate | Frontend::Other(_) => {}
    }
    (same, Flush::Later)
}

fn execute(script: Script, out: &mut Vec<u8>) -> (Session, Flush) {
    match script {
        Script::Row(value) => {
            row(out, value);
            (Session::Answering(Status::Idle), Flush::Later)
        }
        Script::Withheld(value) => {
            row(out, value);
            (Session::Withholding, Flush::Later)
        }
        Script::Error => {
            error(out, "ERROR", "22012");
            (Session::Failed, Flush::Later)
        }
        Script::SilentExecution | Script::SilentStartup | Script::RejectLogin => {
            out.clear();
            (Session::Silent, Flush::Later)
        }
    }
}

fn message(out: &mut Vec<u8>, kind: u8, body: &[u8]) {
    out.push(kind);
    out.extend_from_slice(&i32::try_from(body.len() + 4).unwrap().to_be_bytes());
    out.extend_from_slice(body);
}

fn ready(out: &mut Vec<u8>, status: Status) {
    let status = match status {
        Status::Idle => b"I",
        Status::Block => b"T",
    };
    message(out, b'Z', status);
}

fn int8_column() -> Vec<u8> {
    let mut body = 1_i16.to_be_bytes().to_vec();
    body.extend_from_slice(b"value\0");
    body.extend_from_slice(&0_u32.to_be_bytes()); // no table
    body.extend_from_slice(&0_i16.to_be_bytes()); // no column number
    body.extend_from_slice(&20_u32.to_be_bytes()); // int8
    body.extend_from_slice(&8_i16.to_be_bytes());
    body.extend_from_slice(&(-1_i32).to_be_bytes());
    body.extend_from_slice(&0_i16.to_be_bytes());
    body
}

fn row(out: &mut Vec<u8>, value: i64) {
    let mut body = 1_i16.to_be_bytes().to_vec();
    body.extend_from_slice(&8_i32.to_be_bytes());
    body.extend_from_slice(&value.to_be_bytes());
    message(out, b'D', &body);
    message(out, b'C', b"SELECT 1\0");
}

fn error(out: &mut Vec<u8>, severity: &str, code: &str) {
    let mut body = Vec::new();
    for (field, value) in [
        (b'S', severity),
        (b'V', severity),
        (b'C', code),
        (b'M', MARKER),
    ] {
        body.push(field);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    message(out, b'E', &body);
}

// The startup message, after declining any TLS request; `None` at end of stream.
async fn read_startup(socket: &mut TcpStream) -> Option<()> {
    loop {
        let body = read_body(socket).await?;
        if body != SSL_REQUEST {
            return Some(());
        }
        socket.write_all(b"N").await.ok()?;
    }
}

async fn read_message(socket: &mut TcpStream) -> Option<Frontend> {
    let kind = socket.read_u8().await.ok()?;
    let body = read_body(socket).await?;
    let mut text = body
        .split(|byte| *byte == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned());
    Some(match kind {
        b'P' => Frontend::Parse(text.nth(1).unwrap_or_default()),
        b'Q' => Frontend::Query(text.next().unwrap_or_default()),
        b'D' => Frontend::Describe,
        b'B' => Frontend::Bind,
        b'E' => Frontend::Execute,
        b'C' => Frontend::Close,
        b'S' => Frontend::Sync,
        b'X' => Frontend::Terminate,
        other => Frontend::Other(other),
    })
}

async fn read_body(socket: &mut TcpStream) -> Option<Vec<u8>> {
    let length = usize::try_from(socket.read_i32().await.ok()?).ok()?;
    let mut body = vec![0; length.checked_sub(4)?];
    socket.read_exact(&mut body).await.ok()?;
    Some(body)
}
