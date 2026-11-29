//! Positive controls pair the entry point's return with its persisted transition.

use runledger_core::jobs::JobStatus;

use super::cells::{ClaimEntry, EntryPoint};
use super::domain::CALLER;
use super::invoke::{CallOutcome, Invocation, ReapedDisposition};
use super::observe::{ChangedPart, ReadBack, RowDelta, Snapshot};
use super::oracle::{Clause, Evidence, PassClause, Verdict};

pub fn check(verdict: Verdict, evidence: &Evidence<'_>, after: &Snapshot) -> Verdict {
    match verdict {
        Verdict::Pass(PassClause::MovedAndDecodes) if completed(evidence, after) => {
            Verdict::Pass(PassClause::ControlTransition)
        }
        Verdict::Pass(_) => Verdict::Violation(vec![Clause::WrongControlTransition]),
        Verdict::Violation(_) => verdict,
    }
}

fn completed(evidence: &Evidence<'_>, after: &Snapshot) -> bool {
    let Snapshot::Present {
        queue, attempts, ..
    } = after
    else {
        return false;
    };
    let ReadBack::Decodes {
        status,
        attempt,
        max_attempts,
    } = evidence.post
    else {
        return false;
    };
    if !matches!(evidence.pre, ReadBack::Decodes { status, attempt, max_attempts }
        if status.as_db_value() == evidence.spec.status.sql()
            && *attempt == evidence.spec.attempt && *max_attempts == evidence.spec.max_attempts)
        || *max_attempts != evidence.spec.max_attempts
    {
        return false;
    }

    let attempts: Vec<serde_json::Value> =
        serde_json::from_str(attempts).expect("control attempt snapshot is a JSON array");
    let odd = evidence.rows.odd();
    match (evidence.entry, evidence.invocation) {
        (EntryPoint::Claim(origin, _), Invocation::Claim(calls)) => {
            let expected_origin = match origin {
                ClaimEntry::Direct => "DIRECT",
                ClaimEntry::Prestart => "WORKER_PRESTART",
            };
            calls.iter().any(
                |call| matches!(&call.outcome, CallOutcome::Returned(ids) if ids.contains(&odd)),
            ) && *status == JobStatus::Leased
                && *attempt == evidence.spec.attempt + 1
                && queue["worker_id"] == CALLER
                && matches!(attempts.as_slice(), [row]
                    if row["claim_origin"] == expected_origin && row["attempt"] == *attempt)
        }
        (EntryPoint::Reaper(_), Invocation::Reaper(calls)) => {
            calls.iter().any(|call| {
                matches!(call, CallOutcome::Returned(summary)
                if summary.reaped.iter().any(|(id, disposition)| *id == odd
                    && matches!(disposition, ReapedDisposition::RetryScheduled)))
            }) && *status == JobStatus::Pending
                && *attempt == evidence.spec.attempt
                && changed(evidence.delta, "next_run_at")
        }
        (EntryPoint::ReleaseUnstarted, Invocation::Single(CallOutcome::Returned(()))) => {
            *status == JobStatus::Pending
                && *attempt == evidence.spec.attempt - 1
                && attempts.is_empty()
        }
        (EntryPoint::Heartbeat, Invocation::Single(CallOutcome::Returned(()))) => {
            *status == JobStatus::Leased
                && *attempt == evidence.spec.attempt
                && queue["worker_id"] == CALLER
                && changed(evidence.delta, "last_heartbeat_at")
                && changed(evidence.delta, "lease_expires_at")
        }
        _ => false,
    }
}

fn changed(delta: &RowDelta, column: &str) -> bool {
    matches!(delta, RowDelta::Changed(parts) if parts.iter().any(|part|
        matches!(part, ChangedPart::QueueColumn(name) if name == column)))
}
