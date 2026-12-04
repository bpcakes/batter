//! Check every batch receipt before combining calls into a cell.
use std::collections::HashSet;

use runledger_core::jobs::JobStatus;
use sqlx::types::Uuid;

use super::cells::{BatchLimit, EntryPoint};
use super::invoke::{CallOutcome, ClaimRejection, Invocation};
use super::observe::{ReadBack, RowDelta};
use super::oracle::{Clause, Evidence, OddReport, PassClause};
use super::seed::CellRows;
use super::transitions;

fn record(clauses: &mut Vec<Clause>, clause: Clause) {
    if !clauses.contains(&clause) {
        clauses.push(clause);
    }
}

struct Batch {
    odd: Uuid,
    healthy: Uuid,
    seen: HashSet<Uuid>,
    clauses: Vec<Clause>,
}

impl Batch {
    fn check_call<T>(
        &mut self,
        outcome: &CallOutcome<T>,
        limit: BatchLimit,
        ids: impl FnOnce(&T) -> Vec<Uuid>,
    ) {
        match outcome {
            CallOutcome::Failed(error) => record(
                &mut self.clauses,
                Clause::BatchCallFailed(error.batch_error_key()),
            ),
            CallOutcome::Panicked(_) => record(&mut self.clauses, Clause::CallPanicked),
            CallOutcome::Returned(value) => {
                let ids = ids(value);
                if i64::try_from(ids.len()).expect("batch length fits i64") > limit.value() {
                    record(&mut self.clauses, Clause::BatchLimitExceeded);
                }
                for id in ids {
                    if (id != self.odd && id != self.healthy) || !self.seen.insert(id) {
                        record(&mut self.clauses, Clause::UnexpectedBatchRow);
                    }
                }
            }
        }
    }
}

fn healthy_input(evidence: &Evidence<'_>) -> bool {
    let ReadBack::Decodes {
        status,
        run_number: 1,
        attempt,
        max_attempts: 3,
        stage: runledger_core::jobs::JobStage::Queued,
        owner,
    } = evidence.pre
    else {
        return false;
    };
    let expected = match evidence.entry {
        EntryPoint::Claim(..) => (JobStatus::Pending, 0, None),
        EntryPoint::Reaper(_) => (JobStatus::Leased, 1, Some(super::domain::HEALTHY_OWNER)),
        _ => unreachable!("batch companion"),
    };
    (*status, *attempt, owner.as_deref()) == expected
}

pub fn call_clauses(evidence: &Evidence<'_>, companion: Option<&Evidence<'_>>) -> Vec<Clause> {
    let CellRows::Batch { odd, healthy } = evidence.rows else {
        return match evidence.invocation {
            Invocation::Single(CallOutcome::Panicked(_)) => vec![Clause::CallPanicked],
            Invocation::Single(_) => vec![],
            _ => unreachable!("single-row entry"),
        };
    };
    let mut batch = Batch {
        odd,
        healthy,
        seen: HashSet::new(),
        clauses: vec![],
    };
    if companion.is_some_and(|e| !healthy_input(e)) {
        record(&mut batch.clauses, Clause::InvalidCompanionInput);
    }
    let mut progressed = false;
    match (evidence.entry, evidence.invocation) {
        (EntryPoint::Claim(_, limit), Invocation::Claim(calls)) => {
            for call in calls {
                batch.check_call(&call.outcome, limit, |receipts| {
                    receipts.iter().map(|r| r.id).collect()
                });
                if let CallOutcome::Returned(receipts) = &call.outcome {
                    progressed |= receipts.iter().any(|r| r.id == healthy);
                }
            }
        }
        (
            EntryPoint::Reaper(limit),
            Invocation::Reaper {
                calls,
                retry_delay_ms,
            },
        ) => {
            for call in calls {
                batch.check_call(call, limit, |r| {
                    r.reaped
                        .iter()
                        .map(|receipt| receipt.id)
                        .chain(r.deferred.iter().map(|d| d.job_id))
                        .collect()
                });
                if let CallOutcome::Returned(r) = call {
                    let processed = usize::try_from(r.processed).ok();
                    if !r.consistent() {
                        record(&mut batch.clauses, Clause::InconsistentBatchReport);
                    }
                    if !processed
                        .and_then(|n| n.checked_add(r.deferred_count))
                        .is_some_and(|slots| i64::try_from(slots).is_ok_and(|n| n <= limit.value()))
                    {
                        record(&mut batch.clauses, Clause::BatchLimitExceeded);
                    }

                    for receipt in r.reaped.iter().filter(|receipt| receipt.id == healthy) {
                        progressed = true;
                        let reports = [OddReport::Reaped(receipt.clone())];
                        if !companion.is_some_and(|e| {
                            transitions::reaper(e, &reports, *retry_delay_ms)
                                == Ok(PassClause::MovedAndDecodes)
                        }) {
                            record(&mut batch.clauses, Clause::CompanionTransitionMissing);
                        }
                    }
                }
            }
        }
        _ => unreachable!("batch entry and invocation must match"),
    }
    if progressed {
        if let Invocation::Claim(calls) = evidence.invocation
            && !companion.is_some_and(|e| {
                matches!(e.delta, RowDelta::Changed(_))
                    && transitions::claim_matches_return(e, calls)
            })
        {
            record(&mut batch.clauses, Clause::CompanionTransitionMissing);
        }
    } else {
        if companion.is_some_and(|e| {
            *e.delta != RowDelta::Unchanged || !matches!(e.post, ReadBack::Decodes { .. })
        }) {
            record(&mut batch.clauses, Clause::UnreportedCompanionWrite);
        }
        let clause = if batch
            .clauses
            .iter()
            .any(|clause| matches!(clause, Clause::BatchCallFailed(_)))
        {
            Clause::CompanionBlockedByBatchError
        } else {
            Clause::CompanionStarved
        };
        record(&mut batch.clauses, clause);
    }
    batch.clauses
}

/// Each claim warning belongs to a skipped input of this call. Claims cannot
/// write a row in a way that keeps it a pending candidate for the next pass.
pub fn check_pass_warnings(e: &Evidence<'_>, clauses: &mut Vec<Clause>) {
    let Invocation::Claim(calls) = e.invocation else {
        return;
    };
    let expected = ClaimRejection::expected(e.spec);
    let odd = e.rows.odd();
    let key = super::invoke::AttemptKey::new(odd, e.spec);
    let pending = matches!(e.before, super::observe::Snapshot::Present {queue,..}
        if queue["status"] == "PENDING" && queue["run_number"] == key.run_number && queue["attempt"] == key.attempt);
    for call in calls {
        let returned =
            matches!(&call.outcome, CallOutcome::Returned(rows) if rows.iter().any(|r|r.id == odd));
        if !call.warnings.is_empty()
            && (!pending
                || returned
                || transitions::claim_warning(key, &expected, &call.warnings).is_err())
        {
            record(clauses, Clause::WrongRejection);
        }
    }
}

/// A pass may touch only reported jobs, with the transition and deadline it owes.
pub fn check_pass_row(e: &Evidence<'_>, clauses: &mut Vec<Clause>) {
    if matches!(e.pre, ReadBack::Panicked(_)) || matches!(e.post, ReadBack::Panicked(_)) {
        record(clauses, Clause::ReadPathPanicked);
    }
    if matches!(e.delta, RowDelta::Vanished | RowDelta::Appeared) {
        record(clauses, Clause::RowVanished);
    }
    if matches!(e.pre, ReadBack::Inconsistent | ReadBack::Missing)
        || matches!(e.post, ReadBack::Inconsistent | ReadBack::Missing)
    {
        record(clauses, Clause::WrongSeedRead);
    }
    let odd = e.rows.odd();
    let reported = match e.invocation {
        Invocation::Claim(calls) => {
            let returned = calls.iter().any(|call| match &call.outcome {
                CallOutcome::Returned(rows) => rows.iter().any(|r| r.id == odd),
                CallOutcome::Failed(_) | CallOutcome::Panicked(_) => false,
            });
            if returned && !transitions::claim_matches_return(e, calls) {
                record(clauses, Clause::WrongClaimTransition);
            }
            returned
        }
        Invocation::Reaper {
            calls,
            retry_delay_ms,
        } => {
            let reports = super::oracle::reaper_reports(calls, odd);
            if !reports.is_empty()
                && let Err(clause) = transitions::reaper(e, &reports, *retry_delay_ms)
            {
                record(clauses, clause);
            }
            !reports.is_empty()
        }
        Invocation::Single(_) => unreachable!("batch observation"),
    };
    if !reported && *e.delta != RowDelta::Unchanged {
        record(clauses, Clause::UnreportedBatchWrite);
    }
    if *e.delta == RowDelta::Unchanged
        && match (e.pre, e.post) {
            (ReadBack::Rejected(_), ReadBack::Rejected(_)) => {
                !e.spec.expects_read(e.pre) || !e.spec.expects_read(e.post)
            }
            (ReadBack::Rejected(_), _) | (_, ReadBack::Rejected(_)) => true,
            _ => false,
        }
    {
        record(clauses, Clause::WrongSeedRead);
    }
}
