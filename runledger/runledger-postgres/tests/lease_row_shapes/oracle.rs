//! The single oracle applied to every cell.

use runledger_core::jobs::JobStatus;
use runledger_postgres::JobLeaseDecodeError;
use sqlx::types::Uuid;

use super::cells::{EntryPoint, Ineligibility, RowScope, RowSpec, row_scope};
use super::domain::{AttemptRowClass, LegacyEventClass};
use super::invoke::{
    CallOutcome, ClaimCall, DeferralCause, Invocation, ReapSummary, ReapedDisposition,
};
use super::observe::{ObservedError, ReadBack, RowDelta};
use super::seed::CellRows;

const LEASE_DECODE_CODE: &str = "job.invalid_persisted_lease_state";

/// How the entry point reported the odd row, by reporting channel.
#[derive(Clone, Debug)]
pub enum OddReport {
    ClaimWarning { decode: String },
    Deferred { code: String, cause: DeferralCause },
    Reaped(ReapedDisposition),
    TypedErr(ObservedError),
}

#[derive(Clone, Debug)]
pub enum Reporting {
    Reported(Vec<OddReport>),
    Unreported,
}

/// Whether a single-row call succeeded; batch calls have no such result.
#[derive(Clone, Copy, Debug)]
enum SingleResult {
    Batch,
    Succeeded,
    Failed,
    Panicked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PassClause {
    /// A base row completed the successful transition for its own entry point.
    ControlTransition,
    /// (a) moved to a new state that decodes through the library read path.
    MovedAndDecodes,
    /// (b) byte-for-byte unchanged and reported.
    UnchangedAndReported,
    /// Reaper only. Reported in `deferred_row_errors` with
    /// `lease_decode_error: Some(_)`, and only `next_run_at` and `updated_at`
    /// changed. Evidence: `runledger/runledger-postgres/AGENTS.md`, "Per-row
    /// decode and processing failures in the reaper are isolated and deferred
    /// via `job_queue.next_run_at` (never extending `lease_expires_at`, so
    /// expired worker identities remain fenced) onto
    /// `ReapExpiredLeaseDeferredError::lease_decode_error`". Any other change,
    /// or a deferral without a typed decode error, stays a violation.
    ReportedDeferral,
    /// The odd row decodes, has the handled status, is outside the documented
    /// eligibility predicate (see [`Ineligibility`] for the cited SQL), and is
    /// byte-for-byte unchanged. A row that does not decode never takes this.
    NotEligible(Ineligibility),
    /// The entry point does not act on the odd row's status (claim: `PENDING`
    /// only, `claim_ids.sql` `jq.status = 'PENDING'`; reaper: `LEASED` only,
    /// `reaper.rs` `jq.status = 'LEASED'`; release and heartbeat: they decode or
    /// match a `LEASED` lease) and the row is byte-for-byte unchanged. A
    /// mutation of such a row is [`Clause::MutatedOutOfScope`], and a
    /// single-row `Ok()` without change stays [`Clause::OkWithoutChange`].
    OutOfScope,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Clause {
    CallPanicked,
    CompanionBlockedByBatchError,
    CompanionStarved,
    MutatedIntoUndecodable,
    MutatedOutOfScope,
    MutatedNotEligible,
    ForbiddenDeferralWrite,
    WrongRejection,
    WrongControlTransition,
    LeasedAttemptAboveMax,
    MutatedThenErr,
    OkWithoutChange,
    SilentlySkippedMalformed,
    SilentlySkippedWellFormed,
    RowVanished,
    ReadPathPanicked,
    DeferredWithoutTypedDecode,
}

#[derive(Clone, Debug)]
pub enum Verdict {
    Pass(PassClause),
    Violation(Vec<Clause>),
}

pub struct Evidence<'a> {
    pub entry: EntryPoint,
    pub spec: &'a RowSpec,
    pub rows: CellRows,
    pub invocation: &'a Invocation,
    pub pre: &'a ReadBack,
    pub delta: &'a RowDelta,
    pub post: &'a ReadBack,
}

fn claim_reports(calls: &[ClaimCall], odd: Uuid) -> Vec<OddReport> {
    calls
        .iter()
        .flat_map(|call| call.warnings.iter())
        .filter_map(|event| event.claim_skip_for(odd))
        .map(|decode| OddReport::ClaimWarning { decode })
        .collect()
}

fn reaper_reports(calls: &[CallOutcome<ReapSummary>], odd: Uuid) -> Vec<OddReport> {
    let mut reports = Vec::new();
    for call in calls {
        if let CallOutcome::Returned(summary) = call {
            reports.extend(
                summary
                    .deferred
                    .iter()
                    .filter(|row| row.job_id == odd)
                    .map(|row| OddReport::Deferred {
                        code: row.code.clone(),
                        cause: row.cause,
                    }),
            );
            reports.extend(
                summary
                    .reaped
                    .iter()
                    .filter(|(id, _)| *id == odd)
                    .map(|(_, disposition)| OddReport::Reaped(disposition.clone())),
            );
        }
    }
    reports
}

fn reporting(invocation: &Invocation, odd: Uuid) -> Reporting {
    let reports = match invocation {
        Invocation::Claim(calls) => claim_reports(calls, odd),
        Invocation::Reaper(calls) => reaper_reports(calls, odd),
        Invocation::Single(CallOutcome::Failed(error)) => {
            vec![OddReport::TypedErr(error.clone())]
        }
        Invocation::Single(CallOutcome::Returned(()) | CallOutcome::Panicked(_)) => Vec::new(),
    };
    if reports.is_empty() {
        Reporting::Unreported
    } else {
        Reporting::Reported(reports)
    }
}

const fn single_result(invocation: &Invocation) -> SingleResult {
    match invocation {
        Invocation::Claim(_) | Invocation::Reaper(_) => SingleResult::Batch,
        Invocation::Single(CallOutcome::Returned(())) => SingleResult::Succeeded,
        Invocation::Single(CallOutcome::Failed(_)) => SingleResult::Failed,
        Invocation::Single(CallOutcome::Panicked(_)) => SingleResult::Panicked,
    }
}

/// Progress of the batch's healthy companion across the call budget.
#[derive(Clone, Copy, Debug)]
enum CompanionProgress {
    NotApplicable,
    Progressed,
    BlockedByError,
    Starved,
}

/// Whether any call of the cell panicked.
#[derive(Clone, Copy, Debug)]
enum CallCompletion {
    Completed,
    Panicked,
}

fn batch_progress<T>(
    outcomes: impl Iterator<Item = (T, CallOutcomeKind)>,
    progressed: impl Fn(&T) -> bool,
) -> CompanionProgress {
    let mut progress = CompanionProgress::Starved;
    for (value, kind) in outcomes {
        progress = match (kind, progress) {
            (_, CompanionProgress::Progressed) => CompanionProgress::Progressed,
            (CallOutcomeKind::Returned, _) if progressed(&value) => CompanionProgress::Progressed,
            (CallOutcomeKind::Failed, _) => CompanionProgress::BlockedByError,
            (CallOutcomeKind::Returned | CallOutcomeKind::Panicked, current) => current,
        };
    }
    progress
}

#[derive(Clone, Copy, Debug)]
enum CallOutcomeKind {
    Returned,
    Failed,
    Panicked,
}

const fn kind<T>(outcome: &CallOutcome<T>) -> CallOutcomeKind {
    match outcome {
        CallOutcome::Returned(_) => CallOutcomeKind::Returned,
        CallOutcome::Failed(_) => CallOutcomeKind::Failed,
        CallOutcome::Panicked(_) => CallOutcomeKind::Panicked,
    }
}

fn companion_progress(invocation: &Invocation, rows: CellRows) -> CompanionProgress {
    match (invocation, rows) {
        (Invocation::Claim(calls), CellRows::Batch { healthy, .. }) => batch_progress(
            calls
                .iter()
                .map(|call| (&call.outcome, kind(&call.outcome))),
            |outcome| matches!(outcome, CallOutcome::Returned(ids) if ids.contains(&healthy)),
        ),
        (Invocation::Reaper(calls), CellRows::Batch { healthy, .. }) => {
            batch_progress(calls.iter().map(|call| (call, kind(call))), |call| {
                matches!(call, CallOutcome::Returned(summary)
                    if summary.reaped.iter().any(|(id, _)| *id == healthy))
            })
        }
        (Invocation::Single(_), CellRows::Single { .. }) => CompanionProgress::NotApplicable,
        (_, _) => panic!("invocation does not match cell rows"),
    }
}

fn call_completion(invocation: &Invocation) -> CallCompletion {
    let panicked = match invocation {
        Invocation::Claim(calls) => calls
            .iter()
            .any(|call| matches!(call.outcome, CallOutcome::Panicked(_))),
        Invocation::Reaper(calls) => calls
            .iter()
            .any(|call| matches!(call, CallOutcome::Panicked(_))),
        Invocation::Single(outcome) => matches!(outcome, CallOutcome::Panicked(_)),
    };
    if panicked {
        CallCompletion::Panicked
    } else {
        CallCompletion::Completed
    }
}

fn call_clauses(invocation: &Invocation, rows: CellRows) -> Vec<Clause> {
    let mut clauses = Vec::new();
    match call_completion(invocation) {
        CallCompletion::Panicked => clauses.push(Clause::CallPanicked),
        CallCompletion::Completed => {}
    }
    match companion_progress(invocation, rows) {
        CompanionProgress::BlockedByError => clauses.push(Clause::CompanionBlockedByBatchError),
        CompanionProgress::Starved => clauses.push(Clause::CompanionStarved),
        CompanionProgress::Progressed | CompanionProgress::NotApplicable => {}
    }
    clauses
}

fn changed_clause(evidence: &Evidence<'_>, reporting: &Reporting) -> Result<PassClause, Clause> {
    match single_result(evidence.invocation) {
        SingleResult::Failed => return Err(Clause::MutatedThenErr),
        SingleResult::Batch | SingleResult::Succeeded | SingleResult::Panicked => {}
    }
    match row_scope(evidence.entry, evidence.spec) {
        RowScope::OutOfScope => return Err(Clause::MutatedOutOfScope),
        RowScope::NotEligible(_) => return Err(Clause::MutatedNotEligible),
        RowScope::Candidate => {}
    }
    if matches!(reporting, Reporting::Reported(reports)
        if reports.iter().any(|r| matches!(r, OddReport::Deferred { .. })))
    {
        return if evidence.delta.only_deferral_columns() {
            Ok(PassClause::ReportedDeferral)
        } else {
            Err(Clause::ForbiddenDeferralWrite)
        };
    }
    match evidence.post {
        ReadBack::Panicked(_) => Err(Clause::ReadPathPanicked),
        ReadBack::Decodes {
            status: JobStatus::Leased,
            attempt,
            max_attempts,
        } if attempt > max_attempts => Err(Clause::LeasedAttemptAboveMax),
        ReadBack::Decodes { .. } => Ok(PassClause::MovedAndDecodes),
        ReadBack::Rejected(_) | ReadBack::Missing => Err(Clause::MutatedIntoUndecodable),
    }
}

fn unchanged_clause(evidence: &Evidence<'_>, reporting: &Reporting) -> Result<PassClause, Clause> {
    match (
        single_result(evidence.invocation),
        row_scope(evidence.entry, evidence.spec),
        reporting,
        evidence.pre,
    ) {
        (SingleResult::Succeeded, _, _, _) => Err(Clause::OkWithoutChange),
        (_, RowScope::OutOfScope, _, _) => Ok(PassClause::OutOfScope),
        (_, _, Reporting::Reported(_), _) => Ok(PassClause::UnchangedAndReported),
        (_, RowScope::NotEligible(reason), Reporting::Unreported, ReadBack::Decodes { .. }) => {
            Ok(PassClause::NotEligible(reason))
        }
        (_, _, Reporting::Unreported, ReadBack::Decodes { .. }) => {
            Err(Clause::SilentlySkippedWellFormed)
        }
        (_, _, Reporting::Unreported, _) => Err(Clause::SilentlySkippedMalformed),
    }
}

// Release first decodes the queue row, then classifies its current attempt.
fn required_release_decode(evidence: &Evidence<'_>) -> Option<JobLeaseDecodeError> {
    if evidence.entry != EntryPoint::ReleaseUnstarted {
        return None;
    }
    match evidence.pre {
        ReadBack::Rejected(error) => error.decode,
        ReadBack::Decodes {
            status: JobStatus::Leased,
            ..
        } => match (evidence.spec.attempt_row.class, evidence.spec.legacy_event) {
            (AttemptRowClass::Absent, _) => Some(JobLeaseDecodeError::MissingAttemptRow),
            (AttemptRowClass::PrestartUnstarted, LegacyEventClass::Present) => {
                Some(JobLeaseDecodeError::PrestartAttemptHasLegacyStartEvent)
            }
            _ => None,
        },
        _ => None,
    }
}

fn check_reports(evidence: &Evidence<'_>, reporting: &Reporting, clauses: &mut Vec<Clause>) {
    if matches!(reporting, Reporting::Reported(reports) if reports.iter().any(|r| {
        matches!(r, OddReport::Deferred { code, cause }
            if code != LEASE_DECODE_CODE || matches!(cause, DeferralCause::Other))
    })) {
        clauses.push(Clause::DeferredWithoutTypedDecode);
    }
    if let Some(required) = required_release_decode(evidence) {
        if !matches!((evidence.delta, evidence.invocation),
            (RowDelta::Unchanged, Invocation::Single(CallOutcome::Failed(error)))
                if error.code == LEASE_DECODE_CODE && error.decode == Some(required))
        {
            clauses.push(Clause::WrongRejection);
        }
    } else if let Invocation::Single(CallOutcome::Failed(error)) = evidence.invocation {
        // These are the row-specific refusals in this domain. Transaction and
        // connection failures say nothing about the row under examination.
        let expected = match evidence.entry {
            EntryPoint::ReleaseUnstarted => matches!(
                error.code.as_str(),
                "job.lease_owner_mismatch" | "job.unstarted_claim_release_not_applicable"
            ),
            EntryPoint::Heartbeat => {
                (error.code == LEASE_DECODE_CODE && error.decode.is_some())
                    || matches!(
                        error.code.as_str(),
                        "job.lease_owner_mismatch" | "db.business_rule_violation"
                    )
            }
            EntryPoint::Claim(..) | EntryPoint::Reaper(_) => unreachable!("single-row call"),
        };
        if !expected {
            clauses.push(Clause::WrongRejection);
        }
    }
}

pub fn evaluate(evidence: &Evidence<'_>) -> (Verdict, Reporting) {
    let reporting = reporting(evidence.invocation, evidence.rows.odd());
    let mut clauses = call_clauses(evidence.invocation, evidence.rows);
    check_reports(evidence, &reporting, &mut clauses);
    let odd = match (evidence.pre, evidence.post, evidence.delta) {
        (ReadBack::Panicked(_), _, _) | (_, ReadBack::Panicked(_), _) => {
            Err(Clause::ReadPathPanicked)
        }
        (_, _, RowDelta::Vanished) => Err(Clause::RowVanished),
        (_, _, RowDelta::Changed(_)) => changed_clause(evidence, &reporting),
        (_, _, RowDelta::Unchanged) => unchanged_clause(evidence, &reporting),
    };
    let verdict = match (odd, clauses.is_empty()) {
        (Ok(pass), true) => Verdict::Pass(pass),
        (Ok(_), false) => Verdict::Violation(clauses),
        (Err(clause), _) => {
            clauses.push(clause);
            Verdict::Violation(clauses)
        }
    };
    (verdict, reporting)
}
