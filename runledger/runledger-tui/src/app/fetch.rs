use std::time::{Duration, Instant};

use runledger_postgres::DbPool;

use crate::data::{
    DashboardData, DefinitionsData, JobDetailData, JobsData, QueueStatusFilter, WorkflowDetailData,
    WorkflowsData, fetch_dashboard, fetch_definitions, fetch_job_detail, fetch_jobs,
    fetch_workflow_detail, fetch_workflows,
};
use crate::scope::Scope;

use super::Screen;

pub(crate) type FetchOutcome = Result<FetchedData, String>;

pub(crate) enum FetchedData {
    Dashboard(Box<DashboardData>),
    Jobs(Box<JobsData>),
    JobDetail(Box<JobDetailData>),
    Workflows(Box<WorkflowsData>),
    WorkflowDetail(Box<WorkflowDetailData>),
    Definitions(Box<DefinitionsData>),
}

pub(crate) struct FetchResult {
    pub generation: u64,
    pub outcome: FetchOutcome,
    pub duration: Duration,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FetchStatus {
    pub last_refresh: Option<Instant>,
    pub last_fetch_duration: Option<Duration>,
    pub fetching: bool,
}

pub(crate) struct FetchRequest {
    pub screen: Screen,
    pub scope: Scope,
    pub queue_filter: QueueStatusFilter,
    pub job_type_filter: Option<String>,
    pub workflow_type_filter: Option<String>,
    pub limit: i64,
}

impl FetchRequest {
    async fn fetch(self, pool: &DbPool) -> FetchOutcome {
        Ok(match self.screen {
            Screen::Dashboard => {
                FetchedData::Dashboard(Box::new(fetch_dashboard(pool, self.scope).await?))
            }
            Screen::Queue => FetchedData::Jobs(Box::new(
                fetch_jobs(
                    pool,
                    self.scope,
                    self.queue_filter,
                    self.job_type_filter,
                    self.limit,
                )
                .await?,
            )),
            Screen::JobDetail { job_id } => FetchedData::JobDetail(Box::new(
                fetch_job_detail(pool, self.scope, job_id, self.limit).await?,
            )),
            Screen::Workflows => FetchedData::Workflows(Box::new(
                fetch_workflows(pool, self.scope, self.workflow_type_filter, self.limit).await?,
            )),
            Screen::WorkflowDetail { run_id } => FetchedData::WorkflowDetail(Box::new(
                fetch_workflow_detail(pool, self.scope, run_id, self.limit).await?,
            )),
            Screen::Definitions => FetchedData::Definitions(Box::new(
                fetch_definitions(pool, self.job_type_filter, self.limit).await?,
            )),
        })
    }
}

pub(crate) async fn execute_fetch(
    pool: &DbPool,
    generation: u64,
    req: FetchRequest,
) -> FetchResult {
    let started_at = Instant::now();
    let outcome = req.fetch(pool).await;
    FetchResult {
        generation,
        outcome,
        duration: started_at.elapsed(),
    }
}
