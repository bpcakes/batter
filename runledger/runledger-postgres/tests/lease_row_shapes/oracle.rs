//! The single oracle applied to every cell.

use runledger_core::jobs::JobStatus;
use sqlx::types::Uuid;

use super::cells::{EntryPoint, Ineligibility, RowScope, RowSpec, row_scope};
use super::invoke::{
    CallOutcome, ClaimCall, ClaimRejection, DeferredRow, Invocation, ReapReceipt, ReapSummary,
};
use super::observe::{ObservedError, ReadBack, RowDelta, Snapshot};
use super::seed::CellRows;
use super::transitions;

pub const LEASE_DECODE_CODE: &str = "job.invalid_persisted_lease_state";

/// How the entry point reported the odd row, by reporting channel.
#[derive(Clone, Debug)]
pub enum OddReport {
    ClaimWarning { decode: String },
    Deferred(DeferredRow),
    Reaped(ReapReceipt),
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
    /// A row-specific reaper diagnostic matches a seeded fault. Only the retry
    /// schedule and update time may change. Lease and attempt faults require
    /// their typed cause, while an unknown stage has its own error code.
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Clause {
    CallPanicked,
    BatchCallFailed(String),
    BatchLimitExceeded,
    UnexpectedBatchRow,
    InconsistentBatchReport,
    WrongHeartbeatTransition,
    CompanionBlockedByBatchError,
    CompanionStarved,
    InvalidCompanionInput,
    UnreportedCompanionWrite,
    UnreportedBatchWrite,
    CompanionTransitionMissing,
    MutatedIntoUndecodable,
    MutatedOutOfScope,
    MutatedNotEligible,
    ClaimedMalformed,
    MalformedClaimConsumedSlot,
    WrongClaimTransition,
    WrongReleaseTransition,
    WrongReapTransition,
    InvalidDeferralDeadline,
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
    WrongSeedRead,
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
    pub before: &'a Snapshot,
    pub after: &'a Snapshot,
    pub delta: &'a RowDelta,
    pub post: &'a ReadBack,
}

impl Evidence<'_> {
    pub fn scope(&self) -> RowScope {
        match self.rows {
            CellRows::Single {
                caller:
                    super::seed::Caller::PreviousRun
                    | super::seed::Caller::PreviousAttempt
                    | super::seed::Caller::PreviousClaim,
                ..
            } => RowScope::NotEligible(Ineligibility::PriorIdentity),
            _ => row_scope(self.entry, self.spec),
        }
    }
}

fn claim_reports(
    calls: &[ClaimCall],
    key: super::invoke::AttemptKey,
    spec: &RowSpec,
) -> Vec<OddReport> {
    let expected = ClaimRejection::expected(spec);
    calls
        .iter()
        .flat_map(|call| &call.warnings)
        .filter_map(|event| {
            let reason = expected
                .iter()
                .find(|reason| event.matches_rejection(key, std::slice::from_ref(reason)))?;
            Some(OddReport::ClaimWarning {
                decode: format!("{reason:?}"),
            })
        })
        .collect()
}

pub fn reaper_reports(calls: &[CallOutcome<ReapSummary>], odd: Uuid) -> Vec<OddReport> {
    let mut reports = Vec::new();
    for call in calls {
        if let CallOutcome::Returned(summary) = call {
            reports.extend(
                summary
                    .deferred
                    .iter()
                    .filter(|row| row.job_id == odd)
                    .cloned()
                    .map(OddReport::Deferred),
            );
            reports.extend(
                summary
                    .reaped
                    .iter()
                    .filter(|r| r.id == odd)
                    .cloned()
                    .map(OddReport::Reaped),
            );
        }
    }
    reports
}

fn reporting(evidence: &Evidence<'_>) -> Reporting {
    let odd = evidence.rows.odd();
    let invocation = evidence.invocation;
    let reports = match invocation {
        Invocation::Claim(calls) => claim_reports(
            calls,
            super::invoke::AttemptKey::new(odd, evidence.spec),
            evidence.spec,
        ),
        Invocation::Reaper { calls, .. } => reaper_reports(calls, odd),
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
        Invocation::Claim(_) | Invocation::Reaper { .. } => SingleResult::Batch,
        Invocation::Single(CallOutcome::Returned(())) => SingleResult::Succeeded,
        Invocation::Single(CallOutcome::Failed(_)) => SingleResult::Failed,
        Invocation::Single(CallOutcome::Panicked(_)) => SingleResult::Panicked,
    }
}

fn changed_clause(evidence: &Evidence<'_>) -> Result<PassClause, Clause> {
    match evidence.post {
        ReadBack::Panicked(_) => Err(Clause::ReadPathPanicked),
        ReadBack::Decodes {
            status: JobStatus::Leased,
            attempt,
            max_attempts,
            ..
        } if attempt > max_attempts => Err(Clause::LeasedAttemptAboveMax),
        ReadBack::Decodes { .. } => Ok(PassClause::MovedAndDecodes),
        ReadBack::Inconsistent | ReadBack::Rejected(_) | ReadBack::Missing => {
            Err(Clause::MutatedIntoUndecodable)
        }
    }
}

fn unchanged_clause(evidence: &Evidence<'_>, reporting: &Reporting) -> Result<PassClause, Clause> {
    match (
        single_result(evidence.invocation),
        evidence.scope(),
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

fn check_single_rejection(evidence: &Evidence<'_>, clauses: &mut Vec<Clause>) {
    let Invocation::Single(result) = evidence.invocation else {
        return;
    };
    let spec = evidence.spec;
    let required = match evidence.entry {
        EntryPoint::ReleaseUnstarted => spec.settlement_faults(),
        EntryPoint::Heartbeat => spec.record_faults(),
        _ => unreachable!("single call"),
    };
    if evidence.entry == EntryPoint::ReleaseUnstarted && !required.is_empty() {
        if !matches!((evidence.delta, result), (RowDelta::Unchanged, CallOutcome::Failed(error))
            if required.iter().any(|fault| fault.matches_error(error)))
        {
            clauses.push(Clause::WrongRejection);
        }
        return;
    }
    let CallOutcome::Failed(error) = result else {
        return;
    };
    let scope = evidence.scope();
    let ObservedError::Query(query) = error else {
        clauses.push(Clause::WrongRejection);
        return;
    };
    use runledger_postgres::{QueryErrorCategory as Category, QueryErrorKind as Kind};
    let expected = match query.code {
        LEASE_DECODE_CODE | "job.invalid_stage" => {
            required.iter().any(|fault| fault.matches_error(error))
        }
        "job.lease_owner_mismatch" => {
            let expected_scope = match scope {
                RowScope::NotEligible(
                    Ineligibility::OwnerMismatch | Ineligibility::NoLiveExpiry,
                ) => true,
                RowScope::OutOfScope | RowScope::NotEligible(Ineligibility::PriorIdentity) => {
                    evidence.entry == EntryPoint::Heartbeat
                }
                _ => false,
            };
            expected_scope && query.fixed(Category::Forbidden, Kind::JobLeaseOwnerMismatch)
        }
        "job.unstarted_claim_release_not_applicable"
            if evidence.entry == EntryPoint::ReleaseUnstarted =>
        {
            query.fixed(
                Category::Validation,
                Kind::JobUnstartedClaimReleaseNotApplicable,
            ) && matches!(
                scope,
                RowScope::OutOfScope
                    | RowScope::NotEligible(
                        Ineligibility::StartedOrDirectAttempt
                            | Ineligibility::PriorIdentity
                            | Ineligibility::NoLiveExpiry
                    )
            )
        }
        "job.attempt_budget_exceeded" | "job.attempt_budget_exhausted"
            if evidence.entry == EntryPoint::Heartbeat =>
        {
            scope == RowScope::NotEligible(Ineligibility::AttemptAboveBudget)
        }
        _ => {
            evidence.entry == EntryPoint::Heartbeat
                && spec.attempt == 0
                && query.rejected_zero_attempt_event()
        }
    };
    if !expected {
        clauses.push(Clause::WrongRejection);
    }
}

fn odd_clause(evidence: &Evidence<'_>, reporting: &Reporting) -> Result<PassClause, Clause> {
    if matches!(evidence.pre, ReadBack::Panicked(_))
        || matches!(evidence.post, ReadBack::Panicked(_))
    {
        return Err(Clause::ReadPathPanicked);
    }
    if *evidence.delta == RowDelta::Vanished {
        return Err(Clause::RowVanished);
    }
    if matches!(evidence.delta, RowDelta::Changed(_)) {
        match evidence.scope() {
            RowScope::OutOfScope => return Err(Clause::MutatedOutOfScope),
            RowScope::NotEligible(Ineligibility::AttemptAboveBudget) if matches!(evidence.post, ReadBack::Decodes {status: JobStatus::Leased, attempt, max_attempts,..} if attempt > max_attempts) =>
            {
                return Err(Clause::LeasedAttemptAboveMax);
            }
            RowScope::NotEligible(_) => return Err(Clause::MutatedNotEligible),
            RowScope::Candidate => {}
        }
    }
    match (evidence.invocation, reporting) {
        (Invocation::Claim(calls), _) if !ClaimRejection::expected(evidence.spec).is_empty() => {
            if evidence.spec.attempt >= evidence.spec.max_attempts
                && matches!(evidence.post, ReadBack::Decodes {status: JobStatus::Leased, attempt, max_attempts, ..} if attempt > max_attempts)
            {
                return Err(Clause::LeasedAttemptAboveMax);
            }
            transitions::rejected_claim(evidence, calls)
        }
        (Invocation::Reaper { retry_delay_ms, .. }, Reporting::Reported(reports)) => {
            transitions::reaper(evidence, reports, *retry_delay_ms)
        }
        (Invocation::Reaper { .. }, Reporting::Unreported)
            if matches!(evidence.delta, RowDelta::Changed(_)) =>
        {
            Err(Clause::WrongReapTransition)
        }
        _ if *evidence.delta == RowDelta::Unchanged => unchanged_clause(evidence, reporting),
        _ => changed_clause(evidence),
    }
}

pub fn evaluate(evidence: &Evidence<'_>, companion: Option<&Evidence<'_>>) -> (Verdict, Reporting) {
    let reporting = reporting(evidence);
    let mut clauses = super::batch::call_clauses(evidence, companion);
    if let Invocation::Claim(calls) = evidence.invocation
        && !transitions::claim_matches_return(evidence, calls)
    {
        clauses.push(Clause::WrongClaimTransition);
    }
    let expected_post = match (evidence.entry, evidence.delta) {
        (_, RowDelta::Unchanged) => Some(*evidence.spec),
        (EntryPoint::Heartbeat, RowDelta::Changed(_)) => Some(RowSpec {
            last_heartbeat_at: super::domain::TimestampClass::Renewed,
            lease_expires_at: super::domain::TimestampClass::Future,
            ..*evidence.spec
        }),
        _ => None,
    };
    if !evidence.spec.expects_read(evidence.pre)
        || expected_post.is_some_and(|shape| !shape.expects_read(evidence.post))
        || matches!(evidence.post, ReadBack::Inconsistent)
    {
        clauses.push(Clause::WrongSeedRead);
    }
    if matches!(
        evidence.invocation,
        Invocation::Single(CallOutcome::Failed(_))
    ) && *evidence.delta != RowDelta::Unchanged
    {
        clauses.push(Clause::MutatedThenErr);
    }
    if matches!(evidence.delta, RowDelta::Changed(_)) {
        match evidence.entry {
            EntryPoint::Heartbeat if !transitions::renewal_writes(evidence) => {
                clauses.push(Clause::WrongHeartbeatTransition)
            }
            EntryPoint::ReleaseUnstarted if !transitions::worker_release(evidence) => {
                clauses.push(Clause::WrongReleaseTransition)
            }
            _ => {}
        }
    }
    check_single_rejection(evidence, &mut clauses);
    let odd = odd_clause(evidence, &reporting);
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
