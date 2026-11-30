//! The continuity probe without a server: how each `sqlx::Error` variant is
//! read, and every path through the probe's states.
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
        io::ErrorKind::BrokenPipe,
    ] {
        let error = sqlx::Error::Io(io::Error::new(kind, "connection"));
        assert_eq!(Failure::of(&error), Failure::Disconnected, "{kind:?}");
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
    let statement =
        PgTransactionError::Query(sqlx::Error::Io(io::ErrorKind::BrokenPipe.into()).into());
    assert_eq!(Failure::of_statement(&statement), Failure::Disconnected);
    let notified = PgTransactionError::Query(sqlx::Error::Protocol("notification".into()).into());
    assert_eq!(Failure::of_statement(&notified), Failure::Unresolved);
    for change in [
        PgTransactionError::TransactionBoundaryLost,
        PgTransactionError::TransactionIsolationChanged,
        PgTransactionError::TransactionAccessChanged,
    ] {
        assert_eq!(Failure::of_statement(&change), Failure::Unresolved);
    }
}

// One probe statement's classified reply, scripted.
#[derive(Clone, Copy, Debug)]
enum Reply {
    Read(Answer),
    Statement(Result<(), Failure>),
}

fn drive(script: &[Reply]) -> ChangeEvidence {
    let mut state = Probe::Read;
    let mut replies = script.iter();
    loop {
        state = match (state, replies.next()) {
            (Probe::Read, Some(Reply::Read(answer))) => Probe::after_read(*answer),
            (Probe::Rewind, Some(Reply::Statement(reply))) => Probe::after_rewind(*reply),
            (Probe::Reread, Some(Reply::Read(answer))) => Probe::after_reread(*answer),
            (Probe::Rollback, Some(Reply::Statement(reply))) => Probe::after_rollback(*reply),
            (Probe::Decided(evidence), None) => return evidence,
            (state, reply) => panic!("script does not fit {state:?}: {reply:?}"),
        };
    }
}

const REFUSED: Reply = Reply::Read(Answer::Failed(Failure::Unresolved));
const UNRESOLVED: Reply = Reply::Statement(Err(Failure::Unresolved));

#[test]
fn a_session_that_still_answers_never_proves_absence() {
    // The body committed, then failed in a replacement block that later
    // delivered its own notification: every statement failed without a
    // disconnection, the last one after the server executed it.
    assert_eq!(
        drive(&[REFUSED, UNRESOLVED, UNRESOLVED]),
        ChangeEvidence::Observed
    );
    // The same session answering ROLLBACK cleanly.
    let answered = Reply::Statement(Ok(()));
    assert_eq!(
        drive(&[REFUSED, UNRESOLVED, answered]),
        ChangeEvidence::Observed
    );
    // Outside any block after a body COMMIT, the reading itself shows it.
    assert_eq!(
        drive(&[Reply::Read(Answer::Changed)]),
        ChangeEvidence::Observed
    );
}

#[test]
fn identification_or_a_failed_connection_allows_never_submitted() {
    let original = Reply::Read(Answer::Original);
    let rewound = Reply::Statement(Ok(()));
    let disconnected = Reply::Statement(Err(Failure::Disconnected));
    assert_eq!(drive(&[original]), ChangeEvidence::NoneObserved);
    // A failed original block, made readable again by its own savepoint; the
    // second reading can itself fail without undoing the identification.
    assert_eq!(
        drive(&[REFUSED, rewound, original]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(&[REFUSED, rewound, REFUSED]),
        ChangeEvidence::NoneObserved
    );
    // A savepoint name reused in a replacement block: the reading overrules it.
    let changed = Reply::Read(Answer::Changed);
    assert_eq!(
        drive(&[REFUSED, rewound, changed]),
        ChangeEvidence::Observed
    );
    // The connection failed at any step.
    let lost = Reply::Read(Answer::Failed(Failure::Disconnected));
    assert_eq!(drive(&[lost]), ChangeEvidence::NoneObserved);
    assert_eq!(
        drive(&[REFUSED, disconnected]),
        ChangeEvidence::NoneObserved
    );
    assert_eq!(
        drive(&[REFUSED, UNRESOLVED, disconnected]),
        ChangeEvidence::NoneObserved
    );
}

// Every path through the probe. `NoneObserved` needs a reading of the
// original XID, a successful rewind, or a failed connection; any reading of
// a changed transaction is `Observed`.
#[test]
fn every_probe_path_keeps_the_classification_invariant() {
    fn walk(state: Probe, path: &mut Vec<(Probe, Reply)>, paths: &mut usize) {
        let replies: Vec<Reply> = match state {
            Probe::Read | Probe::Reread => [
                Answer::Original,
                Answer::Changed,
                Answer::Failed(Failure::Disconnected),
                Answer::Failed(Failure::Unresolved),
            ]
            .map(Reply::Read)
            .to_vec(),
            Probe::Rewind | Probe::Rollback => {
                [Ok(()), Err(Failure::Disconnected), Err(Failure::Unresolved)]
                    .map(Reply::Statement)
                    .to_vec()
            }
            Probe::Decided(evidence) => {
                *paths += 1;
                let identified = path.iter().any(|step| {
                    matches!(
                        step,
                        (Probe::Read, Reply::Read(Answer::Original))
                            | (Probe::Rewind, Reply::Statement(Ok(())))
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
                if evidence == ChangeEvidence::NoneObserved {
                    assert!(identified || disconnected, "{path:?}");
                }
                if changed {
                    assert_eq!(evidence, ChangeEvidence::Observed, "{path:?}");
                }
                if !identified && !disconnected {
                    assert_eq!(evidence, ChangeEvidence::Observed, "{path:?}");
                }
                return;
            }
        };
        for reply in replies {
            let next = match (state, reply) {
                (Probe::Read, Reply::Read(answer)) => Probe::after_read(answer),
                (Probe::Reread, Reply::Read(answer)) => Probe::after_reread(answer),
                (Probe::Rewind, Reply::Statement(reply)) => Probe::after_rewind(reply),
                (Probe::Rollback, Reply::Statement(reply)) => Probe::after_rollback(reply),
                _ => unreachable!("replies are generated per state"),
            };
            path.push((state, reply));
            walk(next, path, paths);
            path.pop();
        }
    }
    let mut paths = 0;
    walk(Probe::Read, &mut Vec::new(), &mut paths);
    assert_eq!(paths, 11, "every path was checked");
}
