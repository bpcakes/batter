//! Explicit PostgreSQL 18 acceptance for cross-adapter exact-role grant
//! composition.

#[path = "grants_live/control_cases.rs"]
mod control_cases;
#[path = "grants_live/flags_cases.rs"]
mod flags_cases;
#[path = "grants_live/maintenance_cases.rs"]
mod maintenance_cases;
#[path = "grants_live/policy.rs"]
mod policy;
#[path = "grants_live/quota_cases.rs"]
mod quota_cases;
#[path = "grants_live/quota_cleanup.rs"]
mod quota_cleanup;
#[path = "grants_live/runledger_cases.rs"]
mod runledger_cases;
#[path = "grants_live/schema.rs"]
mod schema;
#[path = "grants_live/supervisor_cases.rs"]
mod supervisor_cases;
#[path = "grants_live/support.rs"]
mod support;
#[path = "grants_live/worker_cases.rs"]
mod worker_cases;
