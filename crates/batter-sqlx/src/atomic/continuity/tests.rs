//! The continuity probe without a server: how representative `sqlx::Error`
//! variants and I/O kinds are read (one wildcard arm takes every variant other
//! than `Io`), and every path through the probe's states.
use super::*;
use std::{borrow::Cow, error::Error as StdError, fmt, io};

// A server error, as a stale response or an aborted block returns it.
#[derive(Debug)]
struct ServerError;

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("server error")
    }
}

impl StdError for ServerError {}

impl sqlx::error::DatabaseError for ServerError {
    fn message(&self) -> &str {
        "server error"
    }

    fn code(&self) -> Option<Cow<'_, str>> {
        None
    }

    fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn StdError + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn StdError + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

#[test]
fn only_a_failed_connection_proves_that_nothing_can_answer() {
    for kind in [
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::NotConnected,
        io::ErrorKind::TimedOut,
    ] {
        let error = sqlx::Error::Io(io::Error::new(kind, "connection"));
        assert_eq!(Failure::of(&error), Failure::Disconnected, "{kind:?}");
    }
    // SQLx returns every socket write error but `WouldBlock` as it is; a
    // transient one leaves a connection that can still answer. Any kind not
    // listed above, such as the one Rust gives an unmapped errno, is the same.
    for kind in [
        io::ErrorKind::Interrupted,
        io::ErrorKind::WouldBlock,
        io::ErrorKind::OutOfMemory,
        io::ErrorKind::HostUnreachable,
        io::ErrorKind::NetworkUnreachable,
        io::ErrorKind::Other,
    ] {
        let error = sqlx::Error::Io(io::Error::new(kind, "transient"));
        assert_eq!(Failure::of(&error), Failure::Unresolved, "{kind:?}");
    }
    let answered = [
        // A notification reaching a connection without a listener buffer.
        sqlx::Error::Protocol("execute: unexpected message: NotificationResponse".into()),
        // A server error: an aborted block, a missing savepoint, or a stale
        // response to an earlier statement returned before this one was sent.
        sqlx::Error::Database(Box::new(ServerError)),
        sqlx::Error::RowNotFound,
        sqlx::Error::Decode("decode".into()),
        sqlx::Error::Tls("set up only".into()),
        sqlx::Error::PoolClosed,
        sqlx::Error::WorkerCrashed,
    ];
    for error in &answered {
        assert_eq!(Failure::of(error), Failure::Unresolved, "{error:?}");
    }
    assert_eq!(
        Failure::of_statement(&io(io::ErrorKind::BrokenPipe)),
        Failure::Disconnected
    );
    assert_eq!(
        Failure::of_statement(&io(io::ErrorKind::Interrupted)),
        Failure::Unresolved
    );
    let notified = PgTransactionError::Query(sqlx::Error::Protocol("notification".into()).into());
    assert_eq!(Failure::of_statement(&notified), Failure::Unresolved);
    for change in changes() {
        assert_eq!(Failure::of_statement(&change), Failure::Unresolved);
    }
}

// The reading the probe trusts is parsed afresh and fully qualified: neither a
// prepared statement nor a body-defined type can answer for it.
#[test]
fn the_continuity_reading_names_only_catalog_objects() {
    let reading = crate::atomic::scope::OBSERVE_CONTINUITY;
    assert!(!reading.contains("::text"), "{reading}");
    assert!(reading.contains("::pg_catalog.text"), "{reading}");
    assert!(
        !reading.contains('$'),
        "a parameter needs a prepared statement"
    );
}

fn io(kind: io::ErrorKind) -> PgTransactionError {
    PgTransactionError::Query(sqlx::Error::Io(kind.into()).into())
}

fn changes() -> [PgTransactionError; 3] {
    [
        PgTransactionError::TransactionBoundaryLost,
        PgTransactionError::TransactionIsolationChanged,
        PgTransactionError::TransactionAccessChanged,
    ]
}

// The runner's RELEASE failed right after a reading identified the original
// transaction: the savepoint is gone unless the connection failed.
#[test]
fn a_failed_release_after_identification_stays_uncertain_unless_disconnected() {
    let released = |cause| Classified::released(cause).evidence;
    assert_eq!(
        released(io(io::ErrorKind::UnexpectedEof)),
        ChangeEvidence::NoneObserved
    );
    let missing = PgTransactionError::Query(sqlx::Error::Database(Box::new(ServerError)).into());
    assert_eq!(released(missing), ChangeEvidence::Observed);
    assert_eq!(
        released(io(io::ErrorKind::Interrupted)),
        ChangeEvidence::Observed
    );
    let notified = PgTransactionError::Query(sqlx::Error::Protocol("notification".into()).into());
    assert_eq!(released(notified), ChangeEvidence::Observed);
    for change in changes() {
        assert_eq!(released(change), ChangeEvidence::Observed);
    }
}

// One probe statement's classified reply, scripted.
#[derive(Clone, Copy, Debug)]
enum Reply {
    Read(Answer),
    Statement(Result<(), Failure>),
}

fn drive(savepoint: Savepoint, script: &[Reply]) -> ChangeEvidence {
    let mut state = Probe::Read;
    let mut replies = script.iter();
    loop {
        state = match (state, replies.next()) {
            (Probe::Read, Some(Reply::Read(answer))) => Probe::after_read(*answer, savepoint),
            (Probe::Rewind, Some(Reply::Statement(reply))) => Probe::after_rewind(*reply),
            (Probe::Reread, Some(Reply::Read(answer))) => Probe::after_reread(*answer),
            (Probe::Verify, Some(Reply::Statement(reply))) => Probe::after_verify(*reply),
            (Probe::Rollback, Some(Reply::Statement(reply))) => Probe::after_rollback(*reply),
            (Probe::Decided(evidence), None) => return evidence,
            (state, reply) => panic!("script does not fit {state:?}: {reply:?}"),
        };
    }
}

const REFUSED: Reply = Reply::Read(Answer::Failed(Failure::Unresolved));
const UNRESOLVED: Reply = Reply::Statement(Err(Failure::Unresolved));
const DONE: Reply = Reply::Statement(Ok(()));
const ORIGINAL: Reply = Reply::Read(Answer::Original);

#[test]
fn a_session_that_still_answers_never_proves_absence() {
    use Savepoint::{Held, Released};
    // The body committed, then failed in a replacement block that later
    // delivered its own notification: every statement failed without a
    // disconnection, the last one after the server executed it.
    assert_eq!(
        drive(Held, &[REFUSED, UNRESOLVED, UNRESOLVED]),
        ChangeEvidence::Observed
    );
    // The same session answering ROLLBACK cleanly.
    assert_eq!(
        drive(Held, &[REFUSED, UNRESOLVED, DONE]),
        ChangeEvidence::Observed
    );
    // Outside any block after a body COMMIT, the reading itself shows it.
    let changed = Reply::Read(Answer::Changed);
    assert_eq!(drive(Held, &[changed]), ChangeEvidence::Observed);
    assert_eq!(drive(Released, &[changed]), ChangeEvidence::Observed);
    // A replacement block holding a savepoint of the runner's name rolls back
    // to it, and the reading after it is refused: the name identifies nothing.
    assert_eq!(
        drive(Held, &[REFUSED, DONE, REFUSED, DONE]),
        ChangeEvidence::Observed
    );
    assert_eq!(
        drive(Held, &[REFUSED, DONE, REFUSED, UNRESOLVED]),
        ChangeEvidence::Observed
    );
    // The original transaction answers, but the savepoint the runner still
    // holds is gone: the body rolled back past it.
    assert_eq!(
        drive(Held, &[ORIGINAL, UNRESOLVED]),
        ChangeEvidence::Observed
    );
    // After recovery released its savepoint, a refused reading cannot be
    // rewound: only a dead connection would prove absence.
    assert_eq!(drive(Released, &[REFUSED, DONE]), ChangeEvidence::Observed);
}

#[test]
fn identification_or_a_failed_connection_allows_never_submitted() {
    use Savepoint::{Held, Released};
    let disconnected = Reply::Statement(Err(Failure::Disconnected));
    // The original transaction, with the savepoint the runner still holds.
    assert_eq!(drive(Held, &[ORIGINAL, DONE]), ChangeEvidence::NoneObserved);
    // The original transaction after recovery released the savepoint.
    assert_eq!(drive(Released, &[ORIGINAL]), ChangeEvidence::NoneObserved);
    // A failed original block, made readable again by its own savepoint, and
    // then read: the rollback found the savepoint and the reading the block.
    assert_eq!(
        drive(Held, &[REFUSED, DONE, ORIGINAL]),
        ChangeEvidence::NoneObserved
    );
    // A savepoint name reused in a replacement block: the reading overrules it.
    assert_eq!(
        drive(Held, &[REFUSED, DONE, Reply::Read(Answer::Changed)]),
        ChangeEvidence::Observed
    );
    // The connection failed at any step.
    let lost = Reply::Read(Answer::Failed(Failure::Disconnected));
    assert_eq!(drive(Held, &[lost]), ChangeEvidence::NoneObserved);
    assert_eq!(drive(Released, &[lost]), ChangeEvidence::NoneObserved);
    assert_eq!(
        drive(Held, &[ORIGINAL, disconnected]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(Held, &[REFUSED, disconnected]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(Held, &[REFUSED, UNRESOLVED, disconnected]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(Held, &[REFUSED, DONE, lost]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(Held, &[REFUSED, DONE, REFUSED, disconnected]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(Released, &[REFUSED, disconnected]),
        ChangeEvidence::NoneObserved
    );
}

// Every path through the probe, for both savepoint states. `NoneObserved`
// needs a failed connection, or a reading of the original XID together with
// the savepoint's presence when the runner still holds it (a successful
// rollback to it); a successful rollback alone identifies nothing, and any
// reading of a changed transaction is `Observed`.
#[test]
fn every_probe_path_keeps_the_classification_invariant() {
    fn walk(savepoint: Savepoint, state: Probe, path: &mut Vec<(Probe, Reply)>, paths: &mut usize) {
        let replies: Vec<Reply> = match state {
            Probe::Read | Probe::Reread => [
                Answer::Original,
                Answer::Changed,
                Answer::Failed(Failure::Disconnected),
                Answer::Failed(Failure::Unresolved),
            ]
            .map(Reply::Read)
            .to_vec(),
            Probe::Rewind | Probe::Verify | Probe::Rollback => {
                [Ok(()), Err(Failure::Disconnected), Err(Failure::Unresolved)]
                    .map(Reply::Statement)
                    .to_vec()
            }
            Probe::Decided(evidence) => {
                *paths += 1;
                check(savepoint, evidence, path);
                return;
            }
        };
        for reply in replies {
            let next = match (state, reply) {
                (Probe::Read, Reply::Read(answer)) => Probe::after_read(answer, savepoint),
                (Probe::Reread, Reply::Read(answer)) => Probe::after_reread(answer),
                (Probe::Rewind, Reply::Statement(reply)) => Probe::after_rewind(reply),
                (Probe::Verify, Reply::Statement(reply)) => Probe::after_verify(reply),
                (Probe::Rollback, Reply::Statement(reply)) => Probe::after_rollback(reply),
                _ => unreachable!("replies are generated per state"),
            };
            path.push((state, reply));
            walk(savepoint, next, path, paths);
            path.pop();
        }
    }

    fn check(savepoint: Savepoint, evidence: ChangeEvidence, path: &[(Probe, Reply)]) {
        let identified = path
            .iter()
            .any(|(_, reply)| matches!(reply, Reply::Read(Answer::Original)));
        let present = path.iter().any(|step| {
            matches!(
                step,
                (Probe::Rewind | Probe::Verify, Reply::Statement(Ok(())))
            )
        });
        let disconnected = path.iter().any(|(_, reply)| {
            matches!(
                reply,
                Reply::Read(Answer::Failed(Failure::Disconnected))
                    | Reply::Statement(Err(Failure::Disconnected))
            )
        });
        let changed = path
            .iter()
            .any(|(_, reply)| matches!(reply, Reply::Read(Answer::Changed)));
        let original_with_savepoint = identified
            && match savepoint {
                Savepoint::Held => present,
                Savepoint::Released => true,
            };
        if evidence == ChangeEvidence::NoneObserved {
            assert!(
                original_with_savepoint || disconnected,
                "{savepoint:?} {path:?}"
            );
        }
        if changed || !(original_with_savepoint || disconnected) {
            assert_eq!(evidence, ChangeEvidence::Observed, "{savepoint:?} {path:?}");
        }
    }

    let mut paths = 0;
    for savepoint in [Savepoint::Held, Savepoint::Released] {
        walk(savepoint, Probe::Read, &mut Vec::new(), &mut paths);
    }
    assert_eq!(paths, 21, "every path was checked");
}
