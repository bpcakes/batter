//! The scripted peer's reply state machine. `frontend.rs` decodes the client
//! messages and `encode.rs` builds the backend replies.
//!
//! The adapter's own profile statements are recognized by their exact text and
//! answered as a session that matches [`LOGIN`]'s profile; every other
//! statement is the decision, answered as its `Script` says.

use crate::encode::{
    BOOL, BOOL_ARRAY, INT8, INT8_ARRAY, TEXT, TEXT_ARRAY, data_row, error, error_with_routine,
    message, parameter_description, row, verification_row,
};
use crate::frontend::{Target, Wire};
use crate::peer::{RowShape, Script, StaleBindFailures, StalePlan};
use std::collections::HashMap;

/// Login and effective role of the profile every peer session satisfies: one
/// trusted `public` schema, all four timeouts disabled, no custom settings.
pub const LOGIN: &str = "decision";
/// The profile verification statement, as the adapter sends it.
pub const VALIDATION: &str = include_str!("../../src/profile/validation.sql");
const APPLY: &str = include_str!("../../src/profile/apply.sql");
const REVALIDATE: &str = include_str!("../../src/profile/revalidate_settings.sql");
const VOID: u32 = 2278;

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

pub const PARAMETERIZED: &str = "SELECT $1::bigint";

/// These fixture statements have known casts even when Parse omits type OIDs.
/// Other scripted decision texts use the parameter types supplied by the client.
fn described_parameters(sql: &str, declared: &[u32]) -> Vec<u32> {
    let inferred: &[u32] = match sql {
        VALIDATION => &[TEXT_ARRAY; 3],
        APPLY => &[TEXT_ARRAY; 2],
        REVALIDATE => &[TEXT_ARRAY],
        PARAMETERIZED => &[INT8],
        _ => &[],
    };
    let mut parameters = declared.to_vec();
    parameters.resize(parameters.len().max(inferred.len()), 0);
    for (oid, inferred) in parameters.iter_mut().zip(inferred) {
        if *oid == 0 {
            *oid = *inferred;
        }
    }
    parameters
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

/// How a staged decision's held replies end.
#[derive(Clone, Copy)]
enum Ending {
    Commit,
    DeferredError,
}

/// What a connection does with its next frontend message.
#[derive(Clone, Copy)]
enum Session {
    /// Replies are queued and written at Sync or after a simple query.
    Answering(Status),
    /// A decision's replies wait for the test's release at the next Sync.
    Withholding,
    /// A decision's row(s) were written; its CommandComplete is not queued yet.
    Acknowledging { rows: usize, ending: Ending },
    /// The CommandComplete is queued; the rest waits for the release at Sync.
    Committing(Ending),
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
            (Session::Acknowledging { rows, ending }, _) => {
                message(out, b'C', format!("SELECT {rows}\0").as_bytes());
                self.session = Session::Committing(ending);
                self.respond(wire, out)
            }
            (Session::Committing(_), Wire::Close(target)) => {
                self.close(target, out);
                Flush::Later
            }
            (Session::Committing(ending), Wire::Sync) => {
                if matches!(ending, Ending::DeferredError) {
                    error(out, "ERROR", "23503");
                }
                self.settle(out);
                Flush::AfterRelease
            }
            (Session::Committing(_), _) => Flush::Later,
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
                if !name.is_empty() && self.statements.contains_key(name) {
                    self.fail(out, "42P05");
                    return Flush::Later;
                }
                let kind = Kind::of(sql);
                let parameters = match (kind, self.script) {
                    (Kind::Decision, Script::TruncatedDescribe) => Vec::new(),
                    _ => described_parameters(sql, parameters),
                };
                self.statements
                    .insert(name.clone(), Prepared { kind, parameters });
                message(out, b'1', &[]);
            }
            Wire::Describe(name) => match self.statements.get(name) {
                Some(prepared) => {
                    parameter_description(out, &prepared.parameters);
                    let fields = columns(prepared.kind, self.script);
                    if fields.is_empty() {
                        message(out, b'n', &[]); // NoData: the text holds no command
                    } else {
                        row_description(out, fields);
                    }
                }
                None => self.fail(out, "26000"),
            },
            Wire::Bind {
                statement,
                arguments,
                results,
            } => match self.statements.get(statement) {
                Some(p)
                    if p.parameters.len() != arguments.len()
                        || !results.valid_count(columns(p.kind, self.script).len()) =>
                {
                    self.fail(out, "08P01")
                }
                Some(p) if !results.serves_binary(columns(p.kind, self.script).len()) => {
                    self.fail(out, "0A000");
                }
                Some(p) => self.bind(p.kind, statement, out),
                None => self.fail(out, "26000"),
            },
            Wire::Execute => return self.execute(out),
            Wire::Close(target) => self.close(target, out),
            Wire::Sync => {
                ready(out, status);
                return Flush::Now;
            }
            Wire::Query(sql) => {
                self.portal = Portal::Unbound;
                if sql == "DISCARD ALL" {
                    self.statements.clear();
                } else {
                    self.statements.remove("");
                }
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

    fn bind(&mut self, kind: Kind, statement: &str, out: &mut Vec<u8>) {
        if let (Kind::Decision, Script::StalePlanBind(reason, failures)) = (kind, self.script) {
            match reason {
                StalePlan::ChangedResultType => {
                    error_with_routine(out, "ERROR", "0A000", Some("RevalidateCachedQuery"));
                }
                StalePlan::MissingStatement => {
                    self.statements.remove(statement);
                    error(out, "ERROR", "26000");
                }
            }
            // ErrorResponse precedes BindComplete. Skip the rest of the batch.
            self.session = Session::Failed;
            if matches!(failures, StaleBindFailures::Once) {
                self.script = Script::Row(42);
            }
        } else {
            self.portal = Portal::Bound(kind);
            message(out, b'2', &[]);
        }
    }

    fn execute(&mut self, out: &mut Vec<u8>) -> Flush {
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
                Script::Rows(first, second) => {
                    data_row(out, &[Some(first.to_be_bytes().to_vec())]);
                    data_row(out, &[Some(second.to_be_bytes().to_vec())]);
                    message(out, b'C', b"SELECT 2\0");
                }
                Script::Withheld(value) => {
                    row(out, value);
                    self.session = Session::Withholding;
                }
                Script::RowThenCommit(value) | Script::RowThenDeferredError(value) => {
                    data_row(out, &[Some(value.to_be_bytes().to_vec())]);
                    let ending = match self.script {
                        Script::RowThenDeferredError(_) => Ending::DeferredError,
                        _ => Ending::Commit,
                    };
                    self.session = Session::Acknowledging { rows: 1, ending };
                    return Flush::Now;
                }
                Script::RowsThenDeferredError(first, second) => {
                    data_row(out, &[Some(first.to_be_bytes().to_vec())]);
                    data_row(out, &[Some(second.to_be_bytes().to_vec())]);
                    self.session = Session::Acknowledging {
                        rows: 2,
                        ending: Ending::DeferredError,
                    };
                    return Flush::Now;
                }
                Script::VoidRow => {
                    data_row(out, &[Some(Vec::new())]);
                    message(out, b'C', b"SELECT 1\0");
                }
                Script::CommandDone => message(out, b'C', b"DO\0"),
                Script::Empty => message(out, b'I', &[]), // EmptyQueryResponse
                Script::TruncatedDescribe => row(out, 1),
                Script::RowShape(shape) => {
                    row_shape_data(out, shape);
                    message(out, b'C', b"SELECT 1\0");
                }
                Script::StalePlanBind(..) => self.fail(out, "34000"), // decision portal never bound
                Script::StalePlanExecute(reason) => {
                    match reason {
                        StalePlan::ChangedResultType => {
                            error_with_routine(
                                out,
                                "ERROR",
                                "0A000",
                                Some("RevalidateCachedQuery"),
                            );
                        }
                        StalePlan::MissingStatement => {
                            error(out, "ERROR", "26000");
                        }
                    }
                    self.session = Session::Failed;
                }
                Script::Error => self.fail(out, "22012"),
                Script::SilentExecution
                | Script::SilentVerification
                | Script::SilentStartup
                | Script::RejectLogin => self.silence(out),
            },
            Portal::Unbound => self.fail(out, "34000"),
        }
        Flush::Later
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

fn ready(out: &mut Vec<u8>, status: Status) {
    let status = match status {
        Status::Idle => b"I",
        Status::Block => b"T",
    };
    message(out, b'Z', status);
}

fn columns(kind: Kind, script: Script) -> &'static [(&'static str, u32, i16)] {
    match kind {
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
        Kind::Decision if matches!(script, Script::Empty | Script::CommandDone) => &[],
        Kind::Decision => match script {
            Script::VoidRow => &[("pg_notify", VOID, 4)],
            Script::RowShape(RowShape::MultiValid) => {
                &[("value!", INT8, 8), ("note", TEXT, -1), ("type!", TEXT, -1)]
            }
            Script::RowShape(RowShape::CommentOverride) => &[
                ("value!: /*units*/ i64", INT8, 8),
                ("note", TEXT, -1),
                ("type!", TEXT, -1),
            ],
            Script::RowShape(RowShape::ExtraColumn) => &[
                ("value!", INT8, 8),
                ("note", TEXT, -1),
                ("type!", TEXT, -1),
                ("extra", INT8, 8),
            ],
            Script::RowShape(RowShape::MissingColumn) => {
                &[("value!", INT8, 8), ("note", TEXT, -1), ("kind!", TEXT, -1)]
            }
            Script::RowShape(RowShape::AmbiguousColumn) => &[
                ("value!", INT8, 8),
                ("value?", INT8, 8),
                ("type!", TEXT, -1),
            ],
            Script::RowShape(RowShape::MalformedSuffix) => &[
                ("value!extra", INT8, 8),
                ("note", TEXT, -1),
                ("type!", TEXT, -1),
            ],
            Script::RowShape(RowShape::EmptyTypeOverride) => {
                &[("value:", INT8, 8), ("note", TEXT, -1), ("type!", TEXT, -1)]
            }
            Script::RowShape(RowShape::InvalidTypeOverride) => &[
                ("value!: !!!", INT8, 8),
                ("note", TEXT, -1),
                ("type!", TEXT, -1),
            ],
            Script::RowShape(RowShape::SpaceBeforeColon) => &[
                ("value : i64", INT8, 8),
                ("note", TEXT, -1),
                ("type!", TEXT, -1),
            ],
            Script::RowShape(RowShape::KeywordTypeOverride) => &[
                ("value!: fn", INT8, 8),
                ("note", TEXT, -1),
                ("type!", TEXT, -1),
            ],
            Script::RowShape(RowShape::WrongType) => &[
                ("value!", TEXT, -1),
                ("note", TEXT, -1),
                ("type!", TEXT, -1),
            ],
            Script::RowShape(RowShape::NullWrongType) => {
                &[("value!", INT8, 8), ("note", INT8, 8), ("type!", TEXT, -1)]
            }
            _ => &[("value", INT8, 8)],
        },
    }
}

fn row_shape_data(out: &mut Vec<u8>, shape: RowShape) {
    let int8 = |v: i64| Some(v.to_be_bytes().to_vec());
    let text = |v: &str| Some(v.as_bytes().to_vec());
    match shape {
        RowShape::MultiValid
        | RowShape::CommentOverride
        | RowShape::MissingColumn
        | RowShape::MalformedSuffix
        | RowShape::EmptyTypeOverride
        | RowShape::InvalidTypeOverride
        | RowShape::SpaceBeforeColon
        | RowShape::KeywordTypeOverride
        | RowShape::NullWrongType => data_row(out, &[int8(42), None, text("send")]),
        RowShape::ExtraColumn => data_row(out, &[int8(42), None, text("send"), int8(9)]),
        RowShape::AmbiguousColumn => data_row(out, &[int8(42), int8(7), text("send")]),
        RowShape::WrongType => data_row(out, &[text("not-an-int"), None, text("send")]),
    }
}

fn row_description(out: &mut Vec<u8>, fields: &[(&str, u32, i16)]) {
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

#[path = "protocol_controls.rs"]
mod controls;
