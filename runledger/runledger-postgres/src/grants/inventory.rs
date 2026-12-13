pub(super) const INTENTS: &str = "job_enqueue_intents";
pub(super) const QUEUE: &str = "job_queue";
pub(super) const ATTEMPTS: &str = "job_attempts";
pub(super) const EVENTS: &str = "job_events";
pub(super) const DEAD_LETTERS: &str = "job_dead_letters";
pub(super) const RESOURCE_CLAIMS: &str = "job_execution_resource_claims";
pub(super) const DEFINITIONS: &str = "job_definitions";
pub(super) const SCHEDULES: &str = "job_schedules";
pub(super) const WORKFLOW_STEPS: &str = "workflow_steps";
pub(super) const WORKFLOW_ACTIVE_CLAIMS: &str = "workflow_active_claims";
pub(super) const WORKFLOW_RUNS: &str = "workflow_runs";
pub(super) const SQLX_HISTORY: &str = "_sqlx_migrations";
pub(super) const RUNLEDGER_HISTORY: &str = "runledger_migration_history";

mod tables;

use batter_sqlx::verification::ObjectPrivilege;
use tables::{
    CATALOG_SYNC, DIRECT_JOB_EXECUTION, INTENT_PROMOTION, INTENT_RECONCILIATION, INTENT_SUBMISSION,
    SCHEDULED_DISPATCH, SCHEMA_SNAPSHOT,
};

/// Selectable native Runledger operation group for exact-role grant generation.
/// Excludes administrative, history-pruning, and arbitrary reader entrypoints.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum RunledgerOperation {
    /// Read-only snapshot of exact-scope intent, job, and definition metadata.
    /// Grants no payload, checkpoint, diagnostic, row-lock, or write privileges.
    IntentReconciliation,
    /// Transactional enqueue-intent recording and duplicate/conflict resolution.
    /// Excludes intent readers and `delete_promoted_job_enqueue_intents_before`.
    IntentSubmission,
    /// Covers `ensure_schema_compatible_after_idempotency_cutover` for `batter::runledger::verify_schema`.
    /// This read-only snapshot locks whole relations, so callers must select it explicitly.
    /// Applying migrations remains an owner operation.
    SchemaSnapshot,
    /// Direct-job execution grants for claims, heartbeat, progress, completion, retry and reaping.
    /// Excludes `INSERT` on `job_queue` and `reap_expired_leases_with_terminal_records`.
    DirectJobExecution,
    /// Durable intent promotion and enqueueing of promoted jobs.
    /// Excludes `delete_promoted_job_enqueue_intents_before` and job-linked intent pruning.
    IntentPromotion,
    /// Catalog synchronization for job definitions and schedules, including deactivation.
    /// Excludes `update_job_definition` and single-schedule active/next-fire mutations.
    CatalogSync,
    /// Scheduled dispatch of due direct jobs, fire recording, and materialized enqueues.
    /// Excludes `get_job_schedule_by_name` and [`Self::CatalogSync`] entrypoints.
    ScheduledDispatch,
}

pub(super) struct Requirement {
    pub(super) relation: &'static str,
    pub(super) relation_privileges: &'static [ObjectPrivilege],
    pub(super) select: &'static [&'static str],
    pub(super) insert: &'static [&'static str],
    pub(super) update: &'static [&'static str],
}

pub(super) const fn read_only(relation: &'static str) -> Requirement {
    Requirement {
        relation,
        relation_privileges: &[ObjectPrivilege::Select],
        select: &[],
        insert: &[],
        update: &[],
    }
}

pub(super) const fn requirements(operation: RunledgerOperation) -> &'static [Requirement] {
    match operation {
        RunledgerOperation::IntentReconciliation => INTENT_RECONCILIATION,
        RunledgerOperation::IntentSubmission => INTENT_SUBMISSION,
        RunledgerOperation::SchemaSnapshot => SCHEMA_SNAPSHOT,
        RunledgerOperation::DirectJobExecution => DIRECT_JOB_EXECUTION,
        RunledgerOperation::IntentPromotion => INTENT_PROMOTION,
        RunledgerOperation::CatalogSync => CATALOG_SYNC,
        RunledgerOperation::ScheduledDispatch => SCHEDULED_DISPATCH,
    }
}
