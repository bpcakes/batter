//! `?` alone must not silence a denial.
#![deny(unfulfilled_lint_expectations)]

use runlimit_core::{
    BatchDecision, Decision,
    attempts::{AttemptAdmission, AttemptCompletionResult, StagedAttemptCompletion},
};
use std::convert::Infallible;

macro_rules! question_mark_alone_warns {
    ($($name:ident: $outcome:ty),+ $(,)?) => {$(
        #[test]
        fn $name() {
            #[expect(unused_must_use, reason = "losing the attribute breaks this build")]
            fn ignored(outcome: Result<$outcome, Infallible>) -> Result<(), Infallible> {
                outcome?;
                Ok(())
            }
            let _: fn(Result<$outcome, Infallible>) -> Result<(), Infallible> = ignored;
        }
    )+};
}

question_mark_alone_warns! {
    decision: Decision,
    batch_decision: BatchDecision,
    attempt_admission: AttemptAdmission<()>,
    attempt_completion: AttemptCompletionResult,
    staged_attempt_completion: StagedAttemptCompletion,
}

#[test]
fn discarded_decision_accessors_warn() {
    #[expect(unused_must_use, reason = "losing the attribute breaks this build")]
    fn ignored_decision_permits(outcome: Result<Decision, Infallible>) -> Result<(), Infallible> {
        outcome?.permits_request();
        Ok(())
    }
    #[expect(unused_must_use, reason = "losing the attribute breaks this build")]
    fn ignored_decision_view(outcome: Result<Decision, Infallible>) -> Result<(), Infallible> {
        outcome?.view();
        Ok(())
    }
    #[expect(unused_must_use, reason = "losing the attribute breaks this build")]
    fn ignored_batch_permits(outcome: Result<BatchDecision, Infallible>) -> Result<(), Infallible> {
        outcome?.permits_request();
        Ok(())
    }
    #[expect(unused_must_use, reason = "losing the attribute breaks this build")]
    fn ignored_batch_view(outcome: Result<BatchDecision, Infallible>) -> Result<(), Infallible> {
        outcome?.view();
        Ok(())
    }
    let _: fn(Result<Decision, Infallible>) -> Result<(), Infallible> = ignored_decision_permits;
    let _: fn(Result<Decision, Infallible>) -> Result<(), Infallible> = ignored_decision_view;
    let _: fn(Result<BatchDecision, Infallible>) -> Result<(), Infallible> = ignored_batch_permits;
    let _: fn(Result<BatchDecision, Infallible>) -> Result<(), Infallible> = ignored_batch_view;
}
