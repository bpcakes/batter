use super::*;
use std::{borrow::Cow, error::Error as StdError, fmt, io};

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
    assert_eq!(
        Failure::of(&sqlx::Error::Protocol("execute: unexpected message".into())),
        Failure::Desynchronized
    );
    let answered = [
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
    let protocol =
        PgTransactionError::Query(sqlx::Error::Protocol("unexpected message".into()).into());
    assert_eq!(Failure::of_statement(&protocol), Failure::Desynchronized);
    for change in changes() {
        assert_eq!(Failure::of_statement(&change), Failure::Unresolved);
    }
}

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
    let protocol =
        PgTransactionError::Query(sqlx::Error::Protocol("unexpected message".into()).into());
    assert_eq!(released(protocol), ChangeEvidence::Observed);
    for change in changes() {
        assert_eq!(released(change), ChangeEvidence::Observed);
    }
}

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
    assert_eq!(
        drive(Held, &[REFUSED, UNRESOLVED, UNRESOLVED]),
        ChangeEvidence::Observed
    );
    assert_eq!(
        drive(Held, &[REFUSED, UNRESOLVED, DONE]),
        ChangeEvidence::Observed
    );
    let changed = Reply::Read(Answer::Changed);
    assert_eq!(drive(Held, &[changed]), ChangeEvidence::Observed);
    assert_eq!(drive(Released, &[changed]), ChangeEvidence::Observed);
    assert_eq!(
        drive(Held, &[REFUSED, DONE, REFUSED, DONE]),
        ChangeEvidence::Observed
    );
    assert_eq!(
        drive(Held, &[REFUSED, DONE, REFUSED, UNRESOLVED]),
        ChangeEvidence::Observed
    );
    assert_eq!(
        drive(Held, &[ORIGINAL, UNRESOLVED]),
        ChangeEvidence::Observed
    );
    assert_eq!(drive(Released, &[REFUSED, DONE]), ChangeEvidence::Observed);
}

#[test]
fn identification_or_a_failed_connection_allows_never_submitted() {
    use Savepoint::{Held, Released};
    let disconnected = Reply::Statement(Err(Failure::Disconnected));
    assert_eq!(drive(Held, &[ORIGINAL, DONE]), ChangeEvidence::NoneObserved);
    assert_eq!(drive(Released, &[ORIGINAL]), ChangeEvidence::NoneObserved);
    assert_eq!(
        drive(Held, &[REFUSED, DONE, ORIGINAL]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(Held, &[REFUSED, DONE, Reply::Read(Answer::Changed)]),
        ChangeEvidence::Observed
    );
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

#[test]
fn every_probe_path_keeps_the_classification_invariant() {
    fn walk(savepoint: Savepoint, state: Probe, path: &mut Vec<(Probe, Reply)>, paths: &mut usize) {
        let replies: Vec<Reply> = match state {
            Probe::Read | Probe::Reread => [
                Answer::Original,
                Answer::Changed,
                Answer::Failed(Failure::Disconnected),
                Answer::Failed(Failure::Desynchronized),
                Answer::Failed(Failure::Unresolved),
            ]
            .map(Reply::Read)
            .to_vec(),
            Probe::Rewind | Probe::Verify | Probe::Rollback => [
                Ok(()),
                Err(Failure::Disconnected),
                Err(Failure::Desynchronized),
                Err(Failure::Unresolved),
            ]
            .map(Reply::Statement)
            .to_vec(),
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
        let desync_pos = path.iter().position(|(_, reply)| {
            matches!(
                reply,
                Reply::Read(Answer::Failed(Failure::Desynchronized))
                    | Reply::Statement(Err(Failure::Desynchronized))
            )
        });
        if let Some(pos) = desync_pos {
            assert_eq!(
                pos + 1,
                path.len(),
                "protocol desync must stop probing immediately: {savepoint:?} {path:?}"
            );
            assert_eq!(evidence, ChangeEvidence::Observed, "{savepoint:?} {path:?}");
        }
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
    assert_eq!(paths, 29, "every path was checked");
}
