//! Bundled migration versions these tests refer to by name.

pub const ENQUEUE_REQUEST_CUTOVER_VERSION: i64 = 202605220001;
pub const V0_6_LATEST_MIGRATION_VERSION: i64 = 202606030001;
pub const REPLAY_METRICS_MIGRATION_VERSION: i64 = 202607190001;
pub const CONTINUATION_METRICS_VALIDATION_MIGRATION_VERSION: i64 = 202607250001;
pub const WORKFLOW_CONTINUATION_MIGRATION_VERSION: i64 = 202607280001;
pub const WORKFLOW_ACTIVE_CLAIMS_MIGRATION_VERSION: i64 = 202607280002;
pub const HANDLER_RETRY_AUDIT_MIGRATION_VERSION: i64 = 202607280003;
pub const JOB_EXECUTION_RESOURCES_MIGRATION_VERSION: i64 = 202607280004;
pub const WORKFLOW_RECOVERIES_MIGRATION_VERSION: i64 = 202607280005;
pub const JOB_ENQUEUE_INTENTS_MIGRATION_VERSION: i64 = 202608180001;
pub const CONTINUATION_METRICS_CTE_MIGRATION_VERSION: i64 = 202608230001;
pub const WORKFLOW_STEP_JOB_LINK_EXPAND_MIGRATION_VERSION: i64 = 202608240001;
pub const WORKFLOW_STEP_JOB_LINK_CONTRACT_MIGRATION_VERSION: i64 = 202608240002;
pub const JOB_SUMMARY_PAGINATION_MIGRATION_VERSION: i64 = 202609050001;
pub const JOB_CLAIM_GENERATION_MIGRATION_VERSION: i64 = 202611300001;
pub const REAPER_MIGRATIONS: [i64; 3] = [202612010001, 202612010002, 202612010003];
pub const COMPATIBILITY_FENCE_EXEMPT_MIGRATION_VERSIONS: &[i64] = &[
    // Adds replay lineage and a read-only metrics view without changing legacy writes.
    REPLAY_METRICS_MIGRATION_VERSION,
    // Replaces only the metrics view definition; queue storage is unchanged.
    CONTINUATION_METRICS_VALIDATION_MIGRATION_VERSION,
    // Adds opt-in columns and constraints whose defaults preserve legacy behavior.
    WORKFLOW_CONTINUATION_MIGRATION_VERSION,
    // Adds a claim table that is unused until the coordinated enqueue API is called.
    WORKFLOW_ACTIVE_CLAIMS_MIGRATION_VERSION,
    // Adds nullable retry-audit columns that legacy writers leave empty.
    HANDLER_RETRY_AUDIT_MIGRATION_VERSION,
    // Adds nullable resource columns; legacy leasing remains compatible until
    // an application opts a row into resource coordination.
    JOB_EXECUTION_RESOURCES_MIGRATION_VERSION,
    // Adds recovery lineage and snapshots that legacy writers never invoke.
    WORKFLOW_RECOVERIES_MIGRATION_VERSION,
    // Adds an opt-in intent table that older workers and non-retention writers
    // ignore. Promoted rows deliberately fence linked-job deletion, so rollout
    // must order application retention as documented by the public API.
    JOB_ENQUEUE_INTENTS_MIGRATION_VERSION,
    // Refactors only the continuation metrics view query; its columns and
    // result semantics are unchanged.
    CONTINUATION_METRICS_CTE_MIGRATION_VERSION,
    // Keeps the legacy reciprocal column as a trigger-maintained projection so
    // old and new binaries can coexist before the fenced contract migration.
    WORKFLOW_STEP_JOB_LINK_EXPAND_MIGRATION_VERSION,
    JOB_SUMMARY_PAGINATION_MIGRATION_VERSION, // Additive pagination indexes.
    // Adds a defaulted column and a trigger that advances it for every writer.
    // Binaries that predate it start, claim and settle jobs on this schema.
    JOB_CLAIM_GENERATION_MIGRATION_VERSION,
    REAPER_MIGRATIONS[0],
    REAPER_MIGRATIONS[1],
    REAPER_MIGRATIONS[2],
];
