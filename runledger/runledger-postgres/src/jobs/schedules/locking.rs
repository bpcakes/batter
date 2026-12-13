use crate::{DbTx, Result};

use super::super::schedule_definition_guard::{CatalogLock, LockContext};
use super::super::transaction_settings::{PostgresTimeout, cap_local_statement_timeout_tx};

const SCHEDULE_EXACT_SYNC_LOCK_TIMEOUT: PostgresTimeout = PostgresTimeout::from_secs(5);
const SCHEDULE_EXACT_SYNC_STATEMENT_TIMEOUT: PostgresTimeout = PostgresTimeout::from_secs(30);
const SCHEDULE_DUE_CLAIM_LOCK_TIMEOUT: PostgresTimeout = PostgresTimeout::from_secs(1);

/// Locks the schedule table before exact sync in a dedicated transaction.
/// Caps lock acquisition at 5 seconds and statements at 30 seconds, preserving stricter limits.
/// The statement cap remains until the transaction ends. The lock cap is restored after acquisition.
///
/// # Errors
/// Returns an error if PostgreSQL rejects the timeout update or table lock.
pub async fn prepare_schedule_exact_sync_critical_section_tx(tx: &mut DbTx<'_>) -> Result<()> {
    cap_local_statement_timeout_tx(
        tx,
        SCHEDULE_EXACT_SYNC_STATEMENT_TIMEOUT,
        "set exact schedule sync statement timeout",
    )
    .await?;
    CatalogLock::SchedulesForWrite
        .acquire_tx(
            tx,
            SCHEDULE_EXACT_SYNC_LOCK_TIMEOUT,
            LockContext {
                cap: "set exact schedule sync lock timeout",
                acquire: "lock job schedules for exact schedule sync",
                restore: "restore exact schedule sync lock timeout",
            },
        )
        .await
}

pub(super) async fn lock_job_schedules_for_due_schedule_claim_tx(tx: &mut DbTx<'_>) -> Result<()> {
    // The scheduler cannot observe shutdown while the table lock is pending.
    CatalogLock::SchedulesForClaim
        .acquire_tx(
            tx,
            SCHEDULE_DUE_CLAIM_LOCK_TIMEOUT,
            LockContext {
                cap: "set due schedule claim lock timeout",
                acquire: "lock job schedules before claiming due schedules",
                restore: "restore due schedule claim lock timeout",
            },
        )
        .await
}
