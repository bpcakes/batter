use std::time::Duration;

use runledger_core::jobs::{
    JobType, JobTypeName, StepKey, WorkflowRunEnqueueBuilder, WorkflowStepEnqueue,
    WorkflowStepEnqueueBuilder, WorkflowType,
};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    WorkflowRunDbRecord, WorkflowRunMutationScope, cancel_workflow_run_tx, enqueue_workflow_run,
};
use runledger_test_support::{
    EphemeralDatabase, setup_ephemeral_pool_with_untracked_migrations as setup_ephemeral_pool,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use super::support::{external_step, register_job_definition};

pub(super) struct WorkflowCase {
    job_type: JobTypeName,
    workflow_type: String,
    payload: Value,
}

pub(super) async fn setup_case(
    name: &str,
    connections: u32,
) -> (DbPool, EphemeralDatabase, WorkflowCase) {
    let prefix = format!("workflow_{name}");
    let (pool, database) = setup_ephemeral_pool(&prefix, connections).await;
    let case = WorkflowCase {
        job_type: JobTypeName::new(format!("jobs.test.{prefix}")).expect("valid job type"),
        workflow_type: format!("workflow.test.{name}"),
        payload: json!({"test": prefix}),
    };
    register_job_definition(&pool, case.job_type()).await;
    (pool, database, case)
}

impl WorkflowCase {
    pub(super) fn job_type(&self) -> JobType<'_> {
        JobType::new(self.job_type.as_str())
    }

    pub(super) fn gate(&self) -> WorkflowStepEnqueue<'_> {
        external_step("gate", &self.payload)
    }

    pub(super) fn job<'a>(&'a self, key: &'a str) -> WorkflowStepEnqueueBuilder<'a> {
        WorkflowStepEnqueueBuilder::new(StepKey::new(key), self.job_type(), &self.payload)
    }

    pub(super) fn job_after<'a>(
        &'a self,
        key: &'a str,
        prerequisite: &'a str,
    ) -> WorkflowStepEnqueue<'a> {
        self.job(key)
            .depends_on_success(&[StepKey::new(prerequisite)])
            .try_build()
            .expect("build dependent job step")
    }

    pub(super) async fn enqueue<const N: usize>(
        &self,
        pool: &DbPool,
        steps: [WorkflowStepEnqueue<'_>; N],
    ) -> WorkflowRunDbRecord {
        let metadata = json!({});
        let workflow =
            WorkflowRunEnqueueBuilder::new(WorkflowType::new(&self.workflow_type), &metadata)
                .set_steps(steps)
                .try_build()
                .expect("build workflow");
        enqueue_workflow_run(pool, &workflow)
            .await
            .expect("enqueue workflow")
    }
}

pub(super) fn spawn_cancel(
    pool: &DbPool,
    run_id: Uuid,
) -> JoinHandle<runledger_postgres::Result<()>> {
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tx = pool.begin().await.expect("begin cancel tx");
        let result = cancel_workflow_run_tx(
            &mut tx,
            run_id,
            WorkflowRunMutationScope::Global,
            Some("test.cancel"),
            None,
            None,
        )
        .await;
        if result.is_ok() {
            tx.commit().await.expect("commit cancel tx");
        } else {
            tx.rollback().await.expect("rollback cancel tx");
        }
        result.map(|_| ())
    })
}

pub(super) async fn await_spawned_task<T: Send>(handle: &mut JoinHandle<T>, message: &str) -> T {
    match timeout(Duration::from_secs(5), &mut *handle).await {
        Ok(result) => result.expect("workflow task should not panic"),
        Err(_) => {
            handle.abort();
            let _ = handle.await;
            panic!("{message}");
        }
    }
}

pub(super) async fn wait_for_lock_activity(pool: &DbPool, marker: &str, attempts: u32) -> i32 {
    let fragment = format!("runledger:{marker} */");
    wait_for_blocked_backend(pool, &fragment, None, attempts).await
}

pub(super) async fn wait_for_blocked_backend(
    pool: &DbPool,
    fragment: &str,
    blocker: Option<i32>,
    attempts: u32,
) -> i32 {
    // Parallel tests share one PostgreSQL server, each with a separate database.
    for _ in 0..attempts {
        let waiting = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity
             WHERE datname = current_database()
               AND wait_event_type = 'Lock'
               AND strpos(query, $1) > 0
               AND ($2::integer IS NULL OR $2 = ANY(pg_blocking_pids(pid)))",
        )
        .bind(fragment)
        .bind(blocker)
        .fetch_optional(pool)
        .await
        .unwrap_or_else(|error| panic!("inspect wait for {fragment}: {error}"));

        if let Some(pid) = waiting {
            return pid;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("no backend waiting for {fragment}, expected blocker {blocker:?}");
}
