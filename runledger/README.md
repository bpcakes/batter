# Runledger

Durable PostgreSQL 18+ job queue and workflow DAG engine in the Batter
workspace ([ADR-011](../docs/adr/011-native-runledger-workspace.md),
[IMPORT.md](IMPORT.md)). Optional Batter lifecycle and phased-handler
integration lives in [`batter-runledger`](../crates/batter-runledger/README.md).

## Crates

| Crate | Role |
| --- | --- |
| [`runledger-core`](runledger-core) | Storage-agnostic handler traits, statuses, identifiers, and workflow DAG builders. |
| [`runledger-postgres`](runledger-postgres) | SQLx 0.9 PostgreSQL 18 persistence: `RunledgerDatabase`, `run_atomic*`, queue/workflow state machines, durable enqueue intents, schedules, online index builds, and admin reads/recovery. |
| [`runledger-runtime`](runledger-runtime) | `Supervisor`, worker/intent-promoter/scheduler/reaper loops, `JobCatalog`, and settlement reports. |
| [`runledger-tui`](runledger-tui) | Read-only terminal dashboard for queue metrics, jobs, workflows, and definitions. |
| [`runledger-test-support`](runledger-test-support) | Disposable Docker `postgres:18` database lifecycle and test utilities. |

Item-level contracts, recovery/continuation rules, and `Migration:` notes live
in each crate's rustdoc and `runledger-postgres/examples/` +
`runledger-runtime/examples/`.

## Quick start

Database policy (`src/support/database.rs`):

<!-- quick-start-source: runledger-runtime/examples/support/database.rs -->
```rust
use runledger_postgres::{PgSessionProfile, PgSessionTimeouts, RunledgerDatabase};
use sqlx::postgres::PgConnectOptions;
use std::time::Duration;

/// Example policy: direct authentication unless an explicit serving role is set.
pub async fn connect() -> Result<RunledgerDatabase, Box<dyn std::error::Error>> {
    let url = std::env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL must contain a Unicode PostgreSQL URL")?;
    let options: PgConnectOptions = runledger_postgres::low_level::explicit_connect_options(&url)?;
    let login = options.get_username().to_owned();
    let role = std::env::var("RUNLEDGER_DB_ROLE").unwrap_or_else(|_| login.clone());
    let schema = std::env::var("RUNLEDGER_DB_SCHEMA").unwrap_or_else(|_| "public".into());
    let timeouts = PgSessionTimeouts::new(
        Duration::from_secs(30),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(60),
    )?;
    let profile = PgSessionProfile::new(login, role, vec![schema], timeouts)?;
    Ok(runledger_postgres::low_level::connect_database(options, profile, 5).await?)
}
```

Shared contract (`src/bin/shared/mod.rs`):

<!-- quick-start-source: runledger-runtime/examples/producer_worker/shared.rs -->
```rust
use runledger_core::jobs::JobType;
use runledger_postgres::jobs::JobEnqueue;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const GREETING_JOB: JobType<'static> = JobType::new("jobs.greeting.print");

#[derive(Serialize, Deserialize)]
pub struct Greeting {
    pub name: String,
}

pub fn request<'a>(payload: &'a Value, key: &'a str) -> JobEnqueue<'a> {
    JobEnqueue {
        job_type: GREETING_JOB,
        organization_id: None,
        payload,
        priority: None,
        max_attempts: None,
        timeout_seconds: None,
        next_run_at: None,
        idempotency_key: Some(key),
        stage: None,
    }
}
```

Worker (`src/bin/worker.rs`):

<!-- quick-start-source: runledger-runtime/examples/producer_worker/worker.rs -->
```rust
#[path = "../support/database.rs"]
mod database;

pub mod shared;

use std::time::Duration;

use runledger_core::jobs::{JobCompletion, JobContext, JobFailure, JobType};
use runledger_core::prelude::async_trait;
use runledger_runtime::{
    RuntimeSettlement, RuntimeShutdownBudget, RuntimeShutdownCleanupPermit, RuntimeShutdownSignal,
    Supervisor, catalog::JobCatalog, registry::JobHandler,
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
    let database = database::connect().await?;
    let pool = database.pool().clone();
    // For a fresh database. Existing deployments must follow the migration runbook.
    runledger_postgres::migrate_after_idempotency_cutover(&database).await?;
    let catalog = JobCatalog::new().handler(PrintGreeting);
    catalog.sync_definitions(&pool).await?;
    println!("worker ready; producers can now enqueue greetings");

    let supervisor = Supervisor::builder_from_env(&pool)?
        .with_catalog(&catalog)
        .build()?;
    let budget = RuntimeShutdownBudget::new(Duration::from_secs(30), Duration::from_secs(5))?;
    let report = supervisor
        .run_until_shutdown_report(RuntimeShutdownSignal::ctrl_c(), budget)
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
```

Producer (`src/bin/producer.rs`):

<!-- quick-start-source: runledger-runtime/examples/producer_worker/producer.rs -->
```rust
#[path = "../support/database.rs"]
mod database;

pub mod shared;

use runledger_postgres::run_atomic;
use shared::{Greeting, request};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let name = std::env::args()
        .nth(1)
        .ok_or("usage: producer <name> <request-key>")?;
    let key = std::env::args().nth(2).ok_or("missing request-key")?;
    let database = database::connect().await?;
    let pool = database.pool().clone();
    runledger_postgres::ensure_schema_compatible_after_idempotency_cutover(&database).await?;

    let payload = serde_json::to_value(Greeting { name })?;
    let outcome = run_atomic(&database, async |scope| {
        // Persist application changes through queue.application(...) when needed.
        scope.queue().enqueue_job(&request(&payload, &key)).await
    })
    .await?;
    println!("enqueued {}", outcome.job_id);
    pool.close().await;
    Ok(())
}
```

Run from the Batter workspace root against a local PostgreSQL 18 database:

```sh
DATABASE_URL=postgres://postgres:postgres@localhost:5432/runledger \
  cargo run -p runledger-runtime --example worker
DATABASE_URL=postgres://postgres:postgres@localhost:5432/runledger \
  cargo run -p runledger-runtime --example producer -- Ada greeting:1
```

## Operator TUI

```sh
DATABASE_URL=postgres://postgres:postgres@localhost:5432/runledger \
  cargo run -p runledger-tui -- --scope global
```

## Verification

Follows the workspace's [Unix-only platform policy](../README.md#platform-support)
and requires Rust 1.100.0 and PostgreSQL 18+.

```sh
cargo test -p runledger-core -p runledger-postgres -p runledger-runtime -p runledger-test-support -p runledger-tui --locked
python3 scripts/check_runledger_workspace.py
```

Version 0.13.0; [MIT](LICENSE) licensed.
