//! Compact text and stable keys for one cell's calls, reports and clauses.

use sqlx::types::Uuid;

use super::invoke::{CallOutcome, ClaimCall, Invocation, ReapSummary};
use super::oracle::{Clause, OddReport, PassClause, Reporting};
use super::seed::CellRows;

fn role(id: Uuid, rows: CellRows) -> &'static str {
    match rows {
        CellRows::Batch { odd, .. } | CellRows::Single { odd, .. } if id == odd => "odd",
        CellRows::Batch { healthy, .. } if id == healthy => "healthy",
        CellRows::Batch { .. } | CellRows::Single { .. } => "other",
    }
}

fn describe_outcome<T>(outcome: &CallOutcome<T>, ok: impl FnOnce(&T) -> String) -> String {
    match outcome {
        CallOutcome::Returned(value) => ok(value),
        CallOutcome::Failed(error) => format!("Err({error})"),
        CallOutcome::Panicked(message) => format!("PANIC({message})"),
    }
}

fn describe_claim(call: &ClaimCall, rows: CellRows) -> String {
    describe_outcome(&call.outcome, |ids| {
        let ids: Vec<String> = ids
            .iter()
            .map(|receipt| {
                format!(
                    "{}(run={} attempt={} owner={:?})",
                    role(receipt.id, rows),
                    receipt.run_number,
                    receipt.attempt(),
                    receipt.owner()
                )
            })
            .collect();
        format!("Ok[{}]", ids.join(","))
    })
}

fn describe_reap(call: &CallOutcome<ReapSummary>, rows: CellRows) -> String {
    describe_outcome(call, |summary| {
        let reaped: Vec<String> = summary
            .reaped
            .iter()
            .map(|r| {
                format!(
                    "{}(run={} attempt={} owner={}):{:?}",
                    role(r.id, rows),
                    r.run,
                    r.attempt,
                    r.owner,
                    r.disposition
                )
            })
            .collect();
        let deferred: Vec<String> = summary
            .deferred
            .iter()
            .map(|row| {
                format!(
                    "{}:{}/{}",
                    role(row.job_id, rows),
                    row.code,
                    row.cause.describe()
                )
            })
            .collect();
        format!(
            "Ok reaped[{}] deferred[{}]",
            reaped.join(","),
            deferred.join(",")
        )
    })
}

pub fn describe_invocation(invocation: &Invocation, rows: CellRows) -> String {
    let calls: Vec<String> = match invocation {
        Invocation::Claim(calls) => calls
            .iter()
            .map(|call| describe_claim(call, rows))
            .collect(),
        Invocation::Reaper { calls, .. } => {
            calls.iter().map(|call| describe_reap(call, rows)).collect()
        }
        Invocation::Single(outcome) => vec![describe_outcome(outcome, |()| "Ok".to_owned())],
    };
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| format!("call{}: {call}", index + 1))
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn describe_reporting(reporting: &Reporting) -> String {
    match reporting {
        Reporting::Unreported => "unreported".to_owned(),
        Reporting::Reported(reports) => {
            let reports: Vec<String> = reports
                .iter()
                .map(|report| match report {
                    OddReport::ClaimWarning { decode } => format!("warning({decode})"),
                    OddReport::Deferred(row) => {
                        format!(
                            "deferred(run={}, attempt={}, {}/{})",
                            row.run,
                            row.attempt,
                            row.code,
                            row.cause.describe()
                        )
                    }
                    OddReport::Reaped(disposition) => format!("reaped({disposition:?})"),
                    OddReport::TypedErr(error) => format!("Err({error})"),
                })
                .collect();
            format!("reported[{}]", reports.join(","))
        }
    }
}

impl PassClause {
    pub fn describe(self) -> String {
        match self {
            Self::ControlTransition => "PASS expected control transition".to_owned(),
            Self::MovedAndDecodes => "PASS (a) moved and decodes".to_owned(),
            Self::UnchangedAndReported => "PASS (b) unchanged and reported".to_owned(),
            Self::ReportedDeferral => "PASS reported deferral".to_owned(),
            Self::NotEligible(reason) => format!("PASS not eligible ({reason:?})"),
            Self::OutOfScope => "PASS out of scope".to_owned(),
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::ControlTransition => "pass_control_transition",
            Self::MovedAndDecodes => "pass_a_moved_and_decodes",
            Self::UnchangedAndReported => "pass_b_unchanged_and_reported",
            Self::ReportedDeferral => "pass_reported_deferral",
            Self::NotEligible(_) => "pass_not_eligible",
            Self::OutOfScope => "pass_out_of_scope",
        }
    }
}

impl Clause {
    pub const fn describe(&self) -> &'static str {
        match self {
            Self::MutatedNotEligible => "row outside the eligibility predicate was mutated",
            Self::ForbiddenDeferralWrite => {
                "reaper deferral changed columns outside its permitted delta"
            }
            Self::WrongRejection => "expected row-specific rejection and cause",
            Self::WrongControlTransition => {
                "valid control did not complete its expected transition"
            }
            Self::ClaimedMalformed => "claim consumed or changed a rejected PENDING candidate",
            Self::MalformedClaimConsumedSlot => {
                "healthy job did not receive the first available claim slot"
            }
            Self::WrongReleaseTransition => {
                "release did not persist the expected pending attempt and retry delay"
            }
            Self::WrongClaimTransition => {
                "claim return does not match the persisted lease and attempt"
            }
            Self::WrongReapTransition => {
                "reaper disposition disagrees with the persisted transition"
            }
            Self::InvalidDeferralDeadline => {
                "retry deadline does not match the configured delay from the reaper transaction"
            }
            Self::BatchCallFailed(_) => "a batch call returned an error",
            Self::BatchLimitExceeded => "a batch call exceeded its requested limit",
            Self::InconsistentBatchReport => "reaper counters disagree with its records",
            Self::UnexpectedBatchRow => "a batch returned duplicate or unknown job IDs",
            Self::WrongHeartbeatTransition => {
                "heartbeat did not renew the requested lease identity"
            }
            Self::CallPanicked => "call must not panic",
            Self::CompanionBlockedByBatchError => "batch Err blocked the healthy companion",
            Self::CompanionTransitionMissing => "reported companion progress did not persist",
            Self::UnreportedBatchWrite => "a batch call changed an unreported job",
            Self::UnreportedCompanionWrite => {
                "unreported companion did not retain its original row"
            }
            Self::InvalidCompanionInput => "healthy companion did not decode as seeded",
            Self::CompanionStarved => "healthy companion made no progress within the call budget",
            Self::MutatedIntoUndecodable => "(a) new state does not decode; (b) row changed",
            Self::MutatedOutOfScope => "row outside the entry point's status scope was mutated",
            Self::LeasedAttemptAboveMax => "(a) LEASED with attempt > max_attempts",
            Self::MutatedThenErr => "single-row mutation followed by Err",
            Self::OkWithoutChange => "silently skipped: Ok() but row unchanged",
            Self::SilentlySkippedMalformed => {
                "silently skipped: unchanged, unreported, pre-call row malformed"
            }
            Self::SilentlySkippedWellFormed => {
                "silently skipped: unchanged, unreported, pre-call row decodes"
            }
            Self::RowVanished => "odd row deleted",
            Self::WrongSeedRead => "read-back disagrees with the seeded row shape",
            Self::ReadPathPanicked => "library read path panicked",
        }
    }

    /// Stable identifier used by the known-violations baseline.
    pub fn key(&self) -> &str {
        match self {
            Self::MutatedNotEligible => "mutated_not_eligible",
            Self::ForbiddenDeferralWrite => "forbidden_deferral_write",
            Self::WrongRejection => "wrong_rejection",
            Self::WrongControlTransition => "wrong_control_transition",
            Self::ClaimedMalformed => "claimed_malformed",
            Self::MalformedClaimConsumedSlot => "malformed_claim_consumed_slot",
            Self::WrongReleaseTransition => "wrong_release_transition",
            Self::WrongClaimTransition => "wrong_claim_transition",
            Self::WrongReapTransition => "wrong_reap_transition",
            Self::InvalidDeferralDeadline => "invalid_deferral_deadline",
            Self::BatchCallFailed(key) => key,
            Self::BatchLimitExceeded => "batch_limit_exceeded",
            Self::InconsistentBatchReport => "inconsistent_batch_report",
            Self::UnexpectedBatchRow => "unexpected_batch_row",
            Self::WrongHeartbeatTransition => "wrong_heartbeat_transition",
            Self::CallPanicked => "call_panicked",
            Self::CompanionBlockedByBatchError => "companion_blocked_by_batch_error",
            Self::CompanionTransitionMissing => "companion_transition_missing",
            Self::UnreportedBatchWrite => "unreported_batch_write",
            Self::UnreportedCompanionWrite => "unreported_companion_write",
            Self::InvalidCompanionInput => "invalid_companion_input",
            Self::CompanionStarved => "companion_starved",
            Self::MutatedIntoUndecodable => "mutated_into_undecodable",
            Self::MutatedOutOfScope => "mutated_out_of_scope",
            Self::LeasedAttemptAboveMax => "leased_attempt_above_max",
            Self::MutatedThenErr => "mutated_then_err",
            Self::OkWithoutChange => "ok_without_change",
            Self::SilentlySkippedMalformed => "silently_skipped_malformed",
            Self::SilentlySkippedWellFormed => "silently_skipped_well_formed",
            Self::RowVanished => "row_vanished",
            Self::WrongSeedRead => "wrong_seed_read",
            Self::ReadPathPanicked => "read_path_panicked",
        }
    }
}
