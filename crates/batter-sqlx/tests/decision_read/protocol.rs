//! The scripted peer's protocol: frontend decoding, the reply state machine and
//! backend encoding.
//!
//! The adapter's own profile statements are recognized by their exact text and
//! answered as a session that matches [`LOGIN`]'s profile; every other
//! statement is the decision, answered as its `Script` says.

use crate::peer::{MARKER, Script};
use std::collections::HashMap;

/// Login and effective role of the profile every peer session satisfies: one
/// trusted `public` schema, all four timeouts disabled, no custom settings.
pub const LOGIN: &str = "decision";
/// The profile verification statement, as the adapter sends it.
pub const VALIDATION: &str = include_str!("../../src/profile/validation.sql");
const APPLY: &str = include_str!("../../src/profile/apply.sql");
const REVALIDATE: &str = include_str!("../../src/profile/revalidate_settings.sql");
const SEARCH_PATH: &str = "\"public\", pg_temp";

const BOOL: u32 = 16;
const INT8: u32 = 20;
const TEXT: u32 = 25;
const BOOL_ARRAY: u32 = 1000;
const TEXT_ARRAY: u32 = 1009;
const INT8_ARRAY: u32 = 1016;

/// One frontend message, as recorded in a transcript.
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

/// One decoded frontend message with the names its replies depend on;
/// `Describe` and `Bind` carry their statement name.
pub enum Wire {
    Parse {
        name: String,
        sql: String,
        parameters: Vec<u32>,
    },
    Describe(String),
    Bind(String),
    Execute,
    Close(Target),
    Sync,
    Query(String),
    Terminate,
    Other(u8),
}

pub enum Target {
    Statement(String),
    Portal,
}

impl Wire {
    pub fn decode(kind: u8, body: &[u8]) -> Self {
        let mut fields = Fields(body);
        match kind {
            b'P' => Self::Parse {
                name: fields.text(),
                sql: fields.text(),
                parameters: fields.oids(),
            },
            b'D' => {
                fields.byte(); // 'S': a prepared statement, never a portal here
                Self::Describe(fields.text())
            }
            b'B' => {
                fields.text(); // the unnamed portal
                Self::Bind(fields.text())
            }
            b'E' => Self::Execute,
            b'C' => match fields.byte() {
                b'S' => Self::Close(Target::Statement(fields.text())),
                _ => Self::Close(Target::Portal),
            },
            b'S' => Self::Sync,
            b'Q' => Self::Query(fields.text()),
            b'X' => Self::Terminate,
            other => Self::Other(other),
        }
    }

    pub fn recorded(&self) -> Frontend {
        match self {
            Self::Parse { sql, .. } => Frontend::Parse(sql.clone()),
            Self::Describe(_) => Frontend::Describe,
            Self::Bind(_) => Frontend::Bind,
            Self::Execute => Frontend::Execute,
            Self::Close(_) => Frontend::Close,
            Self::Sync => Frontend::Sync,
            Self::Query(sql) => Frontend::Query(sql.clone()),
            Self::Terminate => Frontend::Terminate,
            Self::Other(kind) => Frontend::Other(*kind),
        }
    }
}

struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn byte(&mut self) -> u8 {
        let (first, rest) = self.0.split_first().unwrap_or((&0, &[]));
        self.0 = rest;
        *first
    }

    fn text(&mut self) -> String {
        let end = self
            .0
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(self.0.len());
        let text = String::from_utf8_lossy(&self.0[..end]).into_owned();
        self.0 = self.0.get(end + 1..).unwrap_or_default();
        text
    }

    fn oids(&mut self) -> Vec<u32> {
        let count = i16::from_be_bytes([self.byte(), self.byte()]);
        (0..count)
            .map(|_| u32::from_be_bytes([self.byte(), self.byte(), self.byte(), self.byte()]))
            .collect()
    }
}

/// What a prepared statement is, recognized from its text.
#[derive(Clone, Copy)]
enum Kind {
    Profile,
    Verification,
    Decision,
}

impl Kind {
    fn of(sql: &str) -> Self {
        if sql == VALIDATION {
            Self::Verification
        } else if sql == APPLY || sql == REVALIDATE {
            Self::Profile
        } else {
            Self::Decision
        }
    }
}

struct Prepared {
    kind: Kind,
    parameters: Vec<u32>,
}

/// The statement the unnamed portal is bound to.
#[derive(Clone, Copy)]
enum Portal {
    Unbound,
    Bound(Kind),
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
    /// A decision's replies wait for the test's release at the next Sync.
    Withholding,
    /// An error was queued; PostgreSQL skips messages until Sync.
    Failed,
    /// Nothing more is answered; messages are only recorded.
    Silent,
}

/// When queued replies are written.
pub enum Flush {
    Later,
    Now,
    AfterRelease,
}

/// One connection's protocol state.
pub struct Conversation {
    script: Script,
    session: Session,
    statements: HashMap<String, Prepared>,
    portal: Portal,
}

impl Conversation {
    /// The conversation and the replies to the startup message.
    pub fn start(script: Script) -> (Self, Vec<u8>) {
        let mut out = Vec::new();
        let session = match script {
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
        let conversation = Self {
            script,
            session,
            statements: HashMap::new(),
            portal: Portal::Unbound,
        };
        (conversation, out)
    }

    /// Queue the replies to one message and say when to write them.
    pub fn respond(&mut self, wire: &Wire, out: &mut Vec<u8>) -> Flush {
        match (self.session, wire) {
            (Session::Silent, _) => Flush::Later,
            (Session::Failed, Wire::Sync) => {
                self.settle(out);
                Flush::Now
            }
            (Session::Withholding, Wire::Sync) => {
                self.settle(out);
                Flush::AfterRelease
            }
            (Session::Withholding, Wire::Close(target)) => {
                self.close(target, out);
                Flush::Later
            }
            (Session::Failed | Session::Withholding, _) => Flush::Later,
            (Session::Answering(status), _) => self.answer(status, wire, out),
        }
    }

    fn answer(&mut self, status: Status, wire: &Wire, out: &mut Vec<u8>) -> Flush {
        match wire {
            Wire::Parse {
                name,
                sql,
                parameters,
            } => {
                let prepared = Prepared {
                    kind: Kind::of(sql),
                    parameters: parameters.clone(),
                };
                self.statements.insert(name.clone(), prepared);
                message(out, b'1', &[]);
            }
            Wire::Describe(name) => match self.statements.get(name) {
                Some(prepared) => {
                    parameter_description(out, &prepared.parameters);
                    row_description(out, prepared.kind);
                }
                None => self.fail(out, "26000"),
            },
            Wire::Bind(name) => match self.statements.get(name).map(|p| p.kind) {
                Some(kind) => {
                    self.portal = Portal::Bound(kind);
                    message(out, b'2', &[]);
                }
                None => self.fail(out, "26000"),
            },
            Wire::Execute => self.execute(out),
            Wire::Close(target) => self.close(target, out),
            Wire::Sync => {
                ready(out, status);
                return Flush::Now;
            }
            Wire::Query(sql) => {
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
                self.session = Session::Answering(next);
                return Flush::Now;
            }
            Wire::Terminate | Wire::Other(_) => {}
        }
        Flush::Later
    }

    fn execute(&mut self, out: &mut Vec<u8>) {
        match self.portal {
            Portal::Bound(Kind::Profile) => message(out, b'C', b"SELECT 0\0"),
            Portal::Bound(Kind::Verification) if self.script == Script::SilentVerification => {
                self.silence(out);
            }
            Portal::Bound(Kind::Verification) => {
                verification_row(out);
                message(out, b'C', b"SELECT 1\0");
            }
            Portal::Bound(Kind::Decision) => match self.script {
                Script::Row(value) => row(out, value),
                Script::Withheld(value) => {
                    row(out, value);
                    self.session = Session::Withholding;
                }
                Script::Error => self.fail(out, "22012"),
                Script::SilentExecution
                | Script::SilentVerification
                | Script::SilentStartup
                | Script::RejectLogin => self.silence(out),
            },
            Portal::Unbound => self.fail(out, "34000"),
        }
    }

    fn close(&mut self, target: &Target, out: &mut Vec<u8>) {
        match target {
            Target::Statement(name) => {
                self.statements.remove(name);
            }
            Target::Portal => self.portal = Portal::Unbound,
        }
        message(out, b'3', &[]);
    }

    // Drop the replies queued since the last write and answer nothing more.
    fn silence(&mut self, out: &mut Vec<u8>) {
        out.clear();
        self.session = Session::Silent;
    }

    fn fail(&mut self, out: &mut Vec<u8>, code: &str) {
        error(out, "ERROR", code);
        self.session = Session::Failed;
    }

    // Sync ends the implicit transaction an extended-protocol batch ran in.
    fn settle(&mut self, out: &mut Vec<u8>) {
        ready(out, Status::Idle);
        self.session = Session::Answering(Status::Idle);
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

fn parameter_description(out: &mut Vec<u8>, parameters: &[u32]) {
    let mut body = i16::try_from(parameters.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    for oid in parameters {
        body.extend_from_slice(&oid.to_be_bytes());
    }
    message(out, b't', &body);
}

fn row_description(out: &mut Vec<u8>, kind: Kind) {
    let fields: &[(&str, u32, i16)] = match kind {
        Kind::Profile => &[("set_config", TEXT, -1)],
        Kind::Verification => &[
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
        ],
        Kind::Decision => &[("value", INT8, 8)],
    };
    let mut body = i16::try_from(fields.len()).unwrap().to_be_bytes().to_vec();
    for (name, oid, size) in fields {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0_u32.to_be_bytes()); // no table
        body.extend_from_slice(&0_i16.to_be_bytes()); // no column number
        body.extend_from_slice(&oid.to_be_bytes());
        body.extend_from_slice(&size.to_be_bytes());
        body.extend_from_slice(&(-1_i32).to_be_bytes());
        body.extend_from_slice(&0_i16.to_be_bytes());
    }
    message(out, b'T', &body);
}

// One verification row matching the profile in LOGIN's documentation.
fn verification_row(out: &mut Vec<u8>) {
    let text = |value: &str| Some(value.as_bytes().to_vec());
    let zero = || Some(0_i64.to_be_bytes().to_vec());
    let settings = ["read committed", "off", "off", "on"].map(text);
    let columns = [
        text(LOGIN),
        text(LOGIN),
        Some(vec![1]),
        text(SEARCH_PATH),
        Some(array(BOOL, &[Some(vec![1])])),
        Some(array(INT8, &[zero(), zero(), zero(), zero()])),
        Some(array(TEXT, &settings)),
        None,
        text("read committed"),
        text("off"),
    ];
    data_row(out, &columns);
}

fn row(out: &mut Vec<u8>, value: i64) {
    data_row(out, &[Some(value.to_be_bytes().to_vec())]);
    message(out, b'C', b"SELECT 1\0");
}

fn data_row(out: &mut Vec<u8>, columns: &[Option<Vec<u8>>]) {
    let mut body = i16::try_from(columns.len()).unwrap().to_be_bytes().to_vec();
    for column in columns {
        value(&mut body, column.as_deref());
    }
    message(out, b'D', &body);
}

// PostgreSQL's binary array: one dimension, lower bound one, no NULL elements.
fn array(element: u32, items: &[Option<Vec<u8>>]) -> Vec<u8> {
    let mut body = 1_i32.to_be_bytes().to_vec();
    body.extend_from_slice(&0_i32.to_be_bytes());
    body.extend_from_slice(&element.to_be_bytes());
    body.extend_from_slice(&i32::try_from(items.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&1_i32.to_be_bytes());
    for item in items {
        value(&mut body, item.as_deref());
    }
    body
}

fn value(body: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        Some(bytes) => {
            body.extend_from_slice(&i32::try_from(bytes.len()).unwrap().to_be_bytes());
            body.extend_from_slice(bytes);
        }
        None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
    }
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
