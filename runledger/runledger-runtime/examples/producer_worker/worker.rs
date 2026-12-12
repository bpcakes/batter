#[path = "../support/database.rs"]
mod database;
#[path = "../support/worker.rs"]
mod worker;

pub mod shared;

use std::io::Write;
use std::time::Duration;

use runledger_core::jobs::{JobCompletion, JobContext, JobFailure, JobType};
use runledger_core::prelude::async_trait;
use runledger_runtime::{
    RuntimeSettlement, RuntimeShutdownBudget, RuntimeShutdownCleanupPermit, RuntimeShutdownSignal,
    Supervisor,
    catalog::JobCatalog,
    config::{IntentPromoterConfig, JobsConfig},
    registry::JobHandler,
};
use serde_json::Value;
use shared::{GREETING_JOB, Greeting};

struct PrintGreeting;

async fn close_accounted_pool(_permit: RuntimeShutdownCleanupPermit, pool: &sqlx::PgPool) {
    pool.close().await;
}

#[async_trait]
impl JobHandler for PrintGreeting {
    fn job_type(&self) -> JobType<'static> {
        GREETING_JOB
    }

    async fn execute(
        &self,
        _context: JobContext,
        payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        let greeting: Greeting = serde_json::from_value(payload)
            .map_err(|_| JobFailure::terminal("greeting.invalid_payload", "Expected a name."))?;
        println!("Hello, {}!", greeting.name);
        JobCompletion::success().progress(1, 1).map_err(|_| {
            JobFailure::terminal("greeting.invalid_progress", "Invalid completion counts.")
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let budget = RuntimeShutdownBudget::new(Duration::from_secs(30), Duration::from_secs(5))?;
    let config = JobsConfig::from_env()?;
    let promoter = IntentPromoterConfig::from_env_with_jobs_config_defaults(&config)?;
    let database_url = std::env::var("DATABASE_URL")?;

    let database = database::connect(&database_url).await?;
    let pool = database.pool().clone();
    runledger_postgres::migrate_after_idempotency_cutover(&database).await?;
    let catalog = JobCatalog::new().handler(PrintGreeting);
    catalog.sync_definitions(&pool).await?;

    let signal = RuntimeShutdownSignal::unix_termination()?;
    let supervisor = Supervisor::builder(&pool, config)?
        .with_intent_promoter_config(promoter)
        .with_catalog(&catalog)
        .build()?;
    let report = worker::run(supervisor, signal, budget, || {
        let _ = writeln!(
            std::io::stdout(),
            "worker ready; local runtime loops initialized"
        );
    })
    .await;
    match report.classify() {
        RuntimeSettlement::Clean(clean) => {
            close_accounted_pool(clean.into_cleanup_permit(), &pool).await;
        }
        RuntimeSettlement::StoppedWithFailures(stopped) => {
            let (permit, failure) = stopped.into_parts();
            close_accounted_pool(permit, &pool).await;
            return Err(failure.into());
        }
        RuntimeSettlement::Unsettled(unsettled) => {
            return Err(unsettled.into_failure().into());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
