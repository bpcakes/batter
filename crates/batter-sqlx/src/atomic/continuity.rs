use super::{
    PgAtomicTransaction, PgRollbackConfirmed, PgScopeFailure, PgScopeLoss, PgTransactionError,
    scope::{Continuity, ScopeSavepoint, command},
};
use sqlx::PgConnection;
use std::{io, sync::Arc};

// Variant ordering matters: `Observed` outranks `NoneObserved` when combining evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub(crate) enum ChangeEvidence {
    NoneObserved,
    Observed,
}

impl PgTransactionError {
    pub(crate) fn change_evidence(&self) -> ChangeEvidence {
        match self {
            Self::Query(_) => ChangeEvidence::NoneObserved,
            Self::TransactionBoundaryLost
            | Self::TransactionIsolationChanged
            | Self::TransactionAccessChanged => ChangeEvidence::Observed,
        }
    }
}

pub(crate) struct Classified {
    cause: PgTransactionError,
    evidence: ChangeEvidence,
}

impl Classified {
    pub(crate) fn by_variant(cause: PgTransactionError) -> Self {
        Self {
            evidence: cause.change_evidence(),
            cause,
        }
    }

    pub(crate) fn probed(cause: PgTransactionError, probe: ChangeEvidence) -> Self {
        Self {
            evidence: cause.change_evidence().max(probe),
            cause,
        }
    }

    // A failed RELEASE right after a continuity read means the savepoint may be gone
    // unless the transport itself disconnected.
    fn released(cause: PgTransactionError) -> Self {
        let evidence = match Failure::of_statement(&cause) {
            Failure::Disconnected => ChangeEvidence::NoneObserved,
            Failure::Desynchronized | Failure::Unresolved => ChangeEvidence::Observed,
        };
        Self::probed(cause, evidence)
    }
}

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

#[derive(Clone)]
pub(crate) struct Poison {
    cause: PgScopeLoss,
    evidence: ChangeEvidence,
}

impl Poison {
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

pub(crate) struct Unconfirmed<'s> {
    owner: PgAtomicTransaction,
    savepoint: &'s ScopeSavepoint,
}

// Classify strictly by error variant and terminal socket `io::ErrorKind`, never SQLSTATE or text.
// `Protocol` may leave SQLx's `pending_ready_for_query_count > 0` (e.g., COPY-IN), so probing
// further can hang in `wait_until_ready`; retire conservatively as `Observed` without probing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Failure {
    Disconnected,
    Desynchronized,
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
            sqlx::Error::Protocol(_) => Self::Desynchronized,
            _ => Self::Unresolved,
        }
    }

    fn of_statement(error: &PgTransactionError) -> Self {
        match error {
            PgTransactionError::Query(failure) => Self::of(failure.native()),
            PgTransactionError::TransactionBoundaryLost
            | PgTransactionError::TransactionIsolationChanged
            | PgTransactionError::TransactionAccessChanged => Self::Unresolved,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Answer {
    Original,
    Changed,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Savepoint {
    Held,
    Released,
}

// Probe state machine issuing only read/rollback statements (never COMMIT).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Probe {
    Read,
    Rewind,
    Reread,
    Verify,
    Rollback,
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
            (Answer::Changed | Answer::Failed(Failure::Desynchronized), _) => {
                Self::Decided(ChangeEvidence::Observed)
            }
            (Answer::Failed(Failure::Unresolved), Savepoint::Held) => Self::Rewind,
            (Answer::Failed(Failure::Unresolved), Savepoint::Released) => Self::Rollback,
        }
    }

    fn after_verify(reply: Result<(), Failure>) -> Self {
        match reply {
            Ok(()) | Err(Failure::Disconnected) => Self::Decided(ChangeEvidence::NoneObserved),
            Err(Failure::Desynchronized | Failure::Unresolved) => {
                Self::Decided(ChangeEvidence::Observed)
            }
        }
    }

    fn after_rewind(reply: Result<(), Failure>) -> Self {
        match reply {
            // Rewind alone does not prove identity: a replacement block can reuse the savepoint name.
            Ok(()) => Self::Reread,
            Err(Failure::Disconnected) => Self::Decided(ChangeEvidence::NoneObserved),
            Err(Failure::Desynchronized) => Self::Decided(ChangeEvidence::Observed),
            Err(Failure::Unresolved) => Self::Rollback,
        }
    }

    fn after_reread(answer: Answer) -> Self {
        match answer {
            Answer::Original | Answer::Failed(Failure::Disconnected) => {
                Self::Decided(ChangeEvidence::NoneObserved)
            }
            Answer::Changed | Answer::Failed(Failure::Desynchronized) => {
                Self::Decided(ChangeEvidence::Observed)
            }
            Answer::Failed(Failure::Unresolved) => Self::Rollback,
        }
    }

    fn after_rollback(reply: Result<(), Failure>) -> Self {
        match reply {
            Err(Failure::Disconnected) => Self::Decided(ChangeEvidence::NoneObserved),
            Ok(()) | Err(Failure::Desynchronized | Failure::Unresolved) => {
                Self::Decided(ChangeEvidence::Observed)
            }
        }
    }
}

impl<'s> Unconfirmed<'s> {
    pub(crate) fn new(owner: PgAtomicTransaction, savepoint: &'s ScopeSavepoint) -> Self {
        Self { owner, savepoint }
    }

    pub(crate) async fn confirm(mut self) -> Result<PgAtomicTransaction, Classified> {
        match self.owner.validate().await {
            Ok(()) => Ok(self.owner),
            Err(cause) => Err(self.classify(cause, Savepoint::Held).await),
        }
    }

    pub(crate) async fn settle(self) -> Result<PgAtomicTransaction, Classified> {
        let savepoint = self.savepoint;
        let mut owner = self.confirm().await?;
        match savepoint.release(owner.lease.connection_mut()).await {
            Ok(()) => Ok(owner),
            Err(cause) => Err(Classified::released(cause)),
        }
    }

    pub(crate) async fn recover(mut self) -> Result<PgAtomicTransaction, Classified> {
        match self.rewind_and_read().await {
            Ok(()) => Ok(self.owner),
            Err((cause, savepoint)) => Err(self.classify(cause, savepoint).await),
        }
    }

    pub(crate) async fn reject(mut self) -> Result<PgRollbackConfirmed, Classified> {
        if let Err((cause, savepoint)) = self.rewind_and_read().await {
            return Err(self.classify(cause, savepoint).await);
        }
        match command(self.owner.lease.connection_mut(), "ROLLBACK").await {
            Ok(()) => Ok(PgRollbackConfirmed(())),
            Err(cause) => Err(Classified::by_variant(cause)),
        }
    }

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

    async fn classify(mut self, cause: PgTransactionError, savepoint: Savepoint) -> Classified {
        let probe = match (cause.change_evidence(), Failure::of_statement(&cause)) {
            (ChangeEvidence::Observed, _) | (_, Failure::Desynchronized) => {
                ChangeEvidence::Observed
            }
            (ChangeEvidence::NoneObserved, _) => self.probe(savepoint).await,
        };
        Classified::probed(cause, probe)
    }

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
