//! Panic-isolated calls into the real entry points, with warning capture.

use std::fmt;
use std::sync::{Arc, Mutex};

use runledger_postgres::jobs::{
    ClaimedJob, JobLeaseIdentity, ReapExpiredLeasesDetailedResult, claim_jobs, claim_prestart_jobs,
    heartbeat_job_for_lease, reap_expired_leases_with_diagnostics, release_unstarted_job_claim,
};
use runledger_postgres::{DbPool, JobLeaseDecodeError};
use sqlx::types::Uuid;
use tokio::task::JoinError;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

use super::cells::{BatchLimit, ClaimEntry, EntryPoint, RowSpec};
use super::domain::{AttemptRowClass, AttemptRowKey, CALLER, StatusClass};
use super::observe::{ObservedError, error_detail};
use runledger_core::jobs::{JobFailure, JobTypeName};
pub use runledger_postgres::jobs::ReapedLeaseDisposition as ReapedDisposition;
use runledger_postgres::jobs::ReapedTerminalLeaseRecord;

const CLAIM_SKIP_MESSAGE: &str =
    "claim skipped malformed PENDING job candidate before lease update";
pub const RELEASE_REASON: &str = "row-shape-release";
pub const RELEASE_RETRY_DELAY_MS: i32 = 1_000;
pub const CLAIM_LEASE_SECONDS: i32 = 30;
pub const HEARTBEAT_SECONDS: i32 = 30;
pub const REAPER_RETRY_DELAY_MS: i32 = 60_000;
/// The limit on individual malformed-row WARNs per claim pass.
pub const MAX_CLAIM_WARNINGS: usize = 16;

/// One warning emitted by `runledger_postgres`, as ordered field pairs.
#[derive(Clone, Debug)]
pub struct CapturedEvent {
    fields: Vec<(String, String)>,
}

/// Row-specific reasons for excluding a pending job from a claim batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimRejection {
    Record(super::shape::RecordFault),
    NextAttemptConflict,
    BudgetExhausted,
}

impl ClaimRejection {
    pub fn expected(spec: &RowSpec) -> Vec<Self> {
        if spec.status != StatusClass::Pending {
            return Vec::new();
        }
        let mut reasons: Vec<_> = spec.record_faults().into_iter().map(Self::Record).collect();
        use super::domain::TimestampClass;
        if matches!(
            spec.next_run_at,
            TimestampClass::Past
                | TimestampClass::Renewed
                | TimestampClass::AfterRenewal
                | TimestampClass::NegativeInfinity
        ) {
            if spec.attempt >= spec.max_attempts {
                reasons.push(Self::BudgetExhausted);
            }
            if spec.attempt_row.key == AttemptRowKey::Next
                && spec.attempt_row.class != AttemptRowClass::Absent
            {
                reasons.push(Self::NextAttemptConflict);
            }
        }
        reasons
    }

    fn matches(self, diagnostic: ClaimDiagnostic<'_>) -> bool {
        use super::shape::RecordFault;
        match (self, diagnostic) {
            (Self::Record(RecordFault::Lease(error)), ClaimDiagnostic::LeaseCause(value)) => {
                let variant = format!("{error:?}");
                value == variant
                    || value
                        .strip_prefix("Some(")
                        .and_then(|s| s.strip_suffix(')'))
                        == Some(variant.as_str())
            }
            (Self::NextAttemptConflict, ClaimDiagnostic::ErrorCode("db.unique_violation"))
            | (
                Self::BudgetExhausted,
                ClaimDiagnostic::ErrorCode(
                    "job.attempt_budget_exceeded" | "job.attempt_budget_exhausted",
                ),
            )
            | (
                Self::Record(RecordFault::UnknownStage),
                ClaimDiagnostic::ErrorCode("job.invalid_stage"),
            ) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClaimDiagnostic<'a> {
    LeaseCause(&'a str),
    ErrorCode(&'a str),
}

#[derive(Clone, Copy)]
pub struct AttemptKey {
    pub job_id: Uuid,
    pub run_number: i32,
    pub attempt: i32,
}

impl AttemptKey {
    pub const fn new(job_id: Uuid, spec: &RowSpec) -> Self {
        Self {
            job_id,
            run_number: spec.run_number,
            attempt: spec.attempt,
        }
    }
}

impl CapturedEvent {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }

    /// Capture is scoped to a single claim call. Any additional diagnostic
    /// field, or free-form message outside this bounded vocabulary, fails it.
    fn sanitized(&self) -> bool {
        let code = self.field("error_code");
        let message = match self.field("message") {
            None => code.is_some() || self.field("lease_decode_error").is_some(),
            Some(CLAIM_SKIP_MESSAGE | "claim candidate rejected") => true,
            Some("claim found an attempt conflict") => code == Some("db.unique_violation"),
            Some("claim budget exhausted") => matches!(
                code,
                Some("job.attempt_budget_exceeded" | "job.attempt_budget_exhausted")
            ),
            _ => false,
        };
        let mut names = std::collections::HashSet::new();
        if !self.fields.iter().all(|(name, _)| {
            names.insert(if name == "sqlstate" {
                "error_sqlstate"
            } else {
                name.as_str()
            })
        }) {
            return false;
        }
        message
            && self.fields.iter().all(|(name, value)| match name.as_str() {
                "job_id" | "run_number" | "attempt" | "message" | "error_code"
                | "lease_decode_error" => true,
                "error_constraint" => {
                    if code == Some("db.unique_violation") {
                        value == "uq_job_attempts_job_run_attempt"
                    } else {
                        value.is_empty()
                    }
                }
                "sqlstate" | "error_sqlstate" => {
                    if code == Some("db.unique_violation") {
                        value == "23505"
                    } else {
                        value.is_empty()
                    }
                }
                _ => false,
            })
    }

    pub fn matches_rejection(&self, key: AttemptKey, expected: &[ClaimRejection]) -> bool {
        self.sanitized()
            && self.field("run_number") == Some(key.run_number.to_string().as_str())
            && self.field("attempt") == Some(key.attempt.to_string().as_str())
            && self
                .claim_skip_for(key.job_id)
                .is_some_and(|cause| expected.iter().any(|reason| reason.matches(cause)))
    }

    /// The bounded, row-specific cause reported by a claim skip warning.
    fn claim_skip_for(&self, job_id: Uuid) -> Option<ClaimDiagnostic<'_>> {
        if self.field("job_id") != Some(job_id.to_string().as_str()) {
            return None;
        }
        match (self.field("error_code"), self.field("lease_decode_error")) {
            (None | Some(super::oracle::LEASE_DECODE_CODE), Some(cause)) => {
                Some(ClaimDiagnostic::LeaseCause(cause))
            }
            (Some(code), None | Some("None")) => Some(ClaimDiagnostic::ErrorCode(code)),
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
            && (metadata.target() == "runledger_postgres"
                || metadata.target().starts_with("runledger_postgres::"))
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
    pub outcome: CallOutcome<Vec<runledger_postgres::jobs::JobQueueRecord>>,
    pub warnings: Vec<CapturedEvent>,
}

#[derive(Clone, Debug)]
pub struct ReapReceipt {
    pub job_type: JobTypeName,
    pub organization: Option<Uuid>,
    pub max_attempts: i32,
    pub checkpoint: Option<serde_json::Value>,
    pub failure: JobFailure,
    pub started_without_renewal_heartbeat: bool,
    pub id: Uuid,
    pub run: i32,
    pub attempt: i32,
    pub owner: String,
    pub disposition: ReapedDisposition,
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
    pub run: i32,
    pub attempt: i32,
    pub job_id: Uuid,
    pub code: String,
    pub cause: DeferralCause,
    pub sqlstate: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ReapSummary {
    pub terminal: Vec<ReapedTerminalLeaseRecord>,
    pub cleanup_errors: usize,
    pub processed: i64,
    pub deferred_count: usize,
    pub reaped: Vec<ReapReceipt>,
    pub deferred: Vec<DeferredRow>,
}

impl ReapSummary {
    pub fn consistent(&self) -> bool {
        let terminal = self.reaped.iter().filter_map(|r| match &r.disposition {
            ReapedDisposition::DeadLetteredTerminal { payload } => {
                Some(ReapedTerminalLeaseRecord {
                    job_id: r.id,
                    job_type: r.job_type.clone(),
                    organization_id: r.organization,
                    run_number: r.run,
                    attempt: r.attempt,
                    payload: payload.clone(),
                })
            }
            _ => None,
        });
        self.cleanup_errors == 0
            && usize::try_from(self.processed).ok() == Some(self.reaped.len())
            && self.deferred_count == self.deferred.len()
            && self.terminal.len() == terminal.clone().count()
            && terminal
                .into_iter()
                .all(|record| self.terminal.contains(&record))
    }

    fn from_result(result: ReapExpiredLeasesDetailedResult) -> Self {
        Self {
            terminal: result.summary.terminal_dead_lettered,
            cleanup_errors: result.cleanup_errors.len(),
            processed: result.summary.processed,
            deferred_count: result.deferred_row_error_count,
            reaped: result
                .reaped_leases
                .into_iter()
                .map(|record| ReapReceipt {
                    job_type: record.job_type,
                    organization: record.organization_id,
                    max_attempts: record.max_attempts,
                    checkpoint: record.checkpoint,
                    failure: record.failure,
                    started_without_renewal_heartbeat: record.started_without_renewal_heartbeat,
                    id: record.job_id,
                    run: record.run_number,
                    attempt: record.attempt,
                    owner: record.worker_id.to_string(),
                    disposition: record.disposition,
                })
                .collect(),
            deferred: result
                .deferred_row_errors
                .into_iter()
                .map(|row| DeferredRow {
                    run: row.run_number,
                    attempt: row.attempt,
                    job_id: row.job_id,
                    code: row.error_code,
                    sqlstate: row.sqlstate,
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
    Reaper {
        calls: Vec<CallOutcome<ReapSummary>>,
        retry_delay_ms: i32,
    },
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

pub async fn claim_once(pool: &DbPool, origin: ClaimEntry, limit: BatchLimit) -> ClaimCall {
    let pool = pool.clone();
    let logs = CapturedLogs::default();
    let task = async move {
        match origin {
            ClaimEntry::Direct => {
                claim_jobs(&pool, CALLER, CLAIM_LEASE_SECONDS, limit.value()).await
            }
            ClaimEntry::Prestart => {
                claim_prestart_jobs(&pool, CALLER, CLAIM_LEASE_SECONDS, limit.value()).await
            }
        }
    };
    let joined = tokio::spawn(task.with_subscriber(logs.clone())).await;
    ClaimCall {
        outcome: outcome_of(joined, |claimed| {
            claimed.into_iter().map(ClaimedJob::into_record).collect()
        }),
        warnings: logs.take(),
    }
}

pub async fn reap_once(
    pool: &DbPool,
    limit: BatchLimit,
    retry_delay_ms: i32,
) -> CallOutcome<ReapSummary> {
    let pool = pool.clone();
    let task = async move {
        reap_expired_leases_with_diagnostics(&pool, limit.value(), retry_delay_ms).await
    };
    outcome_of(tokio::spawn(task).await, ReapSummary::from_result)
}

pub async fn single_call(
    pool: &DbPool,
    entry: EntryPoint,
    identity: JobLeaseIdentity<'static>,
) -> Invocation {
    let pool = pool.clone();
    let task = async move {
        match entry {
            EntryPoint::ReleaseUnstarted => {
                release_unstarted_job_claim(&pool, identity, RELEASE_REASON, RELEASE_RETRY_DELAY_MS)
                    .await
            }
            EntryPoint::Heartbeat => {
                heartbeat_job_for_lease(&pool, identity, HEARTBEAT_SECONDS).await
            }
            EntryPoint::Claim(..) | EntryPoint::Reaper(_) => {
                unreachable!("batch entry points do not take a lease identity")
            }
        }
    };
    Invocation::Single(outcome_of(tokio::spawn(task).await, |()| ()))
}

#[test]
fn claim_skip_capture_requires_warn_level_job_id_and_decode_field() {
    use super::oracle::{Clause, PassClause};
    use super::transitions::claim_warning;

    let job_id = Uuid::from_u128(1);
    let logs = CapturedLogs::default();
    let cause = Some(JobLeaseDecodeError::PendingHasLeaseOwner);
    tracing::subscriber::with_default(logs.clone(), || {
        tracing::debug!(target: "runledger_postgres", %job_id, lease_decode_error = ?cause, "{CLAIM_SKIP_MESSAGE}");
    });
    assert!(logs.take().is_empty());
    tracing::subscriber::with_default(logs.clone(), || {
        tracing::warn!(target: "runledger_postgres", %job_id, run_number = 1, attempt = 0, "{CLAIM_SKIP_MESSAGE}");
        tracing::warn!(target: "runledger_postgres", %job_id, run_number = 1, attempt = 0, lease_decode_error = ?cause, "{CLAIM_SKIP_MESSAGE}");
    });
    let events = logs.take();
    let [missing, typed] = events.as_slice() else {
        panic!("expected both WARN events")
    };
    let entry = EntryPoint::Claim(ClaimEntry::Direct, BatchLimit::One);
    let base = super::cells::base_spec(entry);
    let key = AttemptKey::new(job_id, &base);
    let conflict =
        super::cells::Factor::NextAttemptRow(AttemptRowClass::DirectUnstarted).apply(base);
    tracing::subscriber::with_default(logs.clone(), || {
        tracing::warn!(target: "runledger_postgres", %job_id, run_number = 1, attempt = 0, error_code = "db.unique_violation", error_constraint = "uq_job_attempts_job_run_attempt", "claim found an attempt conflict");
    });
    let unique_warning = logs.take();
    for field in ["error_sqlstate", "sqlstate"] {
        let mut event = unique_warning[0].clone();
        event.fields.push((field.into(), "23505".into()));
        assert!(event.matches_rejection(key, &ClaimRejection::expected(&conflict)));
        event.fields.last_mut().expect("added SQLSTATE").1 = "23514".into();
        assert!(!event.matches_rejection(key, &ClaimRejection::expected(&conflict)));
    }

    assert_eq!(
        claim_warning(key, &ClaimRejection::expected(&conflict), &unique_warning),
        Ok(PassClause::UnchangedAndReported)
    );
    assert_eq!(
        claim_warning(key, &ClaimRejection::expected(&base), &unique_warning),
        Err(Clause::WrongRejection)
    );
    let expected = [ClaimRejection::Record(super::shape::RecordFault::Lease(
        JobLeaseDecodeError::PendingHasLeaseOwner,
    ))];
    tracing::subscriber::with_default(logs.clone(), || {
        let cause = JobLeaseDecodeError::PendingHasLeaseOwner;
        tracing::warn!(target: "runledger_postgres", %job_id, run_number = 1, attempt = 0,
            error_code = super::oracle::LEASE_DECODE_CODE, lease_decode_error = ?cause);
        tracing::warn!(target: "runledger_postgres", %job_id, run_number = 1, attempt = 0,
            error_code = super::oracle::LEASE_DECODE_CODE, lease_decode_error = "job.attempt_budget_exhausted");
    });
    let alternatives = logs.take();
    assert!(alternatives[0].matches_rejection(key, &expected));
    assert!(
        !alternatives[1].matches_rejection(key, &[expected[0], ClaimRejection::BudgetExhausted])
    );
    assert_eq!(
        claim_warning(key, &expected, &vec![typed.clone(); MAX_CLAIM_WARNINGS + 1]),
        Err(Clause::WrongRejection)
    );
    let mut fields_only = typed.clone();
    fields_only
        .fields
        .retain(|(name, _)| name != "message" && name != "error_code");
    assert!(fields_only.matches_rejection(key, &expected));
    let mut duplicate = typed.clone();
    duplicate
        .fields
        .push(("message".into(), "sensitive fixture data".into()));
    assert!(!duplicate.matches_rejection(key, &expected));
    for field in ["raw_row", "error_message", "payload"] {
        let mut leaked = typed.clone();
        leaked
            .fields
            .push((field.into(), "sensitive fixture data".into()));
        assert!(!leaked.matches_rejection(key, &expected));
    }
    let mut leaked = typed.clone();
    leaked
        .fields
        .iter_mut()
        .find(|(name, _)| name == "message")
        .expect("fixture message")
        .1 = "could not decode sensitive fixture data".into();
    assert!(!leaked.matches_rejection(key, &expected));
    assert_eq!(missing.claim_skip_for(job_id), None);
    assert_eq!(typed.claim_skip_for(Uuid::from_u128(2)), None);
    assert_eq!(
        claim_warning(
            key,
            &[ClaimRejection::Record(super::shape::RecordFault::Lease(
                JobLeaseDecodeError::PendingHasLeaseOwner
            ))],
            std::slice::from_ref(typed)
        ),
        Ok(PassClause::UnchangedAndReported)
    );
    assert_eq!(
        claim_warning(
            key,
            &[ClaimRejection::Record(super::shape::RecordFault::Lease(
                JobLeaseDecodeError::MissingAttemptRow
            ))],
            &events
        ),
        Err(Clause::WrongRejection)
    );
}

#[test]
fn claim_budget_refusal_requires_a_due_exhausted_input_and_the_correct_job() {
    use super::cells::{Factor, base_spec};
    use super::domain::AttemptValue;
    let base = base_spec(EntryPoint::Claim(ClaimEntry::Direct, BatchLimit::One));
    let job_id = Uuid::from_u128(1);
    for (attempt, refused) in [
        (AttemptValue::MaxMinusOne, false),
        (AttemptValue::Max, true),
        (AttemptValue::MaxPlusOne, true),
        (AttemptValue::PairI32MaxOfI32Max, true),
    ] {
        let spec = Factor::RetryShapedAttempt(attempt).apply(base);
        let key = AttemptKey::new(job_id, &spec);
        let logs = CapturedLogs::default();
        tracing::subscriber::with_default(logs.clone(), || {
            tracing::warn!(target: "runledger_postgres", %job_id, run_number = key.run_number, attempt = key.attempt, error_code = "job.attempt_budget_exhausted", "claim budget exhausted");
        });
        let warnings = logs.take();
        let [warning] = warnings.as_slice() else {
            panic!("expected one budget warning")
        };
        let expected = ClaimRejection::expected(&spec);
        assert!(!warning.matches_rejection(
            AttemptKey {
                run_number: 2,
                ..key
            },
            &expected
        ));
        assert!(!warning.matches_rejection(AttemptKey { attempt: 0, ..key }, &expected));
        assert_eq!(warning.matches_rejection(key, &expected), refused);
        assert!(!warning.matches_rejection(
            AttemptKey {
                job_id: Uuid::from_u128(2),
                ..key
            },
            &expected
        ));
        let missing_start = Factor::Attempt(attempt).apply(base);
        assert_eq!(
            warning.matches_rejection(key, &ClaimRejection::expected(&missing_start)),
            refused
        );
        let future = RowSpec {
            next_run_at: super::domain::TimestampClass::Future,
            ..Factor::RetryShapedAttempt(attempt).apply(base)
        };
        assert!(!warning.matches_rejection(key, &ClaimRejection::expected(&future)));
    }
}
