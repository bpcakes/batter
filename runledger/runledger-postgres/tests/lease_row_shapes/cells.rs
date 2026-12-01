//! Entry points, their valid base rows, and single-factor cells.

use super::domain::{
    AttemptRowClass, AttemptRowKey, AttemptValue, LegacyEventClass, MAX_ATTEMPTS, OwnerClass,
    StageClass, StartTime, StatusClass, TimestampClass, TimestampField,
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

/// Seeded `job_queue.claim_generation`.
const SEEDED_GENERATION: i64 = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AttemptRowSpec {
    pub class: AttemptRowClass,
    pub key: AttemptRowKey,
}

/// Every persisted column class of the odd row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RowSpec {
    pub run_number: i32,
    /// Nonzero, so "rises by exactly one on a claim" is a real check.
    pub claim_generation: i64,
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
        run_number: 1,
        claim_generation: SEEDED_GENERATION,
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

/// The fresh companion's generation is distinct from the probe's claim history.
pub const fn companion_spec(entry: EntryPoint) -> RowSpec {
    RowSpec {
        claim_generation: 0,
        ..base_spec(entry)
    }
}

/// The valid row each entry point is designed to act on.
pub const fn base_spec(entry: EntryPoint) -> RowSpec {
    match entry {
        EntryPoint::Claim(..) => RowSpec {
            run_number: 1,
            claim_generation: SEEDED_GENERATION,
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

/// Durable source of execution start for an expired or released attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartSource {
    DirectMarker,
    PrestartMarker,
    DirectMarkerAndEvent,
    PrestartMarkerAndEvent,
    DirectLegacyEvent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MarkerOrder {
    MarkerFirst,
    EventFirst,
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
    ExpiredRelease(AttemptRowClass, LegacyEventClass),
    /// Claim-only extra: a `job_attempts` row already keyed on the attempt the
    /// claim would create.
    NextAttemptRow(AttemptRowClass),
    LegacyRunningEvent(LegacyEventClass),
    RunningStart(StartSource, StartTime),
    MarkerAndLegacy(ClaimEntry, MarkerOrder),
    LaterPrestartRelease,
    LaterRun,
    LaterRunMissingAttempt,
    LaterRunExhausted,
    CanceledWithQuiescence,
    LaterRunMalformedClaim,
    PreviousRunCaller,
    PreviousAttemptCaller,
    /// The same job, run, attempt and owner, from the claim before this one.
    PreviousClaimCaller,
    Stage(StageClass),
}

impl Factor {
    pub const fn apply(self, base: RowSpec) -> RowSpec {
        let mut spec = base;
        match self {
            Self::Status(status) => spec.status = status,
            Self::LaterRun | Self::PreviousRunCaller => spec.run_number = 2,
            Self::PreviousAttemptCaller => spec.attempt = 2,
            Self::PreviousClaimCaller => spec.claim_generation = SEEDED_GENERATION + 1,
            Self::LaterRunExhausted => {
                spec.run_number = 2;
                spec.attempt = spec.max_attempts;
            }
            Self::CanceledWithQuiescence => {
                spec.status = StatusClass::Canceled;
                spec.attempt = 1;
                spec.worker_id = OwnerClass::Null;
                spec.lease_expires_at = TimestampClass::Future;
                spec.last_heartbeat_at = TimestampClass::Null;
                spec.started_at = TimestampClass::Past;
                spec.finished_at = TimestampClass::Past;
            }
            Self::LaterRunMalformedClaim => {
                spec.run_number = 2;
                spec.worker_id = OwnerClass::Other;
            }
            Self::LaterRunMissingAttempt => {
                spec.run_number = 2;
                spec.attempt_row.class = AttemptRowClass::Absent;
            }
            Self::LaterPrestartRelease => {
                spec.attempt = 2;
                spec.attempt_row.class = AttemptRowClass::PrestartUnstarted;
            }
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
            Self::ExpiredRelease(class, event) => {
                spec.lease_expires_at = TimestampClass::Past;
                spec.attempt_row.class = class;
                spec.legacy_event = event;
            }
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
            Self::MarkerAndLegacy(origin, order) => {
                let source = match origin {
                    ClaimEntry::Direct => StartSource::DirectMarker,
                    ClaimEntry::Prestart => StartSource::PrestartMarker,
                };
                spec = Self::RunningStart(source, StartTime::BeforeLastHeartbeat).apply(base);
                let (marker, event) = match order {
                    MarkerOrder::MarkerFirst => {
                        (StartTime::BeforeLastHeartbeat, StartTime::AfterRenewal)
                    }
                    MarkerOrder::EventFirst => {
                        (StartTime::AfterRenewal, StartTime::BeforeLastHeartbeat)
                    }
                };
                spec.attempt_row.class = match origin {
                    ClaimEntry::Direct => AttemptRowClass::DirectStarted(marker),
                    ClaimEntry::Prestart => AttemptRowClass::PrestartStarted(marker),
                };
                spec.legacy_event = LegacyEventClass::Present(event);
            }
            Self::RunningStart(source, time) => {
                spec.stage = StageClass::Running;
                spec.attempt_row.class = match source {
                    StartSource::DirectMarker | StartSource::DirectMarkerAndEvent => {
                        AttemptRowClass::DirectStarted(time)
                    }
                    StartSource::PrestartMarker | StartSource::PrestartMarkerAndEvent => {
                        AttemptRowClass::PrestartStarted(time)
                    }
                    StartSource::DirectLegacyEvent => {
                        spec.legacy_event = LegacyEventClass::Present(time);
                        AttemptRowClass::DirectUnstarted
                    }
                };
                if matches!(
                    source,
                    StartSource::DirectMarkerAndEvent | StartSource::PrestartMarkerAndEvent
                ) {
                    // The worker records both in the running transaction.
                    spec.legacy_event = LegacyEventClass::Present(time);
                }
                if matches!(time, StartTime::BeforeLastHeartbeat) {
                    spec.last_heartbeat_at = TimestampClass::Renewed;
                    if matches!(source, StartSource::DirectLegacyEvent) {
                        spec.legacy_event = LegacyEventClass::Repeated {
                            first: time,
                            later: StartTime::AfterRenewal,
                        };
                    }
                }
                if matches!(base.lease_expires_at, TimestampClass::Past) {
                    spec.lease_expires_at = TimestampClass::AfterRenewal;
                }
            }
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
            Self::ExpiredRelease(_, _) => "expired release with malformed attempt".to_owned(),
            Self::AttemptRow(_) => "job_attempts(current)".to_owned(),
            Self::NextAttemptRow(_) => "job_attempts(attempt+1) (extra)".to_owned(),
            Self::LegacyRunningEvent(_) => "legacy STAGE_CHANGED(running)".to_owned(),
            Self::MarkerAndLegacy(_, _) => {
                "marker and event on opposite sides of renewal".to_owned()
            }
            Self::RunningStart(source, _) => match source {
                StartSource::DirectMarker => {
                    "DIRECT running attempt execution_started_persisted_at"
                }
                StartSource::PrestartMarker => {
                    "WORKER_PRESTART running attempt execution_started_persisted_at"
                }
                StartSource::DirectMarkerAndEvent => "DIRECT running marker and event",
                StartSource::PrestartMarkerAndEvent => "WORKER_PRESTART running marker and event",
                StartSource::DirectLegacyEvent => "DIRECT legacy running event occurred_at",
            }
            .to_owned(),
            Self::LaterRunExhausted => "run_number+exhausted attempt (pair)".to_owned(),
            Self::CanceledWithQuiescence => "canceled lease".to_owned(),
            Self::LaterRunMissingAttempt => "run_number+attempt_row (pair)".to_owned(),
            Self::LaterRun => "run_number".to_owned(),
            Self::LaterRunMalformedClaim => "run_number+worker_id (pair)".to_owned(),
            Self::PreviousRunCaller | Self::PreviousAttemptCaller | Self::PreviousClaimCaller => {
                "presented lease identity".to_owned()
            }
            Self::LaterPrestartRelease => "attempt+origin (pair)".to_owned(),
            Self::Stage(_) => "stage".to_owned(),
        }
    }

    pub fn value_label(self) -> String {
        match self {
            Self::MarkerAndLegacy(origin, order) => format!("{origin:?} {order:?}"),
            Self::Status(status) => status.sql().to_owned(),
            Self::Attempt(value) | Self::RetryShapedAttempt(value) => value.label().to_owned(),
            Self::ZeroAttemptWithoutAttemptRow => "0, row absent".to_owned(),
            Self::Timestamp(_, value) => value.label().to_owned(),
            Self::WorkerId(owner) => owner.label().to_owned(),
            Self::AttemptRow(class) | Self::NextAttemptRow(class) => class.label().to_owned(),
            Self::ExpiredRelease(class, event) => format!("{class:?}, {event:?}"),
            Self::LegacyRunningEvent(event) => event.label().to_owned(),
            Self::LaterRunExhausted => "2, max".to_owned(),
            Self::CanceledWithQuiescence => "retained quiescence deadline".to_owned(),
            Self::LaterRunMissingAttempt => "2, row absent".to_owned(),
            Self::LaterRun => "2".to_owned(),
            Self::LaterRunMalformedClaim => "2, unexpected owner".to_owned(),
            Self::PreviousRunCaller => "prior run, same attempt and owner".to_owned(),
            Self::PreviousAttemptCaller => "prior attempt, same run and owner".to_owned(),
            Self::PreviousClaimCaller => "prior claim, same run, attempt and owner".to_owned(),
            Self::LaterPrestartRelease => "2, WORKER_PRESTART unstarted".to_owned(),
            Self::RunningStart(_, time) => time.sql().to_owned(),
            Self::Stage(stage) => stage.sql().to_owned(),
        }
    }
}

/// The deterministic factor domain for one entry point.
pub fn factors_for(entry: EntryPoint) -> Vec<Factor> {
    let mut factors: Vec<Factor> = StatusClass::ALL.into_iter().map(Factor::Status).collect();
    factors.extend([Factor::LaterRun, Factor::CanceledWithQuiescence]);
    factors.extend(AttemptValue::ALL.into_iter().map(Factor::Attempt));
    match entry {
        EntryPoint::Claim(..) => {
            factors.push(Factor::LaterRunMalformedClaim);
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
    if matches!(entry, EntryPoint::Reaper(_) | EntryPoint::ReleaseUnstarted) {
        factors.extend([
            Factor::LaterRunMissingAttempt,
            Factor::MarkerAndLegacy(ClaimEntry::Direct, MarkerOrder::MarkerFirst),
            Factor::MarkerAndLegacy(ClaimEntry::Direct, MarkerOrder::EventFirst),
            Factor::MarkerAndLegacy(ClaimEntry::Prestart, MarkerOrder::MarkerFirst),
            Factor::MarkerAndLegacy(ClaimEntry::Prestart, MarkerOrder::EventFirst),
        ]);
        for source in [
            StartSource::DirectMarker,
            StartSource::PrestartMarker,
            StartSource::DirectMarkerAndEvent,
            StartSource::PrestartMarkerAndEvent,
            StartSource::DirectLegacyEvent,
        ] {
            factors.extend(StartTime::ALL.map(|time| Factor::RunningStart(source, time)));
        }
    }
    if matches!(entry, EntryPoint::Reaper(_)) {
        factors.extend([Factor::LaterPrestartRelease, Factor::LaterRunExhausted]);
    }
    if entry == EntryPoint::ReleaseUnstarted {
        factors.extend([
            Factor::ExpiredRelease(AttemptRowClass::Absent, LegacyEventClass::Absent),
            Factor::ExpiredRelease(
                AttemptRowClass::PrestartUnstarted,
                LegacyEventClass::Present(StartTime::Past),
            ),
            Factor::ExpiredRelease(
                AttemptRowClass::PrestartStarted(StartTime::BeyondChrono),
                LegacyEventClass::Absent,
            ),
        ]);
    }
    if matches!(entry, EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat) {
        factors.extend([
            Factor::PreviousRunCaller,
            Factor::PreviousAttemptCaller,
            Factor::PreviousClaimCaller,
        ]);
    }
    factors.extend(StageClass::ALL.into_iter().map(Factor::Stage));
    factors
}

/// Why a handled-status row is outside its entry point's documented
/// eligibility. Single-row calls also match the presented owner and attempt phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ineligibility {
    /// Claim: `next_run_at` is a finite future instant
    /// (`claim_ids.sql`: `jq.next_run_at <= now()`).
    NotDue,
    /// Reaper: the lease has not expired
    /// (`reaper.rs` lookup: `jq.lease_expires_at < now()`).
    LeaseLive,
    OwnerMismatch,
    PriorIdentity,
    StartedOrDirectAttempt,
    LeaseExpired,
    AttemptAboveBudget,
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
            | TimestampClass::Renewed
            | TimestampClass::AfterRenewal
            | TimestampClass::Past
            | TimestampClass::Infinity
            | TimestampClass::NegativeInfinity
            | TimestampClass::BeyondChrono => RowScope::Candidate,
        },
        (EntryPoint::Reaper(_), StatusClass::Leased) => match spec.lease_expires_at {
            TimestampClass::Future => RowScope::NotEligible(Ineligibility::LeaseLive),
            _ => RowScope::Candidate,
        },
        (EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat, StatusClass::Leased)
            if !matches!(spec.worker_id, OwnerClass::Caller) =>
        {
            RowScope::NotEligible(Ineligibility::OwnerMismatch)
        }
        (EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat, StatusClass::Leased)
            if matches!(
                spec.lease_expires_at,
                TimestampClass::Past
                    | TimestampClass::Renewed
                    | TimestampClass::AfterRenewal
                    | TimestampClass::NegativeInfinity
                    | TimestampClass::Null
            ) =>
        {
            RowScope::NotEligible(Ineligibility::LeaseExpired)
        }
        (EntryPoint::Heartbeat, StatusClass::Leased) if spec.attempt > spec.max_attempts => {
            RowScope::NotEligible(Ineligibility::AttemptAboveBudget)
        }
        (EntryPoint::ReleaseUnstarted, StatusClass::Leased)
            if matches!(
                spec.attempt_row.class,
                AttemptRowClass::DirectUnstarted
                    | AttemptRowClass::DirectStarted(_)
                    | AttemptRowClass::PrestartStarted(_)
            ) =>
        {
            RowScope::NotEligible(Ineligibility::StartedOrDirectAttempt)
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
