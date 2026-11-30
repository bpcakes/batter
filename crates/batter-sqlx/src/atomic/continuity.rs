//! Change evidence for a lost scope, and the probe that gathers it.
//!
//! Body SQL can end or replace the runner's transaction itself (`COMMIT`,
//! `ROLLBACK`, `PREPARE TRANSACTION`). Until continuity is confirmed again, a
//! native failure of a runner statement shows nothing about whether it did:
//! [`Unconfirmed`] holds the owner through that window and probes the same
//! session before such a failure is classified. After body SQL, only positive
//! identification of the original transaction, or proof that nothing can
//! answer on the connection, leaves a loss never-submitted. Classification
//! uses variants and probe replies only, never native error text or SQLSTATE.
use super::{
    PgAtomicTransaction, PgScopeFailure, PgScopeLoss, PgTransactionError,
    scope::{Continuity, ScopeSavepoint, command},
};
use sqlx::PgConnection;
use std::sync::Arc;

/// What the runner established about the transaction it began. A lost scope
/// carries this to completion, where it alone decides between
/// [`crate::PgAtomicError::CommitNotSubmitted`] and
/// [`crate::PgAtomicUncertainty::ScopeLost`]. `Observed` outranks
/// `NoneObserved` when two sources combine.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub(crate) enum ChangeEvidence {
    /// No check observed a change: no body SQL ran since continuity was last
    /// confirmed; after the failure the original transaction still answered
    /// or still held the scope savepoint; or nothing could be probed, because
    /// the connection itself failed (`sqlx::Error::Io`) or the operation was
    /// abandoned. That last case cannot exclude a body that ended the
    /// transaction itself first.
    NoneObserved,
    /// The transaction ended or was replaced, or its isolation or access mode
    /// changed; or after the failure the probe could not identify the session's
    /// transaction block as the original while the connection could still
    /// answer. Work may have committed.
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
/// Its only exits are [`Self::confirm`] and [`Self::recover`]. Each returns the
/// owner once continuity is confirmed or the scope savepoint identified the
/// original transaction, and otherwise classifies the failure after probing.
pub(crate) struct Unconfirmed<'s> {
    owner: PgAtomicTransaction,
    savepoint: &'s ScopeSavepoint,
}

/// What a failed probe statement shows about its connection, decided by the
/// `sqlx::Error` variant alone. In SQLx 0.9.0 a failed statement can be one
/// the server executed (an asynchronous notification without a listener
/// buffer ends it in `Protocol`), or one never sent (a stale error response
/// to an earlier statement is returned first); see the primary-source record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Failure {
    /// `sqlx::Error::Io`: the socket failed or reached end of stream, the only
    /// variant SQLx produces from the connection itself once it is set up.
    /// Nothing can answer on this connection any more.
    Disconnected,
    /// Every other variant, including future ones: the session may still
    /// answer, so the failure identifies nothing.
    Unresolved,
}

impl Failure {
    fn of(error: &sqlx::Error) -> Self {
        match error {
            sqlx::Error::Io(_) => Self::Disconnected,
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

/// The probe as an explicit state machine. Each state names the statement to
/// issue next; each transition consumes that statement's classified reply and
/// is pure. Only `SELECT`, `ROLLBACK TO SAVEPOINT` and `ROLLBACK` are issued,
/// so nothing here can commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Probe {
    /// Read continuity: XID, isolation and access mode.
    Read,
    /// The read identified nothing: roll back to the runner's savepoint,
    /// which only the original transaction holds, and which makes a failed
    /// block answer again without ending it.
    Rewind,
    /// The savepoint identified the original transaction: read again.
    Reread,
    /// Nothing identified the transaction: does the connection still answer?
    Rollback,
    /// Classified.
    Decided(ChangeEvidence),
}

impl Probe {
    fn after_read(answer: Answer) -> Self {
        match answer {
            Answer::Original | Answer::Failed(Failure::Disconnected) => {
                Self::Decided(ChangeEvidence::NoneObserved)
            }
            Answer::Changed => Self::Decided(ChangeEvidence::Observed),
            Answer::Failed(Failure::Unresolved) => Self::Rewind,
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
            // A savepoint of that name in a replacement block takes deliberate
            // manipulation; the reading still overrules the name.
            Answer::Changed => Self::Decided(ChangeEvidence::Observed),
            // Identified after the body's last statement; nothing ran since.
            Answer::Original | Answer::Failed(_) => Self::Decided(ChangeEvidence::NoneObserved),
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

    /// The body returned `Ok`: validate before the owner is used again.
    pub(crate) async fn confirm(mut self) -> Result<PgAtomicTransaction, Classified> {
        match self.owner.validate().await {
            Ok(()) => Ok(self.owner),
            Err(cause) => Err(self.classify(cause).await),
        }
    }

    /// The body returned `Err`: roll back to and release the savepoint.
    /// Success shows the original transaction still held it; the caller then
    /// validates or rolls back with the variant deciding.
    pub(crate) async fn recover(mut self) -> Result<PgAtomicTransaction, Classified> {
        match self
            .savepoint
            .rollback(self.owner.lease.connection_mut())
            .await
        {
            Ok(()) => Ok(self.owner),
            Err(cause) => Err(self.classify(cause).await),
        }
    }

    // A change variant is evidence by itself; a native failure is probed. The
    // retained cause is always the original failure, never a probe result.
    async fn classify(mut self, cause: PgTransactionError) -> Classified {
        let probe = match cause.change_evidence() {
            ChangeEvidence::Observed => ChangeEvidence::Observed,
            ChangeEvidence::NoneObserved => self.probe().await,
        };
        Classified::probed(cause, probe)
    }

    // Drive the probe to a decision. The owner is retired afterwards either way.
    async fn probe(&mut self) -> ChangeEvidence {
        let connection = self.owner.lease.connection_mut();
        let expected = self.owner.xid.as_str();
        let mut state = Probe::Read;
        loop {
            state = match state {
                Probe::Read => Probe::after_read(Answer::read(connection, expected).await),
                Probe::Rewind => Probe::after_rewind(
                    self.savepoint
                        .rewind(connection)
                        .await
                        .map_err(|error| Failure::of_statement(&error)),
                ),
                Probe::Reread => Probe::after_reread(Answer::read(connection, expected).await),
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
