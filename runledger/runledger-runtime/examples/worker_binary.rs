#[path = "support/database.rs"]
mod database;
#[path = "support/worker.rs"]
mod worker;

use std::io::Write;
use std::time::Duration;

use runledger_core::prelude::*;
use runledger_postgres::prelude::*;
use runledger_runtime::prelude::*;
use serde_json::Value;

struct SendEmail;

async fn close_accounted_pool(_permit: RuntimeShutdownCleanupPermit, pool: &sqlx::PgPool) {
    pool.close().await;
}

#[async_trait]
impl JobHandler for SendEmail {
    fn job_type(&self) -> JobType<'static> {
        JobType::new("jobs.email.send")
    }

    async fn execute(
        &self,
        _context: JobContext,
        _payload: Value,
    ) -> Result<JobCompletion, JobFailure> {
        Ok(JobCompletion::success())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let budget = RuntimeShutdownBudget::new(Duration::from_secs(30), Duration::from_secs(5))?;
    let config = JobsConfig::from_env()?;
    let promoter = IntentPromoterConfig::from_env_with_jobs_config_defaults(&config)?;
    let database_url = std::env::var("DATABASE_URL")?;

    let database = database::connect(&database_url).await?;
    let pool = database.pool().clone();

    ensure_schema_compatible_after_idempotency_cutover(&database).await?;

    let catalog = JobCatalog::new().handler(SendEmail);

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
            eprintln!("jobs runtime did not settle cooperatively; leaving the pool open");
            return Err(unsettled.into_failure().into());
        }
    }
    Ok(())
}
