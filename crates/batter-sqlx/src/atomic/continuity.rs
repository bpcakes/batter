//! Change evidence for a lost scope, and the probe that gathers it.
//!
//! Body SQL can end or replace the runner's transaction itself (`COMMIT`,
//! `ROLLBACK`, `PREPARE TRANSACTION`). Until continuity is confirmed again, a
//! native failure of a runner statement shows nothing about whether it did:
//! [`Unconfirmed`] holds the owner through that window and probes the same
//! session before such a failure is classified. Classification uses variants
//! and probe replies only, never native error text or SQLSTATE.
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
    /// the session no longer answered or the operation was abandoned. That
    /// last case cannot exclude a body that ended the transaction itself first.
    NoneObserved,
    /// The transaction ended or was replaced, or its isolation or access mode
    /// changed; or after the failure the session still answered from a
    /// transaction block that no longer held the scope savepoint, so it cannot
    /// be identified as the original. Work may have committed.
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

/// How a session answered the continuity read.
enum Answer {
    /// The original transaction, with its isolation and access mode.
    Original,
    /// No transaction, another one, or a changed isolation or access mode.
    Changed,
    /// The read failed natively: an aborted transaction block, or no session.
    Unanswered,
}

impl Answer {
    async fn read(connection: &mut PgConnection, expected_xid: &str) -> Self {
        match Continuity::read(connection).await {
            Ok(continuity) => match continuity.check(expected_xid) {
                Ok(()) => Self::Original,
                Err(_) => Self::Changed,
            },
            Err(_) => Self::Unanswered,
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

    // Issues only SELECT, ROLLBACK TO SAVEPOINT and ROLLBACK: nothing here can
    // commit. The owner is retired afterwards either way.
    async fn probe(&mut self) -> ChangeEvidence {
        let connection = self.owner.lease.connection_mut();
        let expected = self.owner.xid.as_str();
        match Answer::read(connection, expected).await {
            Answer::Original => return ChangeEvidence::NoneObserved,
            Answer::Changed => return ChangeEvidence::Observed,
            Answer::Unanswered => {}
        }
        // An aborted block answers only transaction control. The savepoint
        // exists only inside the original transaction.
        match self.savepoint.rewind(connection).await {
            Ok(()) => match Answer::read(connection, expected).await {
                Answer::Changed => ChangeEvidence::Observed,
                // Identified after the body's last statement; nothing ran since.
                Answer::Original | Answer::Unanswered => ChangeEvidence::NoneObserved,
            },
            // A session that still answers holds a block the probe cannot
            // identify, as after a body COMMIT and a failed replacement. One
            // that no longer answers cannot be probed.
            Err(_) => match command(connection, "ROLLBACK").await {
                Ok(()) => ChangeEvidence::Observed,
                Err(_) => ChangeEvidence::NoneObserved,
            },
        }
    }
}
