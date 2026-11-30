//! Persisted value classes written directly with SQL by the row-shape harness.
//!
//! Every class is an exhaustive enum whose SQL text is fixed, so a cell is a
//! deterministic literal row with no randomness and no dynamic SQL.

/// Finite past instant used for due, expired and started columns.
pub const PAST: &str = "2001-02-03 04:05:06+00";
/// Finite future instant used for live leases and not-yet-due rows.
pub const FUTURE: &str = "2100-01-01 00:00:00+00";
/// Finite PostgreSQL timestamp beyond chrono's maximum year (+262142).
pub const BEYOND_CHRONO: &str = "270000-01-01 00:00:00+00";
/// Both companion expiry orders follow its claim and last heartbeat.
pub const HEALTHY_STARTED: &str = "1999-01-01 00:00:00+00";
pub const HEALTHY_FIRST_EXPIRY: &str = "2000-01-01 00:00:00+00";
/// Expired lease of the reaper's healthy companion in probe cells; later than a finite past
/// odd expiry, but earlier than NULL or infinity under ascending expiry order.
pub const HEALTHY_EXPIRY: &str = "2005-06-07 08:09:10+00";

pub const MAX_ATTEMPTS: i32 = 3;
pub const CALLER: &str = "owner-a";
pub const OTHER_OWNER: &str = "owner-z";
pub const HEALTHY_OWNER: &str = "owner-h";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusClass {
    Pending,
    Leased,
    Succeeded,
    DeadLettered,
    Canceled,
}

impl StatusClass {
    pub const ALL: [Self; 5] = [
        Self::Pending,
        Self::Leased,
        Self::Succeeded,
        Self::DeadLettered,
        Self::Canceled,
    ];

    pub const fn sql(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Leased => "LEASED",
            Self::Succeeded => "SUCCEEDED",
            Self::DeadLettered => "DEAD_LETTERED",
            Self::Canceled => "CANCELED",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimestampClass {
    Null,
    Past,
    Renewed,
    AfterRenewal,
    Future,
    Infinity,
    NegativeInfinity,
    BeyondChrono,
}

impl TimestampClass {
    pub const ALL: [Self; 6] = [
        Self::Null,
        Self::Past,
        Self::Future,
        Self::Infinity,
        Self::NegativeInfinity,
        Self::BeyondChrono,
    ];

    pub const fn sql(self) -> Option<&'static str> {
        match self {
            Self::Null => None,
            Self::Past => Some(PAST),
            Self::Renewed => Some("2001-02-03 04:05:09+00"),
            Self::AfterRenewal => Some("2001-02-03 04:05:11+00"),
            Self::Future => Some(FUTURE),
            Self::Infinity => Some("infinity"),
            Self::NegativeInfinity => Some("-infinity"),
            Self::BeyondChrono => Some(BEYOND_CHRONO),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Past => "finite past",
            Self::Renewed => "past renewal",
            Self::AfterRenewal => "after renewal",
            Self::Future => "finite future",
            Self::Infinity => "'infinity'",
            Self::NegativeInfinity => "'-infinity'",
            Self::BeyondChrono => "year 270000",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::enum_variant_names,
    reason = "variants mirror the persisted job_queue timestamp column names"
)]
pub enum TimestampField {
    NextRunAt,
    LeaseExpiresAt,
    LastHeartbeatAt,
    StartedAt,
    FinishedAt,
}

impl TimestampField {
    pub const ALL: [Self; 5] = [
        Self::NextRunAt,
        Self::LeaseExpiresAt,
        Self::LastHeartbeatAt,
        Self::StartedAt,
        Self::FinishedAt,
    ];

    pub const fn column(self) -> &'static str {
        match self {
            Self::NextRunAt => "next_run_at",
            Self::LeaseExpiresAt => "lease_expires_at",
            Self::LastHeartbeatAt => "last_heartbeat_at",
            Self::StartedAt => "started_at",
            Self::FinishedAt => "finished_at",
        }
    }
}

/// Persisted `job_queue.worker_id` class. `Caller` is the owner every
/// single-row call presents; it is a base value, not a factor value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnerClass {
    Null,
    Empty,
    Spaces,
    /// Extra class: PostgreSQL `trim()` strips only spaces, so a tab passes
    /// `chk_job_queue_worker_id_not_blank`.
    Tab,
    Caller,
    Other,
}

impl OwnerClass {
    pub const DOMAIN: [Self; 5] = [
        Self::Null,
        Self::Empty,
        Self::Spaces,
        Self::Tab,
        Self::Other,
    ];

    pub const fn sql(self) -> Option<&'static str> {
        match self {
            Self::Null => None,
            Self::Empty => Some(""),
            Self::Spaces => Some("   "),
            Self::Tab => Some("\t"),
            Self::Caller => Some(CALLER),
            Self::Other => Some(OTHER_OWNER),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Empty => "''",
            Self::Spaces => "'   '",
            Self::Tab => "E'\\t' (extra)",
            Self::Caller => "caller owner",
            Self::Other => "different valid owner",
        }
    }
}

/// Non-null timestamps carried by an attempt start or a legacy running event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartTime {
    BeforeLastHeartbeat,
    AfterLastHeartbeat,
    AfterRenewal,
    Past,
    Infinity,
    NegativeInfinity,
    BeyondChrono,
}

impl StartTime {
    pub const ALL: [Self; 6] = [
        Self::AfterLastHeartbeat,
        Self::BeforeLastHeartbeat,
        Self::Past,
        Self::Infinity,
        Self::NegativeInfinity,
        Self::BeyondChrono,
    ];

    pub const fn sql(self) -> &'static str {
        match self {
            Self::AfterRenewal => "2001-02-03 04:05:10+00",
            Self::BeforeLastHeartbeat => "2001-02-03 04:05:08+00",
            Self::AfterLastHeartbeat => "2001-02-03 04:05:07+00",
            Self::Past => PAST,
            Self::Infinity => "infinity",
            Self::NegativeInfinity => "-infinity",
            Self::BeyondChrono => BEYOND_CHRONO,
        }
    }
}

/// The `job_attempts` row persisted for one attempt number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptRowClass {
    Absent,
    DirectUnstarted,
    DirectStarted(StartTime),
    PrestartUnstarted,
    PrestartStarted(StartTime),
}

impl AttemptRowClass {
    pub const ALL: [Self; 5] = [
        Self::Absent,
        Self::DirectUnstarted,
        Self::DirectStarted(StartTime::Past),
        Self::PrestartUnstarted,
        Self::PrestartStarted(StartTime::Past),
    ];
    pub const PRESENT: [Self; 4] = [
        Self::DirectUnstarted,
        Self::DirectStarted(StartTime::Past),
        Self::PrestartUnstarted,
        Self::PrestartStarted(StartTime::Past),
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::DirectUnstarted => "DIRECT unstarted",
            Self::DirectStarted(_) => "DIRECT started",
            Self::PrestartUnstarted => "WORKER_PRESTART unstarted",
            Self::PrestartStarted(_) => "WORKER_PRESTART started",
        }
    }
}

/// Which attempt number a persisted `job_attempts` row is keyed on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptRowKey {
    /// The row's persisted `job_queue.attempt`.
    Current,
    /// `job_queue.attempt + 1`, the attempt a claim would create.
    Next,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacyEventClass {
    Absent,
    Present(StartTime),
    Repeated { first: StartTime, later: StartTime },
}

impl LegacyEventClass {
    pub const fn first(self) -> Option<StartTime> {
        match self {
            Self::Absent => None,
            Self::Present(first) | Self::Repeated { first, .. } => Some(first),
        }
    }

    pub const ALL: [Self; 2] = [Self::Absent, Self::Present(StartTime::Past)];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Present(_) => "present",
            Self::Repeated { .. } => "repeated",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageClass {
    Queued,
    Scheduled,
    Running,
    Completed,
    Unknown,
}

impl StageClass {
    pub const ALL: [Self; 5] = [
        Self::Queued,
        Self::Scheduled,
        Self::Running,
        Self::Completed,
        Self::Unknown,
    ];

    pub const fn sql(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Scheduled => "scheduled",
            Self::Completed => "completed",
            Self::Unknown => "unknown",
        }
    }
}

/// `attempt` relative to `max_attempts`, including the two listed
/// `max_attempts = i32::MAX` pairs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptValue {
    MinusOne,
    Zero,
    One,
    MaxMinusOne,
    Max,
    MaxPlusOne,
    I32Max,
    PairI32MaxMinusOneOfI32Max,
    PairI32MaxOfI32Max,
}

impl AttemptValue {
    pub const ALL: [Self; 9] = [
        Self::MinusOne,
        Self::Zero,
        Self::One,
        Self::MaxMinusOne,
        Self::Max,
        Self::MaxPlusOne,
        Self::I32Max,
        Self::PairI32MaxMinusOneOfI32Max,
        Self::PairI32MaxOfI32Max,
    ];

    pub const fn attempt(self) -> i32 {
        match self {
            Self::MinusOne => -1,
            Self::Zero => 0,
            Self::One => 1,
            Self::MaxMinusOne => MAX_ATTEMPTS - 1,
            Self::Max => MAX_ATTEMPTS,
            Self::MaxPlusOne => MAX_ATTEMPTS + 1,
            Self::I32Max | Self::PairI32MaxOfI32Max => i32::MAX,
            Self::PairI32MaxMinusOneOfI32Max => i32::MAX - 1,
        }
    }

    pub const fn max_attempts(self) -> i32 {
        match self {
            Self::MinusOne
            | Self::Zero
            | Self::One
            | Self::MaxMinusOne
            | Self::Max
            | Self::MaxPlusOne
            | Self::I32Max => MAX_ATTEMPTS,
            Self::PairI32MaxMinusOneOfI32Max | Self::PairI32MaxOfI32Max => i32::MAX,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::MinusOne => "-1",
            Self::Zero => "0",
            Self::One => "1",
            Self::MaxMinusOne => "max-1",
            Self::Max => "max",
            Self::MaxPlusOne => "max+1",
            Self::I32Max => "i32::MAX",
            Self::PairI32MaxMinusOneOfI32Max => "i32::MAX-1 (max_attempts=i32::MAX)",
            Self::PairI32MaxOfI32Max => "i32::MAX (max_attempts=i32::MAX)",
        }
    }
}
