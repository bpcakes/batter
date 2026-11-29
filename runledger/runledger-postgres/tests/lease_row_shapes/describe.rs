//! Compact text and stable keys for one cell's calls, reports and clauses.

use sqlx::types::Uuid;

use super::invoke::{CallOutcome, ClaimCall, Invocation, ReapSummary};
use super::oracle::{Clause, OddReport, PassClause, Reporting};
use super::seed::CellRows;

fn role(id: Uuid, rows: CellRows) -> &'static str {
    match rows {
        CellRows::Batch { odd, .. } | CellRows::Single { odd } if id == odd => "odd",
        CellRows::Batch { healthy, .. } if id == healthy => "healthy",
        CellRows::Batch { .. } | CellRows::Single { .. } => "other",
    }
}

fn describe_outcome<T>(outcome: &CallOutcome<T>, ok: impl FnOnce(&T) -> String) -> String {
    match outcome {
        CallOutcome::Returned(value) => ok(value),
        CallOutcome::Failed { code, detail } => format!("Err({code} {detail})"),
        CallOutcome::Panicked(message) => format!("PANIC({message})"),
    }
}

fn describe_claim(call: &ClaimCall, rows: CellRows) -> String {
    let result = describe_outcome(&call.outcome, |ids| {
        let ids: Vec<&str> = ids.iter().map(|id| role(*id, rows)).collect();
        format!("Ok[{}]", ids.join(","))
    });
    let warned: Vec<String> = call
        .warnings
        .iter()
        .filter_map(|event| event.claim_skip_for(rows.odd()))
        .map(|decode| format!(" warn(odd:{decode})"))
        .collect();
    format!("{result}{}", warned.concat())
}

fn describe_reap(call: &CallOutcome<ReapSummary>, rows: CellRows) -> String {
    describe_outcome(call, |summary| {
        let reaped: Vec<String> = summary
            .reaped
            .iter()
            .map(|(id, disposition)| format!("{}:{disposition:?}", role(*id, rows)))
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
        Invocation::Reaper(calls) => calls.iter().map(|call| describe_reap(call, rows)).collect(),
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
                    OddReport::Deferred { code, cause } => {
                        format!("deferred({code}/{})", cause.describe())
                    }
                    OddReport::Reaped(disposition) => format!("reaped({disposition:?})"),
                    OddReport::TypedErr { code } => format!("Err({code})"),
                })
                .collect();
            format!("reported[{}]", reports.join(","))
        }
    }
}

impl PassClause {
    pub fn describe(self) -> String {
        match self {
            Self::MovedAndDecodes => "PASS (a) moved and decodes".to_owned(),
            Self::UnchangedAndReported => "PASS (b) unchanged and reported".to_owned(),
            Self::ReportedDeferral => "PASS reported deferral".to_owned(),
            Self::NotEligible(reason) => format!("PASS not eligible ({reason:?})"),
            Self::OutOfScope => "PASS out of scope".to_owned(),
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::MovedAndDecodes => "pass_a_moved_and_decodes",
            Self::UnchangedAndReported => "pass_b_unchanged_and_reported",
            Self::ReportedDeferral => "pass_reported_deferral",
            Self::NotEligible(_) => "pass_not_eligible",
            Self::OutOfScope => "pass_out_of_scope",
        }
    }
}

impl Clause {
    pub const fn describe(self) -> &'static str {
        match self {
            Self::CallPanicked => "call must not panic",
            Self::CompanionBlockedByBatchError => "batch Err blocked the healthy companion",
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
            Self::ReadPathPanicked => "library read path panicked after the call",
            Self::DeferredWithoutTypedDecode => {
                "decode deferral missing lease_decode_error: Some(_)"
            }
        }
    }

    /// Stable identifier used by the known-violations baseline.
    pub const fn key(self) -> &'static str {
        match self {
            Self::CallPanicked => "call_panicked",
            Self::CompanionBlockedByBatchError => "companion_blocked_by_batch_error",
            Self::CompanionStarved => "companion_starved",
            Self::MutatedIntoUndecodable => "mutated_into_undecodable",
            Self::MutatedOutOfScope => "mutated_out_of_scope",
            Self::LeasedAttemptAboveMax => "leased_attempt_above_max",
            Self::MutatedThenErr => "mutated_then_err",
            Self::OkWithoutChange => "ok_without_change",
            Self::SilentlySkippedMalformed => "silently_skipped_malformed",
            Self::SilentlySkippedWellFormed => "silently_skipped_well_formed",
            Self::RowVanished => "row_vanished",
            Self::ReadPathPanicked => "read_path_panicked",
            Self::DeferredWithoutTypedDecode => "deferred_without_typed_decode",
        }
    }
}
