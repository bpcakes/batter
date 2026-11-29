//! Panic-isolated calls into the real entry points, with warning capture.

use std::fmt;
use std::sync::{Arc, Mutex};

use runledger_postgres::jobs::{
    JobLeaseIdentity, ReapExpiredLeasesDetailedResult, ReapedLeaseDisposition, claim_jobs,
    claim_prestart_jobs, heartbeat_job_for_lease, reap_expired_leases_with_diagnostics,
    release_unstarted_job_claim,
};
use runledger_postgres::{DbPool, JobLeaseDecodeError};
use sqlx::types::Uuid;
use tokio::task::JoinError;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

use super::cells::{BatchLimit, ClaimEntry, EntryPoint};
use super::domain::CALLER;
use super::observe::{ObservedError, error_detail};
use super::seed::CellRows;

const CLAIM_SKIP_MESSAGE: &str =
    "claim skipped malformed PENDING job candidate before lease update";
const REAPER_RETRY_DELAY_MS: i32 = 60_000;

/// One warning emitted by `runledger_postgres`, as ordered field pairs.
#[derive(Clone, Debug)]
pub struct CapturedEvent {
    fields: Vec<(String, String)>,
}

impl CapturedEvent {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }

    /// The decode error of a claim skip warning naming `job_id`.
    pub fn claim_skip_for(&self, job_id: Uuid) -> Option<String> {
        let names_job = self.field("job_id") == Some(job_id.to_string().as_str());
        let is_skip = self.field("message") == Some(CLAIM_SKIP_MESSAGE);
        match (names_job, is_skip) {
            (true, true) => Some(self.field("lease_decode_error").unwrap_or("-").to_owned()),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
struct CapturedLogs {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl CapturedLogs {
    fn take(&self) -> Vec<CapturedEvent> {
        std::mem::take(&mut *self.events.lock().expect("captured log lock poisoned"))
    }
}

struct FieldRecorder(Vec<(String, String)>);

impl Visit for FieldRecorder {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push((field.name().to_owned(), format!("{value:?}")));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push((field.name().to_owned(), value.to_owned()));
    }
}

impl Subscriber for CapturedLogs {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() == &tracing::Level::WARN
            && metadata.target().starts_with("runledger_postgres")
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut recorder = FieldRecorder(Vec::new());
        event.record(&mut recorder);
        self.events
            .lock()
            .expect("captured log lock poisoned")
            .push(CapturedEvent { fields: recorder.0 });
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

pub fn panic_text(join: JoinError) -> String {
    match join.try_into_panic() {
        Ok(payload) => match payload.downcast::<String>() {
            Ok(text) => *text,
            Err(payload) => payload
                .downcast::<&'static str>()
                .map_or_else(|_| "non-text panic".to_owned(), |text| (*text).to_owned()),
        },
        Err(join) => format!("task did not complete: {join}"),
    }
}

/// Return value of one call: success, typed error, or panic.
#[derive(Clone, Debug)]
pub enum CallOutcome<T> {
    Returned(T),
    Failed(ObservedError),
    Panicked(String),
}

#[derive(Clone, Debug)]
pub struct ClaimCall {
    pub outcome: CallOutcome<Vec<Uuid>>,
    pub warnings: Vec<CapturedEvent>,
}

#[derive(Clone, Debug)]
pub enum ReapedDisposition {
    ReleasedToPending,
    RetryScheduled,
    DeadLettered,
    Unrecognized,
}

/// Why the reaper deferred a row, from its typed `lease_decode_error`.
#[derive(Clone, Copy, Debug)]
pub enum DeferralCause {
    LeaseDecode(JobLeaseDecodeError),
    Other,
}

impl DeferralCause {
    pub fn describe(self) -> String {
        match self {
            Self::LeaseDecode(decode) => format!("Some({decode:?})"),
            Self::Other => "None".to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeferredRow {
    pub job_id: Uuid,
    pub code: String,
    pub cause: DeferralCause,
}

#[derive(Clone, Debug)]
pub struct ReapSummary {
    pub reaped: Vec<(Uuid, ReapedDisposition)>,
    pub deferred: Vec<DeferredRow>,
}

impl ReapSummary {
    fn from_result(result: ReapExpiredLeasesDetailedResult) -> Self {
        Self {
            reaped: result
                .reaped_leases
                .into_iter()
                .map(|record| {
                    let disposition = match record.disposition {
                        ReapedLeaseDisposition::ReleasedToPending => {
                            ReapedDisposition::ReleasedToPending
                        }
                        ReapedLeaseDisposition::RetryScheduled { .. } => {
                            ReapedDisposition::RetryScheduled
                        }
                        ReapedLeaseDisposition::DeadLetteredTerminal { .. } => {
                            ReapedDisposition::DeadLettered
                        }
                        _ => ReapedDisposition::Unrecognized,
                    };
                    (record.job_id, disposition)
                })
                .collect(),
            deferred: result
                .deferred_row_errors
                .into_iter()
                .map(|row| DeferredRow {
                    job_id: row.job_id,
                    code: row.error_code,
                    cause: row
                        .lease_decode_error
                        .map_or(DeferralCause::Other, DeferralCause::LeaseDecode),
                })
                .collect(),
        }
    }
}

/// Every call made for one cell, by entry-point family.
#[derive(Clone, Debug)]
pub enum Invocation {
    Claim(Vec<ClaimCall>),
    Reaper(Vec<CallOutcome<ReapSummary>>),
    Single(CallOutcome<()>),
}

fn outcome_of<T, U>(
    joined: Result<runledger_postgres::Result<T>, JoinError>,
    map: impl FnOnce(T) -> U,
) -> CallOutcome<U> {
    match joined {
        Ok(Ok(value)) => CallOutcome::Returned(map(value)),
        Ok(Err(error)) => CallOutcome::Failed(error_detail(&error)),
        Err(join) => CallOutcome::Panicked(panic_text(join)),
    }
}

async fn claim_once(pool: &DbPool, origin: ClaimEntry, limit: BatchLimit) -> ClaimCall {
    let pool = pool.clone();
    let logs = CapturedLogs::default();
    let task = async move {
        match origin {
            ClaimEntry::Direct => claim_jobs(&pool, CALLER, 30, limit.value()).await,
            ClaimEntry::Prestart => claim_prestart_jobs(&pool, CALLER, 30, limit.value()).await,
        }
    };
    let joined = tokio::spawn(task.with_subscriber(logs.clone())).await;
    ClaimCall {
        outcome: outcome_of(joined, |jobs| jobs.into_iter().map(|job| job.id).collect()),
        warnings: logs.take(),
    }
}

async fn reap_once(pool: &DbPool, limit: BatchLimit) -> CallOutcome<ReapSummary> {
    let pool = pool.clone();
    let task = async move {
        reap_expired_leases_with_diagnostics(&pool, limit.value(), REAPER_RETRY_DELAY_MS).await
    };
    outcome_of(tokio::spawn(task).await, ReapSummary::from_result)
}

/// Whether one batch call lets the protocol continue to another call.
enum BatchStep {
    Continue,
    Stop,
}

fn claim_step(call: &ClaimCall, healthy: Uuid) -> BatchStep {
    match &call.outcome {
        CallOutcome::Returned(ids) if !ids.contains(&healthy) => BatchStep::Continue,
        CallOutcome::Returned(_) | CallOutcome::Failed(_) | CallOutcome::Panicked(_) => {
            BatchStep::Stop
        }
    }
}

async fn claim_calls(
    pool: &DbPool,
    origin: ClaimEntry,
    limit: BatchLimit,
    healthy: Uuid,
) -> Invocation {
    let mut calls = Vec::new();
    for _ in 0..limit.call_budget() {
        let call = claim_once(pool, origin, limit).await;
        let step = claim_step(&call, healthy);
        calls.push(call);
        match step {
            BatchStep::Continue => {}
            BatchStep::Stop => break,
        }
    }
    Invocation::Claim(calls)
}

async fn reap_calls(pool: &DbPool, limit: BatchLimit) -> Invocation {
    let mut calls = Vec::new();
    for _ in 0..limit.call_budget() {
        let call = reap_once(pool, limit).await;
        // Either row may sort first. A second successful pass at limit one
        // gives the other row its slot even if the companion was reaped first.
        let returned = matches!(call, CallOutcome::Returned(_));
        calls.push(call);
        if !returned {
            break;
        }
    }
    Invocation::Reaper(calls)
}

async fn single_call(pool: &DbPool, entry: EntryPoint, odd: Uuid, attempt: i32) -> Invocation {
    let pool = pool.clone();
    let task = async move {
        let identity = JobLeaseIdentity::new(odd, 1, attempt, CALLER);
        match entry {
            EntryPoint::ReleaseUnstarted => {
                release_unstarted_job_claim(&pool, identity, "row-shape-release", 1_000).await
            }
            EntryPoint::Heartbeat => heartbeat_job_for_lease(&pool, identity, 30).await,
            EntryPoint::Claim(..) | EntryPoint::Reaper(_) => {
                unreachable!("batch entry points do not take a lease identity")
            }
        }
    };
    Invocation::Single(outcome_of(tokio::spawn(task).await, |()| ()))
}

/// Invokes the entry point. Single-row callers present the odd row's id,
/// run 1, its persisted attempt and the fixed caller owner.
pub async fn invoke(pool: &DbPool, entry: EntryPoint, rows: CellRows, attempt: i32) -> Invocation {
    match (entry, rows) {
        (EntryPoint::Claim(origin, limit), CellRows::Batch { healthy, .. }) => {
            claim_calls(pool, origin, limit, healthy).await
        }
        (EntryPoint::Reaper(limit), CellRows::Batch { .. }) => reap_calls(pool, limit).await,
        (EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat, CellRows::Single { odd }) => {
            single_call(pool, entry, odd, attempt).await
        }
        (_, _) => panic!("cell rows do not match entry point {entry:?}"),
    }
}

#[test]
fn claim_skip_capture_requires_warn_level() {
    let job_id = Uuid::from_u128(1);
    let logs = CapturedLogs::default();
    tracing::subscriber::with_default(logs.clone(), || {
        tracing::debug!(target: "runledger_postgres", %job_id, "{CLAIM_SKIP_MESSAGE}");
        assert!(
            logs.take()
                .iter()
                .all(|event| event.claim_skip_for(job_id).is_none())
        );
        tracing::warn!(target: "runledger_postgres", %job_id, "{CLAIM_SKIP_MESSAGE}");
        assert!(
            logs.take()
                .iter()
                .any(|event| event.claim_skip_for(job_id).is_some())
        );
    });
}
