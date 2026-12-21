//! `?` alone must not silence a stale PostgreSQL attempt claim.
#![deny(unfulfilled_lint_expectations)]

use runlimit_postgres::attempts::PgAttemptClaimResult;
use std::convert::Infallible;

#[test]
fn pg_attempt_claim_question_mark_alone_warns() {
    #[expect(unused_must_use, reason = "losing the attribute breaks this build")]
    fn ignored(outcome: Result<PgAttemptClaimResult, Infallible>) -> Result<(), Infallible> {
        outcome?;
        Ok(())
    }
    let _: fn(Result<PgAttemptClaimResult, Infallible>) -> Result<(), Infallible> = ignored;
}
