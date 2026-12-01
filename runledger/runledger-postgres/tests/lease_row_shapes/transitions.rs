//! Expectations tied to the persisted input and the entry point's report.

use super::invoke::AttemptKey;
use chrono::TimeDelta;
use runledger_core::jobs::JobStatus;

use super::artifacts::{self, Audit};
use super::cells::{ClaimEntry, EntryPoint, RowScope, row_scope};
use super::domain::{AttemptRowClass, CALLER};
use super::invoke::{
    CallOutcome, CapturedEvent, ClaimCall, ClaimRejection, DeferralCause, RELEASE_RETRY_DELAY_MS,
    ReapReceipt, ReapedDisposition,
};
use super::observe::{ReadBack, RowDelta, persisted_deadline};
use super::oracle::{Clause, Evidence, OddReport, PassClause};
use super::queue_write::QueueWrite;
use super::seed::CellRows;

pub fn claim_matches_return(evidence: &Evidence<'_>, calls: &[ClaimCall]) -> bool {
    let odd = evidence.rows.odd();
    let mut returned = calls
        .iter()
        .flat_map(|call| match &call.outcome {
            CallOutcome::Returned(ids) => ids.as_slice(),
            CallOutcome::Failed(_) | CallOutcome::Panicked(_) => &[],
        })
        .filter(|receipt| receipt.id == odd);
    let ReadBack::Decodes {
        status: JobStatus::Pending,
        attempt,
        max_attempts,
        ..
    } = evidence.pre
    else {
        return returned.next().is_none();
    };
    if row_scope(evidence.entry, evidence.spec) != RowScope::Candidate
        || !matches!(evidence.delta, RowDelta::Changed(_))
    {
        return returned.next().is_none();
    }
    let Some(receipt) = returned.next() else {
        return false;
    };
    let origin = match evidence.entry {
        EntryPoint::Claim(ClaimEntry::Direct, _) => "DIRECT",
        EntryPoint::Claim(ClaimEntry::Prestart, _) => "WORKER_PRESTART",
        _ => unreachable!("claim evidence"),
    };
    returned.next().is_none()
        && QueueWrite::Claim.matches(
            evidence,
            TimeDelta::seconds(i64::from(super::invoke::CLAIM_LEASE_SECONDS)),
        )
        && evidence.after.matches_claim(receipt)
        && receipt.status() == JobStatus::Leased
        && receipt.run_number == evidence.spec.run_number
        && receipt.owner() == Some(CALLER)
        && matches!(evidence.post, ReadBack::Decodes {status:JobStatus::Leased, attempt, ..} if *attempt == receipt.attempt())
        && attempt.checked_add(1) == Some(receipt.attempt())
        && matches!(evidence.post, ReadBack::Decodes { max_attempts: budget, .. } if budget == max_attempts)
        && artifacts::claimed_attempt(evidence, receipt.attempt(), origin)
        && artifacts::appended(evidence, receipt.attempt(), &[Audit::Leased])
}

pub fn rejected_claim(evidence: &Evidence<'_>, calls: &[ClaimCall]) -> Result<PassClause, Clause> {
    let CellRows::Batch { odd, healthy } = evidence.rows else {
        unreachable!("claim is a batch")
    };
    if *evidence.delta != RowDelta::Unchanged
        || calls
            .iter()
            .any(|call| matches!(&call.outcome, CallOutcome::Returned(ids) if ids.iter().any(|receipt| receipt.id == odd)))
    {
        return Err(Clause::ClaimedMalformed);
    }
    let Some(first) = calls.first() else {
        return Err(Clause::CompanionStarved);
    };
    if !matches!(&first.outcome, CallOutcome::Returned(ids) if ids.iter().any(|receipt| receipt.id == healthy))
    {
        return Err(Clause::MalformedClaimConsumedSlot);
    }
    claim_warning(
        AttemptKey::new(odd, evidence.spec),
        &ClaimRejection::expected(evidence.spec),
        &first.warnings,
    )
}

pub fn claim_warning(
    odd: AttemptKey,
    expected: &[ClaimRejection],
    events: &[CapturedEvent],
) -> Result<PassClause, Clause> {
    if events.is_empty() {
        return Err(Clause::SilentlySkippedMalformed);
    }
    if events.len() > super::invoke::MAX_CLAIM_WARNINGS
        || !events
            .iter()
            .all(|event| event.matches_rejection(odd, expected))
    {
        return Err(Clause::WrongRejection);
    }
    Ok(PassClause::UnchangedAndReported)
}

pub fn renewal_writes(evidence: &Evidence<'_>) -> bool {
    QueueWrite::Heartbeat.matches(
        evidence,
        TimeDelta::seconds(i64::from(super::invoke::HEARTBEAT_SECONDS)),
    ) && matches!(evidence.before, super::observe::Snapshot::Present {attempts: old,..} if matches!(evidence.after, super::observe::Snapshot::Present {attempts:new,..} if new == old))
        && artifacts::appended(evidence, evidence.spec.attempt, &[Audit::Heartbeat])
}

pub fn worker_release(evidence: &Evidence<'_>) -> bool {
    QueueWrite::Release.matches(
        evidence,
        TimeDelta::milliseconds(i64::from(RELEASE_RETRY_DELAY_MS)),
    ) && artifacts::released_attempt(evidence)
        && artifacts::appended(evidence, evidence.spec.attempt, &[Audit::Requeued])
        && matches!(evidence.post,
        ReadBack::Decodes { status: JobStatus::Pending, run_number, attempt, max_attempts, .. }
        if *run_number == evidence.spec.run_number && Some(*attempt) == evidence.spec.attempt.checked_sub(1) && *max_attempts == evidence.spec.max_attempts)
}

pub fn reaper(
    evidence: &Evidence<'_>,
    reports: &[OddReport],
    delay_ms: i32,
) -> Result<PassClause, Clause> {
    let required = evidence.spec.settlement_faults();
    match reports {
        [OddReport::Deferred(row)] => {
            if row.sqlstate.is_some()
                || row.run != evidence.spec.run_number
                || row.attempt != evidence.spec.attempt
            {
                return Err(Clause::WrongRejection);
            }
            let decode = match row.cause {
                DeferralCause::LeaseDecode(cause) => Some(cause),
                DeferralCause::Other => None,
            };
            if !required
                .iter()
                .any(|fault| fault.matches(&row.code, decode))
            {
                return Err(Clause::WrongRejection);
            }
            if !evidence.delta.only_deferral_columns() && *evidence.delta != RowDelta::Unchanged {
                return Err(Clause::ForbiddenDeferralWrite);
            }
            if persisted_deadline(
                evidence.before,
                evidence.after,
                "updated_at",
                "reap_deferred_until",
                TimeDelta::milliseconds(i64::from(delay_ms)),
            )
            .is_none()
            {
                return Err(Clause::InvalidDeferralDeadline);
            }
            if !evidence.spec.expects_read(evidence.post) {
                return Err(Clause::WrongSeedRead);
            }
            Ok(PassClause::ReportedDeferral)
        }
        [OddReport::Reaped(disposition)]
            if required.is_empty()
                && matches!(evidence.delta, RowDelta::Changed(_))
                && reap_matches(evidence, disposition, delay_ms) =>
        {
            Ok(PassClause::MovedAndDecodes)
        }
        _ => Err(Clause::WrongReapTransition),
    }
}

fn retry_deadline(evidence: &Evidence<'_>, delay_ms: i32) -> Option<chrono::DateTime<chrono::Utc>> {
    persisted_deadline(
        evidence.before,
        evidence.after,
        "updated_at",
        "next_run_at",
        TimeDelta::milliseconds(i64::from(delay_ms)),
    )
}

fn reap_matches(evidence: &Evidence<'_>, receipt: &ReapReceipt, delay_ms: i32) -> bool {
    if !matches!(evidence.pre, ReadBack::Decodes { status: JobStatus::Leased, run_number, attempt, owner:Some(owner), .. }
        if receipt.started_without_renewal_heartbeat == evidence.spec.started_without_renewal_heartbeat() && receipt.id == evidence.rows.odd() && receipt.run == *run_number && receipt.attempt == *attempt && receipt.owner == *owner)
    {
        return false;
    }
    let super::observe::Snapshot::Present { queue, .. } = evidence.before else {
        return false;
    };
    if receipt.max_attempts != evidence.spec.max_attempts
        || queue["job_type"] != receipt.job_type.as_str()
        || queue["organization_id"] != serde_json::json!(receipt.organization)
        || queue.get("checkpoint") != receipt.checkpoint.as_ref()
        || receipt.failure.kind != runledger_core::jobs::JobFailureKind::LeaseExpired
        || receipt.failure.code != artifacts::EXPIRY_CODE
        || receipt.failure.message != artifacts::EXPIRY_MESSAGE
        || receipt.failure.retry_timing().is_some()
    {
        return false;
    }
    let disposition = &receipt.disposition;
    let spec = evidence.spec;
    let (status, attempt) = if spec.attempt_row.class == AttemptRowClass::PrestartUnstarted {
        if !matches!(disposition, ReapedDisposition::ReleasedToPending)
            || !QueueWrite::Release.matches(evidence, TimeDelta::zero())
            || !artifacts::released_attempt(evidence)
            || !artifacts::appended(evidence, spec.attempt, &[Audit::Requeued])
        {
            return false;
        }
        (JobStatus::Pending, spec.attempt - 1)
    } else if spec.attempt >= spec.max_attempts {
        if !matches!(disposition, ReapedDisposition::DeadLetteredTerminal {payload} if *payload == queue["payload"])
            || !QueueWrite::DeadLetter.matches(evidence, TimeDelta::zero())
            || !artifacts::dead_letter(evidence)
            || !artifacts::finished_attempt(evidence, None)
            || !artifacts::appended(
                evidence,
                spec.attempt,
                &[Audit::Failed, Audit::DeadLettered],
            )
        {
            return false;
        }
        (JobStatus::DeadLettered, spec.attempt)
    } else {
        if !matches!(disposition, ReapedDisposition::RetryScheduled { retry_delay_ms: reported, next_run_at }
            if *reported == delay_ms && retry_deadline(evidence, delay_ms) == Some(*next_run_at))
            || !QueueWrite::Retry.matches(evidence, TimeDelta::milliseconds(i64::from(delay_ms)))
            || !artifacts::finished_attempt(evidence, Some(delay_ms))
            || !artifacts::appended(
                evidence,
                spec.attempt,
                &[Audit::Failed, Audit::RetryScheduled(delay_ms)],
            )
        {
            return false;
        }
        (JobStatus::Pending, spec.attempt)
    };
    matches!(evidence.post, ReadBack::Decodes { status: actual, run_number, attempt: number, max_attempts, .. }
        if *run_number == receipt.run && *actual == status && *number == attempt && *max_attempts == spec.max_attempts)
}
