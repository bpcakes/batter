use runledger_core::jobs::{JobStage, JobTypeName, WorkflowStepExecutionKind};
use sqlx::types::Uuid;

use crate::{DbTx, Error, Result};

use super::super::row_decode::{
    parse_job_stage, parse_job_type_name, parse_workflow_step_execution_kind,
};
use super::errors::{workflow_internal_state_error, workflow_release_conflict_error};
use super::locking::{WorkflowRunRowLock, try_lock_workflow_run_release_shared_tx};

#[derive(Clone, Debug)]
pub(in crate::jobs::workflows) struct StepReleaseCandidate {
    id: Uuid,
    workflow_run_id: Uuid,
    organization_id: Option<Uuid>,
    payload: serde_json::Value,
    stored_execution: StoredStepReleaseExecution,
}

#[derive(Clone, Debug)]
enum StoredStepReleaseExecution {
    Job {
        job_type: Option<JobTypeName>,
        priority: Option<i32>,
        max_attempts: Option<i32>,
        timeout_seconds: Option<i32>,
        stage: Option<JobStage>,
        execution_resource_key: Option<String>,
    },
    External,
}

#[derive(Debug)]
enum ReleasableStepExecution<'candidate> {
    Job(JobReleaseSpec<'candidate>),
    External,
}

#[derive(Debug)]
struct JobReleaseSpec<'candidate> {
    job_type: &'candidate JobTypeName,
    priority: i32,
    max_attempts: i32,
    timeout_seconds: i32,
    stage: JobStage,
    execution_resource_key: Option<&'candidate str>,
}

pub(super) struct StepReleaseRow {
    pub(super) id: Uuid,
    pub(super) workflow_run_id: Uuid,
    pub(super) execution_kind: String,
    pub(super) job_type: Option<String>,
    pub(super) organization_id: Option<Uuid>,
    pub(super) payload: serde_json::Value,
    pub(super) priority: Option<i32>,
    pub(super) max_attempts: Option<i32>,
    pub(super) timeout_seconds: Option<i32>,
    pub(super) stage: Option<String>,
    pub(super) execution_resource_key: Option<String>,
}

// SQLx gives the append and terminal queries distinct anonymous rows with extra counter fields.
macro_rules! step_release_row {
    ($row:ident) => {
        $crate::jobs::workflows::release::StepReleaseRow {
            id: $row.id,
            workflow_run_id: $row.workflow_run_id,
            execution_kind: $row.execution_kind,
            job_type: $row.job_type,
            organization_id: $row.organization_id,
            payload: $row.payload,
            priority: $row.priority,
            max_attempts: $row.max_attempts,
            timeout_seconds: $row.timeout_seconds,
            stage: $row.stage,
            execution_resource_key: $row.execution_resource_key,
        }
    };
}

pub(super) use step_release_row;

impl StepReleaseRow {
    pub(super) fn into_candidate(self) -> Result<StepReleaseCandidate> {
        let kind = parse_workflow_step_execution_kind(self.execution_kind)?;
        let job_type = self.job_type.map(parse_job_type_name).transpose()?;
        let stage = self.stage.map(parse_job_stage).transpose()?;
        let stored_execution = match kind {
            WorkflowStepExecutionKind::Job => StoredStepReleaseExecution::Job {
                job_type,
                priority: self.priority,
                max_attempts: self.max_attempts,
                timeout_seconds: self.timeout_seconds,
                stage,
                execution_resource_key: self.execution_resource_key,
            },
            WorkflowStepExecutionKind::External => StoredStepReleaseExecution::External,
        };

        Ok(StepReleaseCandidate {
            id: self.id,
            workflow_run_id: self.workflow_run_id,
            organization_id: self.organization_id,
            payload: self.payload,
            stored_execution,
        })
    }
}

impl StepReleaseCandidate {
    #[must_use]
    pub(in crate::jobs::workflows) fn id(&self) -> Uuid {
        self.id
    }

    fn releasable_execution(&self) -> Result<ReleasableStepExecution<'_>> {
        match &self.stored_execution {
            StoredStepReleaseExecution::Job {
                job_type,
                priority,
                max_attempts,
                timeout_seconds,
                stage,
                execution_resource_key,
            } => Ok(ReleasableStepExecution::Job(JobReleaseSpec {
                job_type: required(job_type.as_ref(), "job_type")?,
                priority: required(*priority, "priority")?,
                max_attempts: required(*max_attempts, "max_attempts")?,
                timeout_seconds: required(*timeout_seconds, "timeout_seconds")?,
                stage: required(*stage, "stage")?,
                execution_resource_key: execution_resource_key.as_deref(),
            })),
            StoredStepReleaseExecution::External => Ok(ReleasableStepExecution::External),
        }
    }
}

fn required<T>(value: Option<T>, field: &'static str) -> Result<T> {
    value.ok_or_else(|| {
        workflow_internal_state_error(format!("job workflow step release is missing {field}"))
    })
}

pub(crate) async fn enqueue_root_steps_tx(
    tx: &mut DbTx<'_>,
    run_lock: &WorkflowRunRowLock,
) -> Result<()> {
    let workflow_run_id = run_lock.workflow_run_id();
    let rows = sqlx::query_as!(
        StepReleaseRow,
        "SELECT
            id,
            workflow_run_id,
            execution_kind::text AS \"execution_kind!\",
            job_type,
            organization_id,
            payload,
            priority,
            max_attempts,
            timeout_seconds,
            stage,
            execution_resource_key
         FROM workflow_steps
         WHERE workflow_run_id = $1
           AND status = 'BLOCKED'
           AND dependency_count_pending = 0
         ORDER BY created_at ASC
         FOR UPDATE",
        workflow_run_id,
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("lookup root workflow steps for enqueue", error)
    })?;

    for row in rows {
        let candidate = row.into_candidate()?;
        release_candidate_step_tx(tx, run_lock, &candidate).await?;
    }

    Ok(())
}

pub(in crate::jobs::workflows) async fn release_candidate_step_tx(
    tx: &mut DbTx<'_>,
    run_lock: &WorkflowRunRowLock,
    candidate: &StepReleaseCandidate,
) -> Result<()> {
    if candidate.workflow_run_id != run_lock.workflow_run_id() {
        return Err(workflow_internal_state_error(format!(
            "workflow step {} belongs to run {}, but release holds run {}",
            candidate.id,
            candidate.workflow_run_id,
            run_lock.workflow_run_id(),
        )));
    }
    // Callers hold the workflow-run row FOR UPDATE (run_lock) and then the
    // candidate workflow-step rows FOR UPDATE. If cancel already owns the
    // exclusive advisory lock, append/external callers must roll back rather
    // than committing consumed dependency counters without a matching
    // release/cancel sweep. Job terminal completion waits on the blocking
    // shared lock before it gets here, so this try-lock succeeds reentrantly on
    // that connection. Root enqueue also reaches this path, but a just-inserted
    // workflow run is not externally visible before commit, so the lock is
    // expected to be uncontended there.
    if !try_lock_workflow_run_release_shared_tx(tx, candidate.workflow_run_id).await? {
        return Err(workflow_release_conflict_error(candidate.workflow_run_id));
    }

    if !workflow_run_allows_step_release_tx(tx, run_lock).await? {
        // This also covers reentrant calls from cancellation: PostgreSQL
        // advisory locks are reentrant for a backend, then the canceled run
        // status rejects release here.
        return Ok(());
    }

    // Preserve the release protocol's error precedence: malformed persisted
    // job shapes are reported only after the advisory-lock and run-state gates.
    match candidate.releasable_execution()? {
        ReleasableStepExecution::Job(job) => release_job_step_tx(tx, candidate, &job).await,
        ReleasableStepExecution::External => release_external_step_tx(tx, candidate).await,
    }
}

async fn release_job_step_tx(
    tx: &mut DbTx<'_>,
    candidate: &StepReleaseCandidate,
    job: &JobReleaseSpec<'_>,
) -> Result<()> {
    let row = sqlx::query!(
        "INSERT INTO job_queue (
                    job_type,
                    organization_id,
                    payload,
                    priority,
                    max_attempts,
                    timeout_seconds,
                    next_run_at,
                    stage,
                    execution_resource_key
                 )
                 VALUES ($1, $2, $3::jsonb, $4, $5, $6, now(), $7, $8)
                 RETURNING id, run_number",
        job.job_type.as_str(),
        candidate.organization_id,
        &candidate.payload,
        job.priority,
        job.max_attempts,
        job.timeout_seconds,
        job.stage.as_db_value(),
        job.execution_resource_key,
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("enqueue released workflow step job", error)
    })?;

    let job_id: Uuid = row.id;
    let run_number: i32 = row.run_number;

    mark_released_job_step_enqueued(tx, candidate.id, job_id).await?;
    insert_released_job_enqueue_event(tx, job, job_id, run_number).await
}

async fn mark_released_job_step_enqueued(
    tx: &mut DbTx<'_>,
    step_id: Uuid,
    job_id: Uuid,
) -> Result<()> {
    let updated = sqlx::query!(
        "UPDATE workflow_steps
                 SET status = 'ENQUEUED',
                     job_id = $2,
                     released_at = COALESCE(released_at, now()),
                     status_reason = NULL,
                     last_error_code = NULL,
                     last_error_message = NULL,
                     updated_at = now()
                 WHERE id = $1
                   AND status = 'BLOCKED'
                   AND job_id IS NULL
                   AND dependency_count_pending = 0
                   AND dependency_count_unsatisfied = 0",
        step_id,
        job_id,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("mark released workflow step as enqueued", error)
    })?
    .rows_affected();
    if updated != 1 {
        return Err(workflow_internal_state_error(
            "workflow step release preconditions were not met",
        ));
    }
    Ok(())
}

async fn insert_released_job_enqueue_event(
    tx: &mut DbTx<'_>,
    job: &JobReleaseSpec<'_>,
    job_id: Uuid,
    run_number: i32,
) -> Result<()> {
    sqlx::query!(
        "INSERT INTO job_events (
                    job_id,
                    run_number,
                    event_type,
                    stage,
                    payload
                 )
                 VALUES ($1, $2, 'ENQUEUED', $3, jsonb_build_object('job_type', $4::text))",
        job_id,
        run_number,
        job.stage.as_db_value(),
        job.job_type.as_str(),
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("insert released workflow step enqueue event", error)
    })?;
    Ok(())
}

async fn release_external_step_tx(
    tx: &mut DbTx<'_>,
    candidate: &StepReleaseCandidate,
) -> Result<()> {
    let updated = sqlx::query!(
        "UPDATE workflow_steps
                 SET status = 'WAITING_FOR_EXTERNAL',
                     job_id = NULL,
                     released_at = COALESCE(released_at, now()),
                     started_at = NULL,
                     finished_at = NULL,
                     status_reason = NULL,
                     last_error_code = NULL,
                     last_error_message = NULL,
                     updated_at = now()
                 WHERE id = $1
                   AND status = 'BLOCKED'
                   AND job_id IS NULL
                   AND dependency_count_pending = 0
                   AND dependency_count_unsatisfied = 0",
        candidate.id,
    )
    .execute(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context(
            "mark released workflow step as waiting for external completion",
            error,
        )
    })?
    .rows_affected();
    if updated != 1 {
        return Err(workflow_internal_state_error(
            "workflow step release preconditions were not met",
        ));
    }

    Ok(())
}

async fn workflow_run_allows_step_release_tx(
    tx: &mut DbTx<'_>,
    run_lock: &WorkflowRunRowLock,
) -> Result<bool> {
    let workflow_run_id = run_lock.workflow_run_id();
    // Release callers already hold this row FOR UPDATE (WorkflowRunRowLock), so
    // this FOR SHARE re-lock is granted immediately and the status read is
    // stable until the transaction ends. Never reach release without the run
    // row: two completions that each held only FOR SHARE here deadlocked when
    // both later upgraded to FOR UPDATE in status recompute.
    sqlx::query_scalar!(
        "SELECT status IN (
            'RUNNING'::workflow_run_status,
            'WAITING_FOR_EXTERNAL'::workflow_run_status
         ) AS \"allows_release!\"
         FROM workflow_runs
         WHERE id = $1
         FOR SHARE",
        workflow_run_id,
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| {
        Error::from_query_sqlx_with_context("check workflow run allows step release", error)
    })
}

#[cfg(test)]
mod tests {
    use runledger_core::jobs::JobStage;
    use serde_json::json;
    use sqlx::types::Uuid;

    use crate::{Error, QueryErrorCategory};

    use super::{JobReleaseSpec, ReleasableStepExecution, StepReleaseRow};

    fn job_release_row() -> StepReleaseRow {
        StepReleaseRow {
            id: Uuid::nil(),
            workflow_run_id: Uuid::now_v7(),
            execution_kind: "JOB".into(),
            job_type: Some("jobs.test.release".into()),
            organization_id: Some(Uuid::now_v7()),
            payload: json!({"release": "candidate"}),
            priority: Some(42),
            max_attempts: Some(3),
            timeout_seconds: Some(60),
            stage: Some("queued".into()),
            execution_resource_key: Some("provider-account:release".to_owned()),
        }
    }

    fn assert_job_release_shape_error(row: StepReleaseRow, expected_message: &str) {
        let candidate = row.into_candidate().expect("valid release row");
        let result = candidate.releasable_execution();
        let Err(Error::QueryError(error)) = result else {
            panic!("expected malformed job release shape to return an internal state error");
        };
        assert_eq!(error.category(), QueryErrorCategory::Internal);
        assert_eq!(error.code(), "workflow.internal_state");
        assert_eq!(error.internal_message(), expected_message);
    }

    #[test]
    fn release_candidate_converts_complete_job_shape_into_release_spec() {
        let row = job_release_row();
        let workflow_run_id = row.workflow_run_id;
        let candidate = row.into_candidate().expect("valid release row");
        let execution = candidate
            .releasable_execution()
            .expect("complete job shape should decode");

        assert_eq!(candidate.id(), Uuid::nil());
        assert_eq!(candidate.workflow_run_id, workflow_run_id);
        match execution {
            ReleasableStepExecution::Job(JobReleaseSpec {
                job_type,
                priority,
                max_attempts,
                timeout_seconds,
                stage,
                execution_resource_key,
            }) => {
                assert_eq!(job_type.as_str(), "jobs.test.release");
                assert_eq!(priority, 42);
                assert_eq!(max_attempts, 3);
                assert_eq!(timeout_seconds, 60);
                assert_eq!(stage, JobStage::Queued);
                assert_eq!(execution_resource_key, Some("provider-account:release"));
            }
            ReleasableStepExecution::External => {
                panic!("complete job shape must retain job release settings")
            }
        }
    }

    #[test]
    fn release_candidate_converts_external_shape_without_job_release_settings() {
        let mut row = job_release_row();
        row.execution_kind = "EXTERNAL".into();
        row.job_type = None;
        row.priority = None;
        row.max_attempts = None;
        row.timeout_seconds = None;
        row.stage = None;
        row.execution_resource_key = None;

        let candidate = row.into_candidate().expect("valid release row");
        assert!(matches!(
            candidate
                .releasable_execution()
                .expect("external shape should decode"),
            ReleasableStepExecution::External
        ));
    }

    #[test]
    fn release_rows_validate_kind_then_type_then_stage_even_for_external_steps() {
        let mut row = job_release_row();
        row.execution_kind = "unknown".into();
        row.job_type = Some(" ".into());
        row.stage = Some("invalid".into());
        assert_invalid_row(row, "workflow.invalid_step_execution_kind");

        let mut row = job_release_row();
        row.execution_kind = "EXTERNAL".into();
        row.job_type = Some(" ".into());
        row.stage = Some("invalid".into());
        assert_invalid_row(row, "job.invalid_job_type");

        let mut row = job_release_row();
        row.execution_kind = "EXTERNAL".into();
        row.job_type = None;
        row.stage = Some("invalid".into());
        assert_invalid_row(row, "job.invalid_stage");
    }

    fn assert_invalid_row(row: StepReleaseRow, expected_code: &str) {
        let Err(Error::QueryError(error)) = row.into_candidate() else {
            panic!("expected a release decoding error");
        };
        assert_eq!(error.category(), QueryErrorCategory::Internal);
        assert_eq!(error.code(), expected_code);
    }

    #[test]
    fn release_candidate_preserves_job_shape_error_order() {
        let mut missing_job_type = job_release_row();
        missing_job_type.job_type = None;
        assert_job_release_shape_error(
            missing_job_type,
            "job workflow step release is missing job_type",
        );

        let mut missing_priority = job_release_row();
        missing_priority.priority = None;
        assert_job_release_shape_error(
            missing_priority,
            "job workflow step release is missing priority",
        );

        let mut missing_max_attempts = job_release_row();
        missing_max_attempts.max_attempts = None;
        assert_job_release_shape_error(
            missing_max_attempts,
            "job workflow step release is missing max_attempts",
        );

        let mut missing_timeout_seconds = job_release_row();
        missing_timeout_seconds.timeout_seconds = None;
        assert_job_release_shape_error(
            missing_timeout_seconds,
            "job workflow step release is missing timeout_seconds",
        );

        let mut missing_stage = job_release_row();
        missing_stage.stage = None;
        assert_job_release_shape_error(missing_stage, "job workflow step release is missing stage");
    }
}
