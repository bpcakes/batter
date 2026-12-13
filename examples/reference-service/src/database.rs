//! Application-owned database policy. Native endpoint validation happens first.
use runledger_postgres::{PgSessionProfile, PgSessionTimeouts, RunledgerDatabase};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

/// Caller-owned fixture pool construction; callers must await pool closure (production uses
/// `configured`). Serves as the authenticated role in `public` with server timeouts disabled.
pub fn low_level_configured(
    options: PgConnectOptions,
    pool: PgPoolOptions,
) -> Result<RunledgerDatabase, sqlx::Error> {
    let profile = session_profile(options.get_username())?;
    runledger_postgres::low_level::connect_database_lazy(options, profile, pool)
}

/// Session profile for one authenticated login serving as itself in `public` with all four
/// server timeouts disabled.
pub fn session_profile(login: &str) -> Result<PgSessionProfile, sqlx::Error> {
    PgSessionProfile::new(
        login,
        login,
        vec!["public".into()],
        PgSessionTimeouts::disabled(),
    )
    .map_err(|error| sqlx::Error::Configuration(Box::new(error)))
}

/// Register pool closure in the reserved cleanup slot and construct the shared
/// application/worker pool.
pub fn configured(
    slot: batter::cleanup::CleanupSlot<'_>,
    options: PgConnectOptions,
    pool: PgPoolOptions,
) -> Result<RunledgerDatabase, sqlx::Error> {
    let profile = session_profile(options.get_username())?;
    let shared = batter::sqlx::pool_in(slot, pool, options, profile)?;
    RunledgerDatabase::from_profiled(shared)
}
