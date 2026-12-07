use batter_sqlx::verification::ObjectPrivilege;

/// Independently selectable native Runlimit storage operation group for grant fragments.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum RunlimitOperation {
    /// Fixed-window admission (`PostgresLimiter::check`, `PostgresLimiter::check_all`).
    FixedWindowAdmission,
    /// Bounded expiry deletion for fixed-window counters (`PostgresLimiter::cleanup_expired`).
    FixedWindowExpiryCleanup,
    /// GCRA admission (`PostgresGcraLimiter::check`, `PostgresGcraLimiter::check_all`).
    GcraAdmission,
    /// Bounded expiry deletion for GCRA counters (`PostgresGcraLimiter::cleanup_expired`),
    /// separable like [`Self::FixedWindowExpiryCleanup`].
    GcraExpiryCleanup,
    /// Attempt admission, settlement, transactional seam (`claim_in`, `finish_in`,
    /// `complete_in`), and internal expiry deletion triggered by `admit`.
    AuthenticationAttempts,
}

pub(super) struct Requirement {
    pub(super) relation: &'static str,
    pub(super) relation_privileges: &'static [ObjectPrivilege],
    pub(super) select: &'static [&'static str],
    pub(super) insert: &'static [&'static str],
    pub(super) update: &'static [&'static str],
}

const FIXED_WINDOWS: &str = "runlimit_fixed_windows";
const CAPACITY_SHARDS: &str = "runlimit_capacity_shards";
const GCRA: &str = "runlimit_gcra";
const GCRA_SHARDS: &str = "runlimit_gcra_shards";
const ATTEMPTS: &str = "runlimit_attempts";

pub(super) const fn requirements(operation: RunlimitOperation) -> &'static [Requirement] {
    match operation {
        RunlimitOperation::FixedWindowAdmission => FIXED_WINDOW_ADMISSION,
        RunlimitOperation::FixedWindowExpiryCleanup => FIXED_WINDOW_EXPIRY_CLEANUP,
        RunlimitOperation::GcraAdmission => GCRA_ADMISSION,
        RunlimitOperation::GcraExpiryCleanup => GCRA_EXPIRY_CLEANUP,
        RunlimitOperation::AuthenticationAttempts => AUTHENTICATION_ATTEMPTS,
    }
}

const FIXED_WINDOW_ADMISSION: &[Requirement] = &[
    Requirement {
        relation: FIXED_WINDOWS,
        relation_privileges: &[],
        // The admission upsert arbitrates on the counter key and reads
        // every column it refreshes through `EXCLUDED`, which
        // PostgreSQL treats as reading the target relation's columns. The
        // generated `capacity_shard` is read from the caller's own shard input
        // and from the capacity ledger, never from this relation, so admission
        // alone does not select it.
        select: &[
            "config_fingerprint",
            "policy_id",
            "scope_id",
            "subject_key",
            "used",
            "window_expires_at",
            "window_started_at",
        ],
        insert: &[
            "config_fingerprint",
            "policy_id",
            "scope_id",
            "subject_key",
            "used",
            "window_expires_at",
            "window_started_at",
        ],
        update: &[
            "policy_id",
            "scope_id",
            "used",
            "window_expires_at",
            "window_started_at",
        ],
    },
    Requirement {
        relation: CAPACITY_SHARDS,
        relation_privileges: &[],
        select: &["capacity_shard", "row_count"],
        insert: &[],
        update: &["capacity_shard"],
    },
];

const FIXED_WINDOW_EXPIRY_CLEANUP: &[Requirement] = &[
    Requirement {
        relation: FIXED_WINDOWS,
        // The bounded delete identifies its victims by primary key, so it reads
        // only the key, the expiry it orders by and the shard it locks. It never
        // reads a system column, which would need relation-level SELECT, so the
        // counters' usage and policy and scope metadata stay unreadable.
        relation_privileges: &[ObjectPrivilege::Delete],
        select: &[
            "capacity_shard",
            "config_fingerprint",
            "subject_key",
            "window_expires_at",
        ],
        insert: &[],
        update: &["window_expires_at"],
    },
    Requirement {
        relation: CAPACITY_SHARDS,
        relation_privileges: &[],
        select: &["capacity_shard"],
        insert: &[],
        update: &["capacity_shard"],
    },
];

const GCRA_ADMISSION: &[Requirement] = &[
    Requirement {
        relation: GCRA_SHARDS,
        relation_privileges: &[],
        select: &["capacity_shard", "observed_at_ms", "row_count"],
        insert: &[],
        update: &["observed_at_ms"],
    },
    Requirement {
        relation: GCRA,
        relation_privileges: &[],
        select: &[
            "config_fingerprint",
            "expires_at_ms",
            "subject_key",
            "tat_scaled",
        ],
        insert: &[
            "config_fingerprint",
            "expires_at_ms",
            "subject_key",
            "tat_scaled",
        ],
        update: &["expires_at_ms", "tat_scaled"],
    },
];

const GCRA_EXPIRY_CLEANUP: &[Requirement] = &[
    Requirement {
        relation: GCRA_SHARDS,
        relation_privileges: &[],
        select: &["capacity_shard", "observed_at_ms"],
        insert: &[],
        update: &["observed_at_ms"],
    },
    Requirement {
        relation: GCRA,
        relation_privileges: &[ObjectPrivilege::Delete],
        select: &[
            "capacity_shard",
            "config_fingerprint",
            "expires_at_ms",
            "subject_key",
        ],
        insert: &[],
        update: &[],
    },
];

const AUTHENTICATION_ATTEMPTS: &[Requirement] = &[Requirement {
    relation: ATTEMPTS,
    relation_privileges: &[ObjectPrivilege::Delete],
    select: &[
        "capacity_shard",
        "capacity_slot",
        "config_fingerprint",
        "failures",
        "last_failure_ms",
        "lease_token",
        "lease_until_ms",
        "quiet_ms",
        "retry_at_ms",
        "subject_key",
    ],
    insert: &[
        "capacity_slot",
        "config_fingerprint",
        "failures",
        "last_failure_ms",
        "lease_token",
        "lease_until_ms",
        "quiet_ms",
        "retry_at_ms",
        "subject_key",
    ],
    update: &[
        "failures",
        "last_failure_ms",
        "lease_token",
        "lease_until_ms",
        "retry_at_ms",
    ],
}];
