//! A finite PostgreSQL query whose native pool close is published before use.
//! The database is externally provisioned and selected only by `DATABASE_URL`.
//! The executable root owns SIGINT and SIGTERM: either cancels the query, and
//! the registered pool close still runs under its own cleanup budget.

use batter::sqlx::{
    PgProfileError, PgSessionProfile, PgSessionTimeouts, SqlxFailure, pool_in, probe,
};
use batter::{
    BoxError, RegistrationError,
    cleanup::{CleanupBudget, CleanupReport},
    command::{Command, CommandCause, CommandFailure},
    operation::{OperationError, OperationOwner},
};
use sqlx::postgres::PgPoolOptions;
use std::{error::Error, fmt, process::ExitCode, time::Duration};

enum ExampleError {
    Registration(RegistrationError),
    LookupJoin(tokio::task::JoinError),
    Options(OperationError<sqlx::Error>),
    Profile(PgProfileError),
    Query(OperationError<SqlxFailure>),
    Pool(SqlxFailure),
}

impl From<RegistrationError> for ExampleError {
    fn from(error: RegistrationError) -> Self {
        Self::Registration(error)
    }
}

impl From<OperationError<SqlxFailure>> for ExampleError {
    fn from(error: OperationError<SqlxFailure>) -> Self {
        Self::Query(error)
    }
}

impl fmt::Display for ExampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("owned PostgreSQL command failed")
    }
}

impl fmt::Debug for ExampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for ExampleError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Registration(error) => Some(error),
            Self::LookupJoin(error) => Some(error),
            Self::Query(error) => Some(error),
            Self::Options(error) => Some(error),
            Self::Profile(error) => Some(error),
            Self::Pool(error) => Some(error),
        }
    }
}

fn main() -> Result<ExitCode, BoxError> {
    // First statement, unwrapped: prints each panic's location, never its payload.
    std::panic::set_hook(batter::redacting_panic_hook());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // Command finalizers have settled. A blocking password-file read can last
    // until the process exits, so runtime destruction must not wait for it.
    runtime.shutdown_background();
    result
}

async fn run() -> Result<ExitCode, BoxError> {
    let Some(database_url) = std::env::var_os("DATABASE_URL") else {
        eprintln!("DATABASE_URL is required");
        return Ok(ExitCode::FAILURE);
    };
    let Ok(database_url) = database_url.into_string() else {
        eprintln!("DATABASE_URL must be valid Unicode");
        return Ok(ExitCode::FAILURE);
    };
    let second = Duration::from_secs(1);
    let context = OperationOwner::new(Duration::from_secs(5))?.into_context();
    let cleanup = CleanupBudget::new(second, second, second)?;
    let owner = Command::new(context, cleanup, move |scope| {
        Box::pin(async move {
            scope.stage("postgres.pool")?;
            // Keep synchronous .pgpass I/O off the command's single-threaded
            // Tokio runtime so the SIGINT/SIGTERM driver stays responsive.
            let lookup_context = scope.context().clone();
            let lookup_url = database_url;
            let connect_options = tokio::task::spawn_blocking(move || {
                batter::sqlx::low_level::explicit_connect_options_in(&lookup_context, &lookup_url)
            })
            .await
            .map_err(ExampleError::LookupJoin)?
            .map_err(ExampleError::Options)?;
            scope.context().check().map_err(|interruption| {
                ExampleError::Options(OperationError::Interrupted(interruption))
            })?;
            let login = connect_options.get_username();
            let profile = PgSessionProfile::new(
                login,
                login,
                vec!["public".into()],
                PgSessionTimeouts::disabled(),
            )
            .map_err(ExampleError::Profile)?;

            let pool = pool_in(
                scope.reserve_cleanup("postgres.pool")?,
                PgPoolOptions::new()
                    .max_connections(4)
                    .acquire_timeout(Duration::from_secs(2)),
                connect_options,
                profile,
            )
            .map_err(|error| ExampleError::Pool(error.into()))?;
            scope.stage("postgres.query")?;
            probe(pool.pool(), scope.context()).await?;
            Ok::<_, ExampleError>(())
        })
    })
    .start_with_unix_signals()?;

    // Default command diagnostics retain causes without formatting their contents.
    Ok(match owner.finish().await {
        Ok(success) => {
            println!(
                "query succeeded: true; cleanup succeeded: {}; command succeeded: true",
                success.cleanup().is_success()
            );
            ExitCode::SUCCESS
        }
        Err(CommandFailure::Report(report)) => {
            if let Err(CommandCause::Failed(ExampleError::Options(OperationError::Failed(
                reason,
            )))) = &report.work
            {
                eprintln!("{reason}");
            }
            println!(
                "query succeeded: {}; cleanup succeeded: {}; command succeeded: {}",
                report.work.is_ok(),
                report.cleanup.as_ref().is_ok_and(CleanupReport::is_success),
                report.is_success()
            );
            ExitCode::FAILURE
        }
        Err(CommandFailure::Coordinator(_)) => {
            eprintln!("PostgreSQL command coordinator failed");
            ExitCode::FAILURE
        }
    })
}
