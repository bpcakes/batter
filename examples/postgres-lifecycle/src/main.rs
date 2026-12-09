//! Native SQLx pool lifecycle and error-preserving partial-startup cleanup.
//! Startup migrates and applies managed objects, then verifies both before
//! readiness. No Runledger schema is created here. No business transaction is
//! retried.
mod schema;
mod support;
#[cfg(test)]
mod tests;

use batter::{
    BoxError,
    lifecycle::Supervisor,
    startup::{ProtectedStartupScope, ScopedStartup, Startup, StartupFuture},
};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{fmt, io::Write, process::ExitCode, time::Duration};

#[derive(thiserror::Error)]
#[error("process failed")]
struct ProcessFailure {
    #[source]
    cause: BoxError,
}

impl fmt::Debug for ProcessFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

fn process_result(result: Result<(), BoxError>) -> Result<(), ProcessFailure> {
    result.map_err(|cause| ProcessFailure { cause })
}

#[tokio::main]
async fn main() -> ExitCode {
    std::panic::set_hook(batter::redacting_panic_hook());
    report_exit(run().await, &mut std::io::stderr().lock())
}

fn report_exit(result: Result<(), BoxError>, diagnostics: &mut impl Write) -> ExitCode {
    match process_result(result) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            let _ = writeln!(diagnostics, "Error: {failure}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), BoxError> {
    tracing_subscriber::fmt().with_target(false).try_init()?;
    let database_url = std::env::var("DATABASE_URL")?;
    let supervisor = Supervisor::new(support::shutdown_budget());
    let context = batter::operation::OperationOwner::new(Duration::from_secs(15))?.into_context();
    let probe_parent = context.clone();
    let startup = Startup::scoped(
        supervisor,
        context,
        support::cleanup_budget(),
        move |scope| {
            Box::pin(async move {
                let result: Result<(), BoxError> = async {
                    scope.stage("postgres.acquire")?;
                    let connection: PgConnectOptions = database_url.parse()?;
                    let pool = database_pool(scope, connection)?;
                    scope.stage("postgres.probe")?;
                    let probe = probe_parent.child(Duration::from_secs(5))?.into_context();
                    batter::sqlx::probe(&pool, &probe).await?;
                    let objects = schema::managed_objects()?;
                    scope.stage("postgres.schema")?;
                    let setup = probe_parent.child(Duration::from_secs(10))?.into_context();
                    let applied = schema::apply(&pool, &setup, &objects).await?;
                    tracing::info!(
                        digest = %applied.digest(),
                        changed = applied.created_or_replaced(),
                        "managed objects applied"
                    );
                    scope.stage("postgres.verify")?;
                    let gate = probe_parent.child(Duration::from_secs(5))?.into_context();
                    schema::verify_release(&pool, &gate, &objects).await?;
                    scope
                        .registration()
                        .register("application", |startup| async move {
                            let shutdown = startup.acknowledge_started();
                            shutdown.draining().await;
                            Ok(shutdown.stopped())
                        })?;
                    Ok(())
                }
                .await;
                process_result(result)
            })
        },
    )
    .with_unix_signals("signals");
    serve(startup).await
}

fn database_pool(
    scope: &mut ProtectedStartupScope,
    connection: PgConnectOptions,
) -> Result<PgPool, BoxError> {
    let slot = scope.reserve_cleanup("postgres.pool")?;
    let options = PgPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(3));
    let login = connection.get_username();
    let profile = batter::sqlx::PgSessionProfile::new(
        login,
        login,
        vec!["public".into()],
        batter::sqlx::PgSessionTimeouts::disabled(),
    )?;
    Ok(batter::sqlx::pool_in(slot, options, connection, profile)?
        .pool()
        .clone())
}

async fn serve<F>(startup: ScopedStartup<F>) -> Result<(), BoxError>
where
    F: for<'a> FnOnce(&'a mut ProtectedStartupScope) -> StartupFuture<'a, ProcessFailure>
        + Send
        + 'static,
{
    let starting = startup.start();
    let running = starting.finish().await?;
    if running.status().wait_ready().await.is_ok() {
        tracing::info!("PostgreSQL lifecycle ready");
    }
    running.wait_checked().await?;
    Ok(())
}
