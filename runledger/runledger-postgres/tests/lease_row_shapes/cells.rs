//! Entry points, their valid base rows, and single-factor cells.

use super::domain::{
    AttemptRowClass, AttemptRowKey, AttemptValue, LegacyEventClass, MAX_ATTEMPTS, OwnerClass,
    StageClass, StatusClass, TimestampClass, TimestampField,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchLimit {
    One,
    Sixteen,
}

impl BatchLimit {
    pub const fn value(self) -> i64 {
        match self {
            Self::One => 1,
            Self::Sixteen => 16,
        }
    }

    /// Calls allowed for the healthy companion to progress. With limit 1 the
    /// odd row sorts first and may legitimately take the first call's slot.
    pub const fn call_budget(self) -> usize {
        match self {
            Self::One => 2,
            Self::Sixteen => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimEntry {
    Direct,
    Prestart,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryPoint {
    Claim(ClaimEntry, BatchLimit),
    Reaper(BatchLimit),
    ReleaseUnstarted,
    Heartbeat,
}

impl EntryPoint {
    pub const ALL: [Self; 8] = [
        Self::Claim(ClaimEntry::Direct, BatchLimit::One),
        Self::Claim(ClaimEntry::Direct, BatchLimit::Sixteen),
        Self::Claim(ClaimEntry::Prestart, BatchLimit::One),
        Self::Claim(ClaimEntry::Prestart, BatchLimit::Sixteen),
        Self::Reaper(BatchLimit::One),
        Self::Reaper(BatchLimit::Sixteen),
        Self::ReleaseUnstarted,
        Self::Heartbeat,
    ];

    pub fn label(self) -> String {
        match self {
            Self::Claim(ClaimEntry::Direct, limit) => {
                format!("claim_jobs(limit={})", limit.value())
            }
            Self::Claim(ClaimEntry::Prestart, limit) => {
                format!("claim_prestart_jobs(limit={})", limit.value())
            }
            Self::Reaper(limit) => format!("reaper(limit={})", limit.value()),
            Self::ReleaseUnstarted => "release_unstarted_job_claim".to_owned(),
            Self::Heartbeat => "heartbeat_job_for_lease".to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AttemptRowSpec {
    pub class: AttemptRowClass,
    pub key: AttemptRowKey,
}

/// Every persisted column class of the odd row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RowSpec {
    pub status: StatusClass,
    pub attempt: i32,
    pub max_attempts: i32,
    pub next_run_at: TimestampClass,
    pub lease_expires_at: TimestampClass,
    pub last_heartbeat_at: TimestampClass,
    pub started_at: TimestampClass,
    pub finished_at: TimestampClass,
    pub worker_id: OwnerClass,
    pub attempt_row: AttemptRowSpec,
    pub legacy_event: LegacyEventClass,
    pub stage: StageClass,
}

impl RowSpec {
    const fn with_timestamp(mut self, field: TimestampField, value: TimestampClass) -> Self {
        match field {
            TimestampField::NextRunAt => self.next_run_at = value,
            TimestampField::LeaseExpiresAt => self.lease_expires_at = value,
            TimestampField::LastHeartbeatAt => self.last_heartbeat_at = value,
            TimestampField::StartedAt => self.started_at = value,
            TimestampField::FinishedAt => self.finished_at = value,
        }
        self
    }
}

const fn leased_base(attempt_row: AttemptRowClass, lease_expires_at: TimestampClass) -> RowSpec {
    RowSpec {
        status: StatusClass::Leased,
        attempt: 1,
        max_attempts: MAX_ATTEMPTS,
        next_run_at: TimestampClass::Past,
        lease_expires_at,
        last_heartbeat_at: TimestampClass::Past,
        started_at: TimestampClass::Past,
        finished_at: TimestampClass::Null,
        worker_id: OwnerClass::Caller,
        attempt_row: AttemptRowSpec {
            class: attempt_row,
            key: AttemptRowKey::Current,
        },
        legacy_event: LegacyEventClass::Absent,
        stage: StageClass::Queued,
    }
}

/// The valid row each entry point is designed to act on.
pub const fn base_spec(entry: EntryPoint) -> RowSpec {
    match entry {
        EntryPoint::Claim(..) => RowSpec {
            status: StatusClass::Pending,
            attempt: 0,
            max_attempts: MAX_ATTEMPTS,
            next_run_at: TimestampClass::Past,
            lease_expires_at: TimestampClass::Null,
            last_heartbeat_at: TimestampClass::Null,
            started_at: TimestampClass::Null,
            finished_at: TimestampClass::Null,
            worker_id: OwnerClass::Null,
            attempt_row: AttemptRowSpec {
                class: AttemptRowClass::Absent,
                key: AttemptRowKey::Current,
            },
            legacy_event: LegacyEventClass::Absent,
            stage: StageClass::Queued,
        },
        EntryPoint::Reaper(_) => {
            leased_base(AttemptRowClass::DirectUnstarted, TimestampClass::Past)
        }
        EntryPoint::ReleaseUnstarted => {
            leased_base(AttemptRowClass::PrestartUnstarted, TimestampClass::Future)
        }
        EntryPoint::Heartbeat => {
            leased_base(AttemptRowClass::DirectUnstarted, TimestampClass::Future)
        }
    }
}

/// One cell replaces exactly one factor of the base row (or one listed pair).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Factor {
    Status(StatusClass),
    /// The `job_attempts` row, legacy event and caller identity follow the
    /// persisted attempt.
    Attempt(AttemptValue),
    /// Claim-only labelled pair: the attempt plus a finite past `started_at`,
    /// the shape claim SQL requires before `attempt + 1` can run.
    RetryShapedAttempt(AttemptValue),
    /// Labelled pair for bases with an attempt row: `attempt = 0` is only
    /// representable without a `job_attempts` row (`attempt > 0` check).
    ZeroAttemptWithoutAttemptRow,
    Timestamp(TimestampField, TimestampClass),
    WorkerId(OwnerClass),
    AttemptRow(AttemptRowClass),
    /// Claim-only extra: a `job_attempts` row already keyed on the attempt the
    /// claim would create.
    NextAttemptRow(AttemptRowClass),
    LegacyRunningEvent(LegacyEventClass),
    Stage(StageClass),
}

impl Factor {
    pub const fn apply(self, base: RowSpec) -> RowSpec {
        let mut spec = base;
        match self {
            Self::Status(status) => spec.status = status,
            Self::Attempt(value) => {
                spec.attempt = value.attempt();
                spec.max_attempts = value.max_attempts();
            }
            Self::RetryShapedAttempt(value) => {
                spec.attempt = value.attempt();
                spec.max_attempts = value.max_attempts();
                spec.started_at = TimestampClass::Past;
            }
            Self::ZeroAttemptWithoutAttemptRow => {
                spec.attempt = 0;
                spec.attempt_row.class = AttemptRowClass::Absent;
            }
            Self::Timestamp(field, value) => spec = spec.with_timestamp(field, value),
            Self::WorkerId(owner) => spec.worker_id = owner,
            Self::AttemptRow(class) => {
                spec.attempt_row = AttemptRowSpec {
                    class,
                    key: AttemptRowKey::Current,
                };
            }
            Self::NextAttemptRow(class) => {
                spec.attempt_row = AttemptRowSpec {
                    class,
                    key: AttemptRowKey::Next,
                };
            }
            Self::LegacyRunningEvent(event) => spec.legacy_event = event,
            Self::Stage(stage) => spec.stage = stage,
        }
        spec
    }

    pub fn factor_label(self) -> String {
        match self {
            Self::Status(_) => "status".to_owned(),
            Self::Attempt(_) => "attempt".to_owned(),
            Self::RetryShapedAttempt(_) => "attempt+started_at=past (pair)".to_owned(),
            Self::ZeroAttemptWithoutAttemptRow => "attempt+attempt_row (pair)".to_owned(),
            Self::Timestamp(field, _) => field.column().to_owned(),
            Self::WorkerId(_) => "worker_id".to_owned(),
            Self::AttemptRow(_) => "job_attempts(current)".to_owned(),
            Self::NextAttemptRow(_) => "job_attempts(attempt+1) (extra)".to_owned(),
            Self::LegacyRunningEvent(_) => "legacy STAGE_CHANGED(running)".to_owned(),
            Self::Stage(_) => "stage".to_owned(),
        }
    }

    pub fn value_label(self) -> String {
        match self {
            Self::Status(status) => status.sql().to_owned(),
            Self::Attempt(value) | Self::RetryShapedAttempt(value) => value.label().to_owned(),
            Self::ZeroAttemptWithoutAttemptRow => "0, row absent".to_owned(),
            Self::Timestamp(_, value) => value.label().to_owned(),
            Self::WorkerId(owner) => owner.label().to_owned(),
            Self::AttemptRow(class) | Self::NextAttemptRow(class) => class.label().to_owned(),
            Self::LegacyRunningEvent(event) => event.label().to_owned(),
            Self::Stage(stage) => stage.sql().to_owned(),
        }
    }
}

/// The deterministic factor domain for one entry point.
pub fn factors_for(entry: EntryPoint) -> Vec<Factor> {
    let mut factors: Vec<Factor> = StatusClass::ALL.into_iter().map(Factor::Status).collect();
    factors.extend(AttemptValue::ALL.into_iter().map(Factor::Attempt));
    match entry {
        EntryPoint::Claim(..) => {
            factors.extend(
                AttemptValue::ALL
                    .into_iter()
                    .map(Factor::RetryShapedAttempt),
            );
        }
        EntryPoint::Reaper(_) | EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat => {
            factors.push(Factor::ZeroAttemptWithoutAttemptRow);
        }
    }
    for field in TimestampField::ALL {
        factors.extend(
            TimestampClass::ALL
                .into_iter()
                .map(|value| Factor::Timestamp(field, value)),
        );
    }
    factors.extend(OwnerClass::DOMAIN.into_iter().map(Factor::WorkerId));
    factors.extend(AttemptRowClass::ALL.into_iter().map(Factor::AttemptRow));
    match entry {
        EntryPoint::Claim(..) => {
            factors.extend(
                AttemptRowClass::PRESENT
                    .into_iter()
                    .map(Factor::NextAttemptRow),
            );
        }
        EntryPoint::Reaper(_) | EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat => {}
    }
    factors.extend(
        LegacyEventClass::ALL
            .into_iter()
            .map(Factor::LegacyRunningEvent),
    );
    factors.extend(StageClass::ALL.into_iter().map(Factor::Stage));
    factors
}

/// Why a handled-status row is outside its entry point's documented
/// eligibility. Only finite timestamps qualify; a non-finite or out-of-range
/// value never decodes, so it can never pass as merely ineligible.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ineligibility {
    /// Claim: `next_run_at` is a finite future instant
    /// (`claim_ids.sql`: `jq.next_run_at <= now()`).
    NotDue,
    /// Reaper: the lease has not expired
    /// (`reaper.rs` lookup: `jq.lease_expires_at < now()`).
    LeaseLive,
    /// Reaper: `next_run_at` is a finite future instant, the reaper's own
    /// deferral schedule (`reaper.rs` lookup: `jq.next_run_at <= now()`).
    ReaperDeferred,
}

/// The odd row's relation to the entry point's documented selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RowScope {
    /// The entry point does not act on this status: claim acts on `PENDING`
    /// only; reaper, release and heartbeat act on `LEASED` only.
    OutOfScope,
    /// Handled status, outside the documented eligibility predicate.
    NotEligible(Ineligibility),
    /// Handled status and inside the documented eligibility predicate.
    Candidate,
}

/// Classifies the odd row from its persisted classes alone.
pub const fn row_scope(entry: EntryPoint, spec: &RowSpec) -> RowScope {
    match (entry, spec.status) {
        (EntryPoint::Claim(..), StatusClass::Pending) => match spec.next_run_at {
            TimestampClass::Future => RowScope::NotEligible(Ineligibility::NotDue),
            TimestampClass::Null
            | TimestampClass::Past
            | TimestampClass::Infinity
            | TimestampClass::NegativeInfinity
            | TimestampClass::BeyondChrono => RowScope::Candidate,
        },
        (EntryPoint::Reaper(_), StatusClass::Leased) => {
            match (spec.lease_expires_at, spec.next_run_at) {
                (TimestampClass::Future, _) => RowScope::NotEligible(Ineligibility::LeaseLive),
                (_, TimestampClass::Future) => RowScope::NotEligible(Ineligibility::ReaperDeferred),
                (_, _) => RowScope::Candidate,
            }
        }
        (EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat, StatusClass::Leased) => {
            RowScope::Candidate
        }
        (
            EntryPoint::Claim(..),
            StatusClass::Leased
            | StatusClass::Succeeded
            | StatusClass::DeadLettered
            | StatusClass::Canceled,
        )
        | (
            EntryPoint::Reaper(_) | EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat,
            StatusClass::Pending
            | StatusClass::Succeeded
            | StatusClass::DeadLettered
            | StatusClass::Canceled,
        ) => RowScope::OutOfScope,
    }
}
