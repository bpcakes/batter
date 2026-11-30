//! Rerun orchestration over scripted attempts, without a database: which
//! first outcomes authorize the one rerun, and that no third attempt exists.
use super::*;
use crate::{
    PgAtomicUncertainty, PgScopeFailure, PgScopeLoss, PgTransactionError,
    atomic::{ChangeEvidence, Classified, Lost, Poison},
};
use batter_core::operation::{Interruption, OperationOwner, RootDeadline};
use std::{collections::VecDeque, sync::Arc, time::Duration};

type Attempt = PgAttemptResult<u8, &'static str>;

fn native() -> PgTransactionError {
    PgTransactionError::Query(sqlx::Error::Protocol("private-native-marker".into()).into())
}

// A first attempt whose scope recorded `classified` as its first loss.
fn lost(result: Result<u8, PgScopeError<&'static str>>, classified: Classified) -> Attempt {
    let poison = Lost::<()>::transaction(classified).poison();
    Err(OperationError::Failed(PgAtomicError::scope_lost(
        result, poison,
    )))
}

fn not_submitted(result: Result<u8, PgScopeError<&'static str>>) -> Attempt {
    lost(result, Classified::by_variant(native()))
}

fn terminal() -> PgScopeError<&'static str> {
    PgScopeError::Terminal(PgScopeFailure::OperationAbandoned)
}

fn live() -> OperationOwner {
    OperationOwner::new(Duration::from_secs(5)).unwrap()
}

// Drive the orchestration with scripted attempts and count the calls.
async fn drive(
    context: &OperationContext,
    script: Vec<Attempt>,
) -> (PgRerunOutcome<u8, &'static str>, usize) {
    let mut script = VecDeque::from(script);
    let mut calls = 0;
    let outcome = rerun_once(context, || {
        calls += 1;
        let next = script.pop_front().expect("no unscripted attempt");
        async move { next }
    })
    .await;
    (outcome, calls)
}

#[tokio::test]
async fn final_first_outcomes_never_rerun() {
    let owner = live();
    let finals: [fn() -> Attempt; 8] = [
        || Ok(1),
        || {
            Err(OperationError::Failed(PgAtomicError::Rejected(
                PgScopeError::Application("no"),
            )))
        },
        || {
            Err(OperationError::Failed(PgAtomicError::Begin(
                PgTransactionError::TransactionBoundaryLost,
            )))
        },
        || Err(OperationError::Interrupted(Interruption::DeadlineExceeded)),
        || {
            Err(OperationError::Failed(PgAtomicError::Uncertain(
                PgAtomicUncertainty::CommitUnconfirmed {
                    output: 2,
                    cause: sqlx::Error::PoolClosed.into(),
                },
            )))
        },
        || {
            Err(OperationError::Failed(PgAtomicError::Uncertain(
                PgAtomicUncertainty::RollbackUnconfirmed {
                    rejection: PgScopeError::Application("no"),
                    cause: PgTransactionError::TransactionBoundaryLost,
                },
            )))
        },
        // Observed transaction control is uncertain, never a rerun.
        || {
            lost(
                Ok(3),
                Classified::by_variant(PgTransactionError::TransactionBoundaryLost),
            )
        },
        // A body that ended its own transaction and then failed: recovery
        // failed natively and the probe observed the change.
        || {
            lost(
                Err(PgScopeError::Terminal(PgScopeFailure::Recovery {
                    application: "rejected after its own COMMIT",
                    recovery: Arc::new(native()),
                })),
                Classified::probed(native(), ChangeEvidence::Observed),
            )
        },
    ];
    for (index, outcome) in finals.into_iter().enumerate() {
        let (outcome, calls) = drive(owner.context(), vec![outcome()]).await;
        assert_eq!(calls, 1, "final outcome {index} was rerun");
        assert!(matches!(outcome, PgRerunOutcome::Single(_)), "{index}");
        assert!(outcome.first_attempt().is_none());
    }
}

#[tokio::test]
async fn not_submitted_without_rejection_reruns_exactly_once_and_keeps_evidence() {
    let owner = live();
    for first in [not_submitted(Ok(4)), not_submitted(Err(terminal()))] {
        let (outcome, calls) = drive(owner.context(), vec![first, Ok(5)]).await;
        assert_eq!(calls, 2, "exactly one rerun");
        let PgRerunOutcome::Rerun { first, outcome } = outcome else {
            panic!("never-submitted first attempt must rerun");
        };
        assert!(matches!(outcome, Ok(5)));
        assert!(matches!(
            first.result(),
            Ok(4) | Err(PgScopeError::Terminal(_))
        ));
        assert!(matches!(first.cause(), PgScopeLoss::Transaction(_)));
    }
}

#[tokio::test]
async fn a_second_never_submitted_attempt_is_final() {
    let owner = live();
    let (outcome, calls) = drive(
        owner.context(),
        vec![not_submitted(Ok(6)), not_submitted(Ok(7))],
    )
    .await;
    assert_eq!(calls, 2, "no third attempt exists");
    let PgRerunOutcome::Rerun {
        first,
        outcome: Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(second))),
    } = outcome
    else {
        panic!("the rerun's own outcome is final");
    };
    assert!(matches!(first.result(), Ok(6)));
    assert!(matches!(second.result(), Ok(7)));
}

#[tokio::test]
async fn a_body_rejection_after_loss_is_final() {
    let owner = live();
    let (outcome, calls) = drive(
        owner.context(),
        vec![not_submitted(Err(PgScopeError::Application("rejected")))],
    )
    .await;
    assert_eq!(calls, 1);
    let PgRerunOutcome::Single(Err(OperationError::Failed(PgAtomicError::CommitNotSubmitted(
        first,
    )))) = outcome
    else {
        panic!("a rejection keeps the never-submitted evidence as the final outcome");
    };
    assert!(matches!(
        first.result(),
        Err(PgScopeError::Application("rejected"))
    ));
}

// An operation closure returned its own error and its savepoint recovery then
// failed on a session that no longer answers. Exactly what the scope hands the
// body when that loss happens.
fn lost_recovery(application: &'static str) -> (PgScopeFailure<&'static str>, Poison) {
    let lost = Lost::recovery(
        application,
        Classified::probed(native(), ChangeEvidence::NoneObserved),
    );
    let poison = lost.poison();
    (lost.failure, poison)
}

#[tokio::test]
async fn a_propagated_recovery_loss_is_rerun_even_with_the_operations_own_error() {
    let owner = live();
    let (failure, poison) = lost_recovery("business rejection");
    // The body propagates the Terminal with `?`: the library cannot tell the
    // operation's rejection from a statement failure of the same loss.
    let first = Err(OperationError::Failed(PgAtomicError::scope_lost(
        Err(PgScopeError::Terminal(failure)),
        poison,
    )));
    let (outcome, calls) = drive(owner.context(), vec![first, Ok(5)]).await;
    assert_eq!(
        calls, 2,
        "a propagated Terminal is not a returned rejection"
    );
    let PgRerunOutcome::Rerun { first, outcome } = outcome else {
        panic!("rerun after a propagated recovery loss");
    };
    assert!(matches!(
        first.result(),
        Err(PgScopeError::Terminal(PgScopeFailure::Recovery {
            application: "business rejection",
            ..
        }))
    ));
    assert!(matches!(outcome, Ok(5)));
}

#[tokio::test]
async fn a_lost_recovery_returned_as_application_is_never_rerun() {
    let owner = live();
    let (failure, poison) = lost_recovery("business rejection");
    // The body keeps its own rejection final by returning it as Application.
    let PgScopeFailure::Recovery { application, .. } = failure else {
        unreachable!("built as a recovery loss");
    };
    let first = Err(OperationError::Failed(PgAtomicError::scope_lost(
        Err(PgScopeError::Application(application)),
        poison,
    )));
    let (outcome, calls) = drive(owner.context(), vec![first]).await;
    assert_eq!(calls, 1);
    assert!(matches!(
        outcome,
        PgRerunOutcome::Single(Err(OperationError::Failed(
            PgAtomicError::CommitNotSubmitted(_)
        )))
    ));
}

#[tokio::test]
async fn an_ended_budget_never_reruns() {
    let cancelled = live();
    cancelled.cancel();
    let expired = OperationOwner::at(RootDeadline::at(tokio::time::Instant::now()));
    for context in [cancelled.context(), expired.context()] {
        let (outcome, calls) = drive(context, vec![not_submitted(Ok(8))]).await;
        assert_eq!(calls, 1, "no rerun after cancellation or expiry");
        assert!(matches!(
            outcome,
            PgRerunOutcome::Single(Err(OperationError::Failed(
                PgAtomicError::CommitNotSubmitted(_)
            )))
        ));
    }
}

#[tokio::test]
async fn outcomes_redact_formatting() {
    let owner = live();
    let (outcome, _) = drive(owner.context(), vec![not_submitted(Ok(9)), Ok(10)]).await;
    assert_eq!(format!("{outcome:?}"), "PgRerunOutcome::Rerun");
    assert!(outcome.first_attempt().is_some());
    assert!(matches!(outcome.into_result(), Ok(10)));
    let (outcome, _) = drive(owner.context(), vec![Ok(11)]).await;
    assert_eq!(format!("{outcome:?}"), "PgRerunOutcome::Single");
    assert!(matches!(outcome.into_result(), Ok(11)));
    let authorization = PgRerunAuthorization::transaction_scoped_body();
    assert!(!format!("{authorization:?}").is_empty());
}
