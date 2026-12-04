use std::ops::Deref;

use runledger_core::jobs::JobStatus;

use crate::{Error, JobLeaseDecodeError, QueryError, Result};

use super::{JobAttemptNumber, JobLeaseIdentity, JobLeaseOwner, JobLeaseState, JobQueueRecord};

/// A job returned by a claim, together with the identity of that claim.
///
/// Each selected job must persist a lease for the requested worker with the
/// next attempt in its original run, and receive the corresponding attempt
/// and lease event. Each linked ENQUEUED or RUNNING workflow step
/// must also be updated to RUNNING. If a required write is missing or names a different claim, the
/// transaction rolls back the batch, including any execution-resource
/// reservations, and reports `job.claim_batch_mismatch`.
///
/// Before returning a batch, the claim transaction verifies that the status
/// trigger advanced each locked job’s persisted generation by one. A mismatch rolls
/// back the batch and reports `job.claim_generation_not_advanced`. A pending
/// row at the maximum generation is skipped before reserving a resource or
/// counting it toward the batch. Bounded queue-head inspection reports
/// `job.claim_generation_exhausted` for that row.
///
/// It dereferences to the claimed [`JobQueueRecord`]. Pass [`Self::identity`] to
/// the `_for_lease` lifecycle functions and to
/// [`release_unstarted_job_claim`](crate::jobs::release_unstarted_job_claim).
/// Reading the job again, for example with
/// [`get_job_by_id`](crate::jobs::get_job_by_id), returns a record without an
/// identity, so a stale task cannot pick up a newer claim's authority.
///
/// Migration: `claim_jobs`, `claim_jobs_for_types`, `claim_prestart_jobs` and
/// `claim_prestart_jobs_for_types` previously returned `Vec<JobQueueRecord>`.
/// Field and method reads are unchanged. Use [`Self::identity`] instead of
/// building an identity, and [`Self::into_record`] where an owned
/// `JobQueueRecord` is needed.
///
/// # Example
///
/// ```no_run
/// use runledger_postgres::DbPool;
/// use runledger_postgres::jobs::{
///     JobRunningUpdate, claim_prestart_jobs, complete_job_success_for_lease,
///     mark_job_running_for_lease,
/// };
///
/// # async fn example(pool: &DbPool) -> runledger_postgres::Result<()> {
/// for claimed in claim_prestart_jobs(pool, "worker-1", 30, 10).await? {
///     let lease = claimed.identity();
///     let resume = JobRunningUpdate {
///         progress_done: None,
///         progress_total: None,
///         checkpoint: claimed.checkpoint.as_ref(),
///     };
///     mark_job_running_for_lease(pool, lease, &resume).await?;
///     // Run the handler for `claimed.job_type` here.
///     complete_job_success_for_lease(pool, lease, None).await?;
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct ClaimedJob {
    record: JobQueueRecord,
    owner: JobLeaseOwner,
    attempt: JobAttemptNumber,
    claim_generation: i64,
}

impl ClaimedJob {
    /// Pairs a freshly claimed record with its claim generation, rejecting a
    /// record that is not `LEASED`. The lease fields are read here once, so
    /// [`Self::identity`] cannot fail.
    pub(in crate::jobs) fn from_claim(
        record: JobQueueRecord,
        claim_generation: i64,
    ) -> Result<Self> {
        let (owner, attempt) = match &record.lease {
            JobLeaseState::Leased { owner, attempt, .. } => (owner.clone(), *attempt),
            other => {
                return Err(Error::QueryError(QueryError::from_lease_decode_error(
                    JobLeaseDecodeError::UnexpectedStatus {
                        expected: JobStatus::Leased,
                        actual: other.status(),
                    },
                )));
            }
        };
        Ok(Self {
            record,
            owner,
            attempt,
            claim_generation,
        })
    }

    /// Edits the in-memory record, then revalidates it as a claim.
    #[cfg(feature = "test-support")]
    pub(in crate::jobs) fn edited(self, edit: impl FnOnce(&mut JobQueueRecord)) -> Result<Self> {
        let mut record = self.record;
        edit(&mut record);
        Self::from_claim(record, self.claim_generation)
    }

    /// The identity of this claim, required by every lifecycle write.
    #[must_use]
    pub fn identity(&self) -> JobLeaseIdentity<'_> {
        JobLeaseIdentity::from_claim(
            self.record.id,
            self.record.run_number,
            self.attempt.get(),
            self.owner.as_str(),
            self.claim_generation,
        )
    }

    /// The claimed job record.
    #[must_use]
    pub const fn record(&self) -> &JobQueueRecord {
        &self.record
    }

    /// Discards the claim's identity and returns the record alone.
    ///
    /// Without the identity this lease cannot be renewed, completed or
    /// released, so it stays leased until it expires.
    #[must_use]
    pub fn into_record(self) -> JobQueueRecord {
        self.record
    }
}

impl Deref for ClaimedJob {
    type Target = JobQueueRecord;

    fn deref(&self) -> &Self::Target {
        &self.record
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use runledger_core::jobs::{JobStage, JobTypeName};
    use serde_json::json;
    use sqlx::types::Uuid;

    use super::*;

    fn record(lease: JobLeaseState) -> JobQueueRecord {
        let now = Utc::now();
        JobQueueRecord {
            id: Uuid::from_u128(1),
            job_type: JobTypeName::from_static("jobs.test.claimed"),
            organization_id: None,
            payload: json!({}),
            priority: 100,
            run_number: 2,
            max_attempts: 3,
            timeout_seconds: 60,
            lease,
            stage: JobStage::Queued,
            progress_done: None,
            progress_total: None,
            progress_pct: None,
            checkpoint: None,
            output: None,
            idempotency_key: None,
            status_reason: None,
            last_error_code: None,
            last_error_message: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn a_leased_record_yields_the_identity_of_its_claim() {
        let now = Utc::now();
        let claimed = ClaimedJob::from_claim(
            record(JobLeaseState::Leased {
                reap_eligibility: crate::jobs::ReapEligibility::OnExpiry,
                owner: JobLeaseOwner::new("worker-1").expect("valid owner"),
                expiry: now,
                heartbeat: now,
                started_at: now,
                attempt: JobAttemptNumber::new(3).expect("valid attempt"),
            }),
            9,
        )
        .expect("leased record");

        assert_eq!(
            claimed.identity(),
            JobLeaseIdentity::from_claim(Uuid::from_u128(1), 2, 3, "worker-1", 9)
        );
    }

    #[test]
    fn a_record_that_is_not_leased_is_rejected() {
        let error = ClaimedJob::from_claim(
            record(JobLeaseState::Pending {
                next_run_at: Utc::now(),
                prior_attempt: None,
            }),
            1,
        )
        .expect_err("a pending record is not a claim");
        let Error::QueryError(error) = error else {
            panic!("expected a lease decode error, got {error:?}");
        };
        assert_eq!(
            error.lease_decode_error(),
            Some(JobLeaseDecodeError::UnexpectedStatus {
                expected: JobStatus::Leased,
                actual: JobStatus::Pending,
            })
        );
    }
}
