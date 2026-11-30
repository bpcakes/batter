//! A positive control must complete the same successful transition checked on every probe.
use super::observe::ReadBack;
use super::oracle::{Clause, Evidence, PassClause, Verdict};

pub fn check(verdict: Verdict, evidence: &Evidence<'_>) -> Verdict {
    match verdict {
        Verdict::Pass(PassClause::MovedAndDecodes)
            if matches!(evidence.pre, ReadBack::Decodes { status, run_number, attempt, max_attempts, .. }
                if *run_number == evidence.spec.run_number && status.as_db_value() == evidence.spec.status.sql()
                    && *attempt == evidence.spec.attempt && *max_attempts == evidence.spec.max_attempts) =>
        {
            Verdict::Pass(PassClause::ControlTransition)
        }
        Verdict::Pass(_) => Verdict::Violation(vec![Clause::WrongControlTransition]),
        Verdict::Violation(_) => verdict,
    }
}
