//! Change evidence for a lost scope, and the probe that gathers it.
//!
//! Body SQL can end or replace the runner's transaction itself (`COMMIT`,
//! `ROLLBACK`, `PREPARE TRANSACTION`). Until continuity is confirmed again, a
//! native failure of a runner statement shows nothing about whether it did:
//! [`Unconfirmed`] holds the owner through that window and probes the same
//! session before such a failure is classified. After body SQL, a loss is
//! never-submitted only when a continuity reading identified the original
//! transaction, together with the savepoint the runner still held at the
//! failed step, or a failed connection proves that nothing can answer on it;
//! every other result is uncertain. A body can remove that savepoint without
//! naming it, by rolling back to an earlier application savepoint, so only a
//! successful rollback to it shows that it is still there. A savepoint name
//! identifies nothing by itself: a replacement block can create one with the
//! same name. The runner notices a removed savepoint only through its own
//! statements on that name; a body that uses the generated name is outside the
//! runner's guarantees.
//! Classification uses variants, I/O error kinds and probe replies only, never
//! native error text or SQLSTATE.
use super::{
    PgAtomicTransaction, PgRollbackConfirmed, PgScopeFailure, PgScopeLoss, PgTransactionError,
    scope::{Continuity, ScopeSavepoint, command},
};
use sqlx::PgConnection;
use std::{io, sync::Arc};

/// What the runner established about the transaction it began. A lost scope
/// carries this to completion, where it alone decides between
/// [`crate::PgAtomicError::CommitNotSubmitted`] and
/// [`crate::PgAtomicUncertainty::ScopeLost`]. `Observed` outranks
/// `NoneObserved` when two sources combine.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub(crate) enum ChangeEvidence {
    /// No check observed a change: no body SQL ran since a continuity reading
    /// last identified the original transaction; a reading after the failure
    /// identified it, with a successful rollback to the savepoint the runner
    /// still held; or nothing could be probed, because the connection itself
    /// failed or the operation was abandoned. That last case cannot exclude a
    /// body that ended the transaction itself first.
    NoneObserved,
    /// The transaction ended or was replaced, or its isolation or access mode
    /// changed; or no reading identified the session's transaction block as
    /// the original while the connection could still answer; or the savepoint
    /// the runner still held could not be confirmed. Work may have committed.
    Observed,
}

impl PgTransactionError {
    // What the variant alone shows: a native failure is no evidence of change.
    pub(crate) fn change_evidence(&self) -> ChangeEvidence {
        match self {
            Self::Query(_) => ChangeEvidence::NoneObserved,
            Self::TransactionBoundaryLost
            | Self::TransactionIsolationChanged
            | Self::TransactionAccessChanged => ChangeEvidence::Observed,
        }
    }
}

/// A terminal transaction cause and the evidence that classifies it. The
/// evidence never drops below what the cause's variant shows.
pub(crate) struct Classified {
    cause: PgTransactionError,
    evidence: ChangeEvidence,
}

impl Classified {
    // No body SQL ran since continuity was last confirmed: the variant decides.
    pub(crate) fn by_variant(cause: PgTransactionError) -> Self {
        Self {
            evidence: cause.change_evidence(),
            cause,
        }
    }

    // A failure after body SQL, with what the probe of its session found.
    pub(crate) fn probed(cause: PgTransactionError, probe: ChangeEvidence) -> Self {
        Self {
            evidence: cause.change_evidence().max(probe),
            cause,
        }
    }

    // A failed RELEASE of the runner's savepoint right after a reading
    // identified the original transaction. Unless the connection failed, the
    // savepoint is gone: the body released or rolled past it, and a missing
    // runner savepoint stays uncertain while the session can answer.
    fn released(cause: PgTransactionError) -> Self {
        let evidence = match Failure::of_statement(&cause) {
            Failure::Disconnected => ChangeEvidence::NoneObserved,
            Failure::Unresolved => ChangeEvidence::Observed,
        };
        Self::probed(cause, evidence)
    }
}

/// A terminal scope failure with its classifying evidence. The failure keeps
/// every original cause; the evidence never replaces one.
pub(crate) struct Lost<E> {
    pub(crate) failure: PgScopeFailure<E>,
    evidence: ChangeEvidence,
}

impl<E> Lost<E> {
    pub(crate) fn transaction(classified: Classified) -> Self {
        Self {
            failure: PgScopeFailure::Transaction(Arc::new(classified.cause)),
            evidence: classified.evidence,
        }
    }

    pub(crate) fn recovery(application: E, classified: Classified) -> Self {
        Self {
            failure: PgScopeFailure::Recovery {
                application,
                recovery: Arc::new(classified.cause),
            },
            evidence: classified.evidence,
        }
    }

    /// The scope's first loss, sharing the cause the body receives.
    pub(crate) fn poison(&self) -> Poison {
        Poison {
            cause: self.failure.loss(),
            evidence: self.evidence,
        }
    }
}

impl<E> From<PgTransactionError> for Lost<E> {
    fn from(cause: PgTransactionError) -> Self {
        Self::transaction(Classified::by_variant(cause))
    }
}

/// A scope's first loss and the evidence that classifies it at completion.
#[derive(Clone)]
pub(crate) struct Poison {
    cause: PgScopeLoss,
    evidence: ChangeEvidence,
}

impl Poison {
    // A dropped operation took its owner and session along, so nothing can be
    // probed: transaction control the body issued before the drop is residual.
    pub(crate) fn abandoned() -> Self {
        Self {
            cause: PgScopeLoss::OperationAbandoned,
            evidence: ChangeEvidence::NoneObserved,
        }
    }

    pub(crate) fn cause(&self) -> &PgScopeLoss {
        &self.cause
    }

    pub(crate) fn into_parts(self) -> (PgScopeLoss, ChangeEvidence) {
        (self.cause, self.evidence)
    }
}

/// The owner after body SQL ran and before continuity is confirmed again.
///
/// Its exits are [`Self::confirm`], [`Self::settle`], [`Self::recover`] and
/// [`Self::reject`]. Each returns the owner, or rolls it back, only after a
/// continuity reading identified the original transaction, and otherwise
/// classifies the failure; a native failure before that reading is probed.
/// The runner statements, and their number, are the same as without the
/// typestate: the probe adds statements only after such a failure.
pub(crate) struct Unconfirmed<'s> {
    owner: PgAtomicTransaction,
    savepoint: &'s ScopeSavepoint,
}

/// What a failed probe statement shows about its connection, decided by the
/// `sqlx::Error` variant and, for `Io`, the error kind alone. In SQLx 0.9.0 a
/// failed statement can be one the server executed (an asynchronous
/// notification without a listener buffer ends it in `Protocol`), or one never
/// sent (a stale error response to an earlier statement is returned first),
/// and a socket write error of any kind but `WouldBlock` is returned as `Io`;
/// see the primary-source record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Failure {
    /// `sqlx::Error::Io` whose kind shows the transport is gone: end of stream,
    /// a reset, aborted or unconnected socket, a broken pipe, or a connection
    /// the kernel timed out. Nothing can answer on this connection any more.
    Disconnected,
    /// Every other variant or I/O kind, including future ones: the session may
    /// still answer, so the failure identifies nothing.
    Unresolved,
}

impl Failure {
    fn of(error: &sqlx::Error) -> Self {
        match error {
            sqlx::Error::Io(error) => match error.kind() {
                io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
                | io::ErrorKind::TimedOut => Self::Disconnected,
                _ => Self::Unresolved,
            },
            _ => Self::Unresolved,
        }
    }

    fn of_statement(error: &PgTransactionError) -> Self {
        match error {
            PgTransactionError::Query(failure) => Self::of(failure.native()),
            // Statements report only native failures; anything else proves nothing.
            PgTransactionError::TransactionBoundaryLost
            | PgTransactionError::TransactionIsolationChanged
            | PgTransactionError::TransactionAccessChanged => Self::Unresolved,
        }
    }
}

/// How the session answered a continuity read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Answer {
    /// The original transaction, with its isolation and access mode.
    Original,
    /// No transaction, another one, or a changed isolation or access mode.
    Changed,
    /// No reading: see [`Failure`].
    Failed(Failure),
}

impl Answer {
    async fn read(connection: &mut PgConnection, expected_xid: &str) -> Self {
        match Continuity::read(connection).await {
            Ok(continuity) => match continuity.check(expected_xid) {
                Ok(()) => Self::Original,
                Err(_) => Self::Changed,
            },
            Err(error) => Self::Failed(Failure::of(&error)),
        }
    }
}

/// Whether the runner still holds its savepoint at the step that failed. While
/// it does, the savepoint's presence is part of what identifies the original
/// block: a body can remove it without naming it, by rolling back to an
/// earlier application savepoint, and leave the transaction open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Savepoint {
    /// Not yet released: validation before release, or recovery's own
    /// `ROLLBACK TO` or `RELEASE` failed.
    Held,
    /// Recovery rolled back to it and released it; only its reading remained.
    Released,
}

/// The probe as an explicit state machine. Each state names the statement to
/// issue next; each transition consumes that statement's classified reply and
/// is pure. Only `SELECT`, `ROLLBACK TO SAVEPOINT` and `ROLLBACK` are issued,
/// so nothing here can commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Probe {
    /// Read continuity: XID, isolation and access mode.
    Read,
    /// The read identified nothing: roll back to the runner's savepoint, which
    /// makes a failed block answer again without ending it.
    Rewind,
    /// The rewind succeeded: read again. Only the reading identifies, because
    /// a replacement block can hold a savepoint of the same name.
    Reread,
    /// The reading found the original transaction while the runner still holds
    /// its savepoint: roll back to it to confirm that it still exists.
    Verify,
    /// Nothing identified the transaction: does the connection still answer?
    Rollback,
    /// Classified.
    Decided(ChangeEvidence),
}

impl Probe {
    fn after_read(answer: Answer, savepoint: Savepoint) -> Self {
        match (answer, savepoint) {
            (Answer::Original, Savepoint::Held) => Self::Verify,
            (Answer::Original, Savepoint::Released)
            | (Answer::Failed(Failure::Disconnected), _) => {
                Self::Decided(ChangeEvidence::NoneObserved)
            }
            (Answer::Changed, _) => Self::Decided(ChangeEvidence::Observed),
            (Answer::Failed(Failure::Unresolved), Savepoint::Held) => Self::Rewind,
            // A released savepoint cannot make a failed block answer again.
            (Answer::Failed(Failure::Unresolved), Savepoint::Released) => Self::Rollback,
        }
    }

    fn after_verify(reply: Result<(), Failure>) -> Self {
        match reply {
            Ok(()) | Err(Failure::Disconnected) => Self::Decided(ChangeEvidence::NoneObserved),
            // The held savepoint is unconfirmed while the session may still
            // answer: it may be gone, or the check never reached the session.
            Err(Failure::Unresolved) => Self::Decided(ChangeEvidence::Observed),
        }
    }

    fn after_rewind(reply: Result<(), Failure>) -> Self {
        match reply {
            Ok(()) => Self::Reread,
            Err(Failure::Disconnected) => Self::Decided(ChangeEvidence::NoneObserved),
            Err(Failure::Unresolved) => Self::Rollback,
        }
    }

    fn after_reread(answer: Answer) -> Self {
        match answer {
            Answer::Original | Answer::Failed(Failure::Disconnected) => {
                Self::Decided(ChangeEvidence::NoneObserved)
            }
            Answer::Changed => Self::Decided(ChangeEvidence::Observed),
            // The name rolled back, but nothing read the transaction.
            Answer::Failed(Failure::Unresolved) => Self::Rollback,
        }
    }

    fn after_rollback(reply: Result<(), Failure>) -> Self {
        match reply {
            // Proof that nothing can answer on this connection.
            Err(Failure::Disconnected) => Self::Decided(ChangeEvidence::NoneObserved),
            // The session answered, or may have: an unidentified block, as
            // after a body COMMIT and a failed replacement.
            Ok(()) | Err(Failure::Unresolved) => Self::Decided(ChangeEvidence::Observed),
        }
    }
}

impl<'s> Unconfirmed<'s> {
    // `savepoint` is the outermost savepoint the runner made before the body:
    // the operation savepoint, or the fail-fast guard.
    pub(crate) fn new(owner: PgAtomicTransaction, savepoint: &'s ScopeSavepoint) -> Self {
        Self { owner, savepoint }
    }

    /// The body returned `Ok` and the savepoint stays (the fail-fast guard):
    /// validate before the owner is used again.
    pub(crate) async fn confirm(mut self) -> Result<PgAtomicTransaction, Classified> {
        match self.owner.validate().await {
            Ok(()) => Ok(self.owner),
            Err(cause) => Err(self.classify(cause, Savepoint::Held).await),
        }
    }

    /// The body returned `Ok` inside its operation savepoint: validate, then
    /// release the savepoint. RELEASE merges subtransactions without changing
    /// the checked top-level XID, role or GUCs, but its acknowledgement still
    /// matters: failure or cancellation must not return a reusable owner.
    pub(crate) async fn settle(self) -> Result<PgAtomicTransaction, Classified> {
        let savepoint = self.savepoint;
        let mut owner = self.confirm().await?;
        match savepoint.release(owner.lease.connection_mut()).await {
            Ok(()) => Ok(owner),
            Err(cause) => Err(Classified::released(cause)),
        }
    }

    /// The body returned `Err`: roll back to and release the savepoint, then
    /// read continuity. The rollback shows that the savepoint was still there;
    /// only the reading identifies the original transaction.
    pub(crate) async fn recover(mut self) -> Result<PgAtomicTransaction, Classified> {
        match self.rewind_and_read().await {
            Ok(()) => Ok(self.owner),
            Err((cause, savepoint)) => Err(self.classify(cause, savepoint).await),
        }
    }

    /// A fail-fast rejection: recover as [`Self::recover`] does, then roll the
    /// whole transaction back with no statement between that reading and
    /// `ROLLBACK`, so a failed `ROLLBACK` is classified by its variant.
    pub(crate) async fn reject(mut self) -> Result<PgRollbackConfirmed, Classified> {
        if let Err((cause, savepoint)) = self.rewind_and_read().await {
            return Err(self.classify(cause, savepoint).await);
        }
        match command(self.owner.lease.connection_mut(), "ROLLBACK").await {
            Ok(()) => Ok(PgRollbackConfirmed(())),
            Err(cause) => Err(Classified::by_variant(cause)),
        }
    }

    // Savepoint rollback and release, then the identifying reading. A failure
    // says whether the runner still held its savepoint at that step; a failed
    // RELEASE may or may not have removed it, so it still counts as held.
    async fn rewind_and_read(&mut self) -> Result<(), (PgTransactionError, Savepoint)> {
        let connection = self.owner.lease.connection_mut();
        let held = |cause| (cause, Savepoint::Held);
        self.savepoint.rewind(connection).await.map_err(held)?;
        self.savepoint.release(connection).await.map_err(held)?;
        self.owner
            .validate()
            .await
            .map_err(|cause| (cause, Savepoint::Released))
    }

    // A change variant is evidence by itself; a native failure is probed. The
    // retained cause is always the original failure, never a probe result.
    async fn classify(mut self, cause: PgTransactionError, savepoint: Savepoint) -> Classified {
        let probe = match cause.change_evidence() {
            ChangeEvidence::Observed => ChangeEvidence::Observed,
            ChangeEvidence::NoneObserved => self.probe(savepoint).await,
        };
        Classified::probed(cause, probe)
    }

    // Drive the probe to a decision. The owner is retired afterwards either way.
    async fn probe(&mut self, savepoint: Savepoint) -> ChangeEvidence {
        let connection = self.owner.lease.connection_mut();
        let expected = self.owner.xid.as_str();
        let mut state = Probe::Read;
        loop {
            state = match state {
                Probe::Read => {
                    Probe::after_read(Answer::read(connection, expected).await, savepoint)
                }
                Probe::Rewind => Probe::after_rewind(
                    self.savepoint
                        .rewind(connection)
                        .await
                        .map_err(|error| Failure::of_statement(&error)),
                ),
                Probe::Reread => Probe::after_reread(Answer::read(connection, expected).await),
                Probe::Verify => Probe::after_verify(
                    self.savepoint
                        .rewind(connection)
                        .await
                        .map_err(|error| Failure::of_statement(&error)),
                ),
                Probe::Rollback => Probe::after_rollback(
                    command(connection, "ROLLBACK")
                        .await
                        .map_err(|error| Failure::of_statement(&error)),
                ),
                Probe::Decided(evidence) => return evidence,
            };
        }
    }
}

#[cfg(test)]
mod tests;
