//! Operator command for the flags control plane.
#![forbid(unsafe_code)]
#![deny(
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::unwrap_used
)]

mod capture;
mod commands;
mod endpoint;
mod exit;
mod fleet;
mod output;
mod plan;
mod writes;

use std::{
    io::{self, Write},
    process::ExitCode,
    time::Duration,
};

use batter_flags_postgres::{PooledStore, StoreTiming, WriteInterrupt};
use clap::Parser;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::oneshot,
    time::Instant,
};

use crate::{
    commands::Command,
    endpoint::Endpoint,
    exit::Exit,
    output::{Output, Report},
};

#[derive(Debug, Parser)]
#[command(
    name = "batter-flags",
    version,
    about = "Operator command for the batter-flags control plane"
)]
struct Cli {
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=60), help = "The end-to-end timeout in seconds, 1 to 60")]
    timeout: u64,
    #[arg(long, value_enum, default_value_t = Output::Text, help = "How the report is written")]
    output: Output,
    #[command(subcommand)]
    command: Command,
}

fn main() -> ExitCode {
    std::panic::set_hook(batter_core::redacting_panic_hook());
    let cli = Cli::parse();
    let output = cli.output;
    let report = run(cli);
    let rendered = report.render(output);
    let _ = match Exit::from_code(report.exit) {
        Exit::Ok => writeln!(io::stdout(), "{rendered}"),
        _ => match output {
            Output::Json => writeln!(io::stdout(), "{rendered}"),
            Output::Text => writeln!(io::stderr(), "{rendered}"),
        },
    };
    ExitCode::from(report.exit)
}

fn run(cli: Cli) -> Report {
    let name = cli.command.name();
    let plan = match plan::plan(cli.command) {
        Ok(plan) => plan,
        Err(message) => return Report::new(name, Exit::Usage, "usage", message),
    };
    let captured = match capture::capture(std::env::vars_os()) {
        Ok(captured) => captured,
        Err(error) => return Report::new(name, Exit::Usage, "usage", error.to_string()),
    };
    let endpoint = match Endpoint::parse(captured.url()) {
        Ok(endpoint) => endpoint,
        Err(error) => return Report::new(name, Exit::Usage, "usage", error.to_string()),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return Report::new(name, Exit::Failed, "failed", "the runtime could not start"),
    };
    run_prepared(
        runtime,
        plan,
        move || endpoint.options(),
        Duration::from_secs(cli.timeout),
    )
}

fn run_prepared(
    runtime: tokio::runtime::Runtime,
    plan: plan::Plan,
    build_options: impl FnOnce() -> PgConnectOptions + Send + 'static,
    timeout: Duration,
) -> Report {
    let name = plan.name();
    on_runtime(runtime, async move {
        let deadline = Instant::now() + timeout;
        let Ok(timing) = StoreTiming::new(timeout, timeout, timeout, timeout) else {
            return Report::new(name, Exit::Usage, "usage", "the timeout is out of range");
        };
        let (interrupt, interrupted) = oneshot::channel();
        let (Ok(mut terminate), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return Report::new(
                name,
                Exit::Failed,
                "failed",
                "signal handlers could not be installed",
            );
        };
        tokio::spawn(async move {
            tokio::select! {
                _ = terminate.recv() => {},
                _ = int.recv() => {},
            }
            let _ = interrupt.send(());
        });
        // SQLx can look up the Unix account even with an explicit username. Only the
        // options builder may outlive this wait, so it cannot start a late connection.
        let mut interrupt = WriteInterrupt::new(interrupted);
        let options = tokio::select! {
            biased;
            () = interrupt.wait() => return commands::interrupted(name),
            () = tokio::time::sleep_until(deadline) => return Report::new(
                name, Exit::Failed, "failed", "the timeout passed while preparing the connection",
            ),
            result = tokio::task::spawn_blocking(build_options) => match result {
                Ok(options) => options,
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => return Report::new(
                    name, Exit::Failed, "failed", "the connection could not be prepared",
                ),
            },
        };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(timeout)
            .connect_lazy_with(options);
        let store = PooledStore::new(pool.clone(), timing);
        let report = commands::run(plan, &store, deadline, &mut interrupt).await;
        pool.close().await;
        report
    })
}

// Runtime drop can wait for account or DNS lookups, even during unwind.
fn on_runtime(runtime: tokio::runtime::Runtime, work: impl Future<Output = Report>) -> Report {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(work)));
    runtime.shutdown_background();
    match outcome {
        Ok(report) => report,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

impl Exit {
    fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Ok,
            2 => Self::Usage,
            3 => Self::Precondition,
            4 => Self::Uncertain,
            _ => Self::Failed,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn child_fixture() {
    tests::fixture();
}
