use crate::{PgSessionProfile, RunledgerDatabase};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

/// Connects a standalone native database, probing profile configuration.
/// Caller owns failure cleanup and awaited close; prefer [`RunledgerDatabase::from_profiled`].
pub async fn connect_database(
    options: PgConnectOptions,
    profile: PgSessionProfile,
    max_connections: u32,
) -> Result<RunledgerDatabase, sqlx::Error> {
    RunledgerDatabase::connect(options, profile, max_connections).await
}

/// Constructs a lazy standalone database; prefer [`RunledgerDatabase::from_profiled`].
/// Reserve cleanup before calling and register close without yielding.
pub fn connect_database_lazy(
    options: PgConnectOptions,
    profile: PgSessionProfile,
    pool_options: PgPoolOptions,
) -> Result<RunledgerDatabase, sqlx::Error> {
    RunledgerDatabase::connect_lazy(options, profile, pool_options)
}
