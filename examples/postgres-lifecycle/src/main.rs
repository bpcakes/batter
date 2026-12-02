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

fn main() -> ExitCode {
    // First statement, unwrapped: prints each panic's location, never its payload.
    std::panic::set_hook(batter::redacting_panic_hook());
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(BoxError::from)
        .and_then(|runtime| {
            let result = runtime.block_on(run());
            // The driver has settled the service. A stalled credential read can
            // outlive its startup future and must not keep this process alive.
            runtime.shutdown_background();
            result
        });
    report_exit(result, &mut std::io::stderr().lock())
}

fn report_exit(result: Result<(), BoxError>, diagnostics: &mut impl Write) -> ExitCode {
    match process_result(result) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            // Retain the complete failure for an application-selected trusted
            // sink. Only this known wrapper's fixed Display reaches stderr.
            // A failed diagnostic write must not turn a failure into success.
            let _ = writeln!(diagnostics, "Error: {failure}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), BoxError> {
    tracing_subscriber::fmt().with_target(false).try_init()?;
    let database_url = std::env::var("DATABASE_URL")?;
    let supervisor = Supervisor::new(support::shutdown_budget());
    // The root owns the complete startup allowance; the probe derives a child.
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
                    let lookup_context = probe_parent.clone();
                    let lookup_url = database_url.clone();
                    let connection = tokio::task::spawn_blocking(move || {
                        batter::sqlx::low_level::explicit_connect_options_in(
                            &lookup_context,
                            &lookup_url,
                        )
                    })
                    .await??;
                    probe_parent.check()?;
                    let pool = database_pool(scope, connection)?;
                    scope.stage("postgres.probe")?;
                    // The pool is lazy: this bounded probe establishes connectivity.
                    let probe = probe_parent.child(Duration::from_secs(5))?.into_context();
                    batter::sqlx::probe(&pool, &probe).await?;
                    // Setup and readiness share one manifest value.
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

/// Reserve before construction, so a rejected name cannot strand a pool; the
/// adapter publishes native close before returning the lazy pool.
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
