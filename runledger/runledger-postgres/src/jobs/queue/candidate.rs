use std::sync::{Arc, LazyLock};

use super::advance::JOB_QUEUE_COLUMNS_SQL;

const WORKFLOW_LINK: &str = "SELECT 1
                FROM workflow_steps ws
                WHERE ws.job_id = job_queue.id";

const LIVE_CANCELLATION: &str = "status = 'CANCELED'
                AND lease_expires_at IS NOT NULL
                AND lease_expires_at > clock_timestamp()";

#[derive(Clone, Copy)]
pub(in crate::jobs) enum CandidateRead {
    LockEligible,
    Classify,
}

pub(in crate::jobs) struct CandidateQueries {
    lock: Arc<str>,
    classify: Arc<str>,
}

impl CandidateQueries {
    fn new(extra_column: &str, expectation: &str, lease_guard: &str) -> Self {
        let classify = format!(
            "SELECT
            {JOB_QUEUE_COLUMNS_SQL},
            EXISTS (
                {WORKFLOW_LINK}
            ) AS workflow_managed,
            {extra_column}
         FROM job_queue
         WHERE id = $1
           AND organization_id IS NOT DISTINCT FROM $2::uuid"
        );
        // NO KEY UPDATE composes with keyed enqueue and replay lineage KEY SHARE
        // locks. Mismatch classification must leave rejected rows unlocked.
        let lock = format!(
            "{classify}
           AND {expectation}
           AND NOT EXISTS (
                {WORKFLOW_LINK}
           ){lease_guard}
         FOR NO KEY UPDATE"
        );
        Self {
            lock: lock.into(),
            classify: classify.into(),
        }
    }

    pub(in crate::jobs) fn sql(&self, read: CandidateRead) -> sqlx::AssertSqlSafe<Arc<str>> {
        let statement = match read {
            CandidateRead::LockEligible => &self.lock,
            CandidateRead::Classify => &self.classify,
        };
        sqlx::AssertSqlSafe(statement.clone())
    }
}

pub(in crate::jobs) static REQUEUE: LazyLock<CandidateQueries> = LazyLock::new(|| {
    CandidateQueries::new(
        &format!(
            "(
                {LIVE_CANCELLATION}
            ) AS canceled_lease_still_active"
        ),
        "status::text = $3::text
           AND run_number = $4::int4",
        &format!(
            "
           AND NOT (
                {LIVE_CANCELLATION}
           )"
        ),
    )
});

pub(in crate::jobs) static REPLAY: LazyLock<CandidateQueries> = LazyLock::new(|| {
    CandidateQueries::new(
        "execution_resource_key",
        "status = 'SUCCEEDED'
           AND run_number = $3::int4",
        "",
    )
});
