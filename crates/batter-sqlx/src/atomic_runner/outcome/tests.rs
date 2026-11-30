//! Classification at completion, without a database: every loss and commit
//! failure maps to exactly one outcome, by its variant and the evidence the
//! scope recorded beside it.
use super::*;
use crate::{
    CommitNotSubmitted, CommitUnconfirmed, PgScopeFailure,
    atomic::{Classified, Lost},
};

const MARKER: &str = "private-native-marker";

fn native() -> SqlxFailure {
    sqlx::Error::Protocol(MARKER.into()).into()
}

// The first loss exactly as a scope records it, with the shared cause the
// body received.
fn recorded(classified: Classified) -> (Poison, Arc<PgTransactionError>) {
    let lost = Lost::<()>::transaction(classified);
    let PgScopeFailure::Transaction(shared) = &lost.failure else {
        unreachable!("a transaction loss");
    };
    (lost.poison(), Arc::clone(shared))
}

fn changes() -> [PgTransactionError; 3] {
    [
        PgTransactionError::TransactionBoundaryLost,
        PgTransactionError::TransactionIsolationChanged,
        PgTransactionError::TransactionAccessChanged,
    ]
}

fn has_marker(failure: &SqlxFailure) -> bool {
    matches!(failure.native(), sqlx::Error::Protocol(text) if text == MARKER)
}

#[test]
fn abandonment_and_native_scope_loss_were_never_submitted() {
    let error = PgAtomicError::<u8, ()>::scope_lost(Ok(7), Poison::abandoned());
    let PgAtomicError::CommitNotSubmitted(evidence) = error else {
        panic!("abandonment never submitted COMMIT");
    };
    assert!(matches!(evidence.result(), Ok(7)));
    assert!(matches!(evidence.cause(), PgScopeLoss::OperationAbandoned));

    // No body SQL since the last confirmation, or a probe that reached the
    // original transaction or no session at all: no change was observed.
    for classified in [
        Classified::by_variant(PgTransactionError::Query(native())),
        Classified::probed(
            PgTransactionError::Query(native()),
            ChangeEvidence::NoneObserved,
        ),
    ] {
        let (poison, shared) = recorded(classified);
        let error = PgAtomicError::<u8, &str>::scope_lost(Err("body"), poison);
        let PgAtomicError::CommitNotSubmitted(evidence) = error else {
            panic!("a native failure is no change evidence");
        };
        let (result, cause) = evidence.into_parts();
        assert_eq!(result, Err("body"));
        let PgScopeLoss::Transaction(cause) = cause else {
            panic!("native cause retained");
        };
        assert!(
            Arc::ptr_eq(&cause, &shared),
            "first cause keeps its identity"
        );
    }
}

#[test]
fn observed_changes_stay_uncertain_wherever_they_end_the_scope() {
    for (change, same) in changes().into_iter().zip(changes()) {
        // A probe can never lower what the variant itself shows.
        for classified in [
            Classified::by_variant(change),
            Classified::probed(same, ChangeEvidence::NoneObserved),
        ] {
            let (poison, shared) = recorded(classified);
            let error = PgAtomicError::<u8, ()>::scope_lost(Ok(3), poison);
            let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
                result: Ok(3),
                cause: PgScopeLoss::Transaction(cause),
            }) = error
            else {
                panic!("change evidence must stay uncertain");
            };
            assert!(Arc::ptr_eq(&cause, &shared));
        }
    }
}

#[test]
fn a_probe_that_observed_change_keeps_the_native_cause_uncertain() {
    // After body SQL, savepoint recovery failed natively and the probe then
    // found the transaction ended: uncertain, holding the native failure.
    let lost = Lost::recovery(
        "application rejection",
        Classified::probed(
            PgTransactionError::Query(native()),
            ChangeEvidence::Observed,
        ),
    );
    let poison = lost.poison();
    let PgScopeFailure::Recovery {
        application,
        recovery,
    } = lost.failure
    else {
        panic!("recovery keeps the application error and the native cause");
    };
    assert_eq!(application, "application rejection");
    let error = PgAtomicError::<u8, &str>::scope_lost(Err("body"), poison);
    let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
        result: Err("body"),
        cause: PgScopeLoss::Transaction(cause),
    }) = error
    else {
        panic!("a probe that observed change is never CommitNotSubmitted");
    };
    assert!(
        Arc::ptr_eq(&cause, &recovery),
        "the native cause is retained, not replaced by the probe"
    );
    assert!(matches!(&*cause, PgTransactionError::Query(failure) if has_marker(failure)));
}

#[test]
fn validation_before_commit_splits_native_failure_from_change() {
    let PgCommitError::NotSubmitted(evidence) =
        PgCommitError::before_submission(PgTransactionError::Query(native()))
    else {
        panic!("native validation failure never submitted COMMIT");
    };
    assert!(has_marker(evidence.cause()));
    for change in changes() {
        let PgCommitError::TransactionChanged(retained) = PgCommitError::before_submission(change)
        else {
            panic!("a change seen before COMMIT is not an unconfirmed commit");
        };
        assert_eq!(retained.change_evidence(), ChangeEvidence::Observed);
    }
}

#[test]
fn commit_failures_map_to_one_outcome_each() {
    let error = PgAtomicError::<u8, ()>::commit_failed(
        11,
        PgCommitError::before_submission(PgTransactionError::Query(native())),
    );
    let PgAtomicError::CommitNotSubmitted(evidence) = error else {
        panic!("validation failure before COMMIT is not uncertain");
    };
    assert!(matches!(evidence.result(), Ok(11)));
    let PgScopeLoss::Transaction(cause) = evidence.cause() else {
        panic!("native cause retained");
    };
    assert!(matches!(&**cause, PgTransactionError::Query(failure) if has_marker(failure)));

    for change in changes() {
        let error =
            PgAtomicError::<u8, ()>::commit_failed(12, PgCommitError::before_submission(change));
        let PgAtomicError::Uncertain(PgAtomicUncertainty::ScopeLost {
            result: Ok(12),
            cause: PgScopeLoss::Transaction(cause),
        }) = error
        else {
            panic!("a change before COMMIT stays uncertain, not CommitUnconfirmed");
        };
        assert_eq!(cause.change_evidence(), ChangeEvidence::Observed);
    }

    let error = PgAtomicError::<u8, ()>::commit_failed(
        13,
        PgCommitError::Unconfirmed(CommitUnconfirmed(native())),
    );
    let PgAtomicError::Uncertain(PgAtomicUncertainty::CommitUnconfirmed { output: 13, cause }) =
        error
    else {
        panic!("only a submitted COMMIT is unconfirmed");
    };
    assert!(has_marker(&cause));
}

#[test]
fn new_outcomes_redact_formatting_and_keep_sources() {
    use std::error::Error as _;
    let (poison, _) = recorded(Classified::by_variant(PgTransactionError::Query(native())));
    let evidence = PgAtomicError::<&str, std::io::Error>::scope_lost(Ok(MARKER), poison);
    let not_submitted = CommitNotSubmitted(native());
    let commit = PgCommitError::NotSubmitted(CommitNotSubmitted(native()));
    let formatted =
        format!("{evidence} {evidence:?} {not_submitted} {not_submitted:?} {commit} {commit:?}");
    assert!(
        !formatted.contains(MARKER),
        "native contents are never formatted"
    );
    let loss = evidence
        .source()
        .and_then(|source| source.downcast_ref::<PgScopeLoss>())
        .expect("the outcome's source is the retained loss");
    // Loss -> shared transaction error -> redacted SqlxFailure -> native error.
    let native_source = loss
        .source()
        .and_then(|source| source.source())
        .and_then(|source| source.source())
        .and_then(|source| source.downcast_ref::<sqlx::Error>());
    assert!(matches!(native_source, Some(sqlx::Error::Protocol(text)) if text == MARKER));
    let PgAtomicError::CommitNotSubmitted(evidence) = evidence else {
        unreachable!("classified above");
    };
    assert!(!format!("{evidence} {evidence:?}").contains(MARKER));
    assert!(evidence.source().is_some());
    assert!(
        commit
            .source()
            .is_some_and(|source| source.is::<CommitNotSubmitted>())
    );
}
