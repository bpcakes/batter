use runledger_postgres::jobs::{
    JobEnqueueIntentReadListFilter, JobEnqueueIntentRecord, JobReadScope,
    list_job_enqueue_intents_with_scope,
};
use runledger_postgres::{DbPool, Result};
use sqlx::types::Uuid;

pub async fn inspect_intent(
    pool: &DbPool,
    organization: Option<Uuid>,
    id: Uuid,
) -> Result<Option<JobEnqueueIntentRecord>> {
    let scope = organization.map_or(JobReadScope::Admin, JobReadScope::Organization);
    let mut offset = 0;
    loop {
        let rows = list_job_enqueue_intents_with_scope(
            pool,
            &JobEnqueueIntentReadListFilter::new(scope, 100, offset),
        )
        .await?;
        let count = rows.len();
        if let Some(row) = rows.into_iter().find(|row| row.id == id) {
            return Ok(Some(row));
        }
        if count < 100 {
            return Ok(None);
        }
        offset += 100;
    }
}
