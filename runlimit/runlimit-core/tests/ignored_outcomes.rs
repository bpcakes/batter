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
