//! One use of each kind of entry `clippy.toml` disallows, each under an
//! expectation that Clippy rejects it. rustc ignores Clippy expectations, and
//! a Clippy run with `-D warnings` fails on an unfulfilled one, so the build
//! fails if the crate's `clippy.toml` stops being read or stops covering
//! these shapes. Nothing here runs.

#![allow(
    dead_code,
    clippy::let_underscore_future,
    reason = "probes are linted, never run"
)]

use sqlx::{Executor, PgPool, Postgres};

#[expect(clippy::disallowed_methods, reason = "probe: a free SQL-text function")]
fn free_function(pool: &PgPool) {
    let _ = sqlx::query("SELECT 1").execute(pool);
}

fn trait_method_on_a_generic_executor<'c, E: Executor<'c, Database = Postgres>>(executor: E) {
    #[expect(clippy::disallowed_methods, reason = "probe: an Executor method")]
    let _ = executor.execute("SELECT 1");
}

#[expect(clippy::disallowed_types, reason = "probe: a builder of SQL text")]
fn builder() -> sqlx::QueryBuilder<Postgres> {
    sqlx::QueryBuilder::new("SELECT 1")
}

fn migrator(pool: &PgPool, migrator: &sqlx::migrate::Migrator) {
    #[expect(clippy::disallowed_methods, reason = "probe: a migration run")]
    let _ = migrator.run(pool);
    #[expect(
        clippy::disallowed_methods,
        reason = "probe: marking migrations applied"
    )]
    let _ = migrator.skip(pool, None);
}

fn direct_migration(connection: &mut sqlx::PgConnection, migration: &sqlx::migrate::Migration) {
    #[expect(
        clippy::disallowed_methods,
        reason = "probe: a migration applied directly"
    )]
    let _ = sqlx::migrate::Migrate::apply(connection, "_sqlx_migrations", migration);
}

fn migration_lock(connection: &mut sqlx::PgConnection) {
    #[expect(clippy::disallowed_methods, reason = "probe: a session migration lock")]
    let _ = sqlx::migrate::Migrate::lock(connection);
}

fn migration_history_reads(connection: &mut sqlx::PgConnection) {
    #[expect(clippy::disallowed_methods, reason = "probe: a dirty-version read")]
    let _ = sqlx::migrate::Migrate::dirty_version(&mut *connection, "_sqlx_migrations");
    #[expect(clippy::disallowed_methods, reason = "probe: an applied-history read")]
    let _ = sqlx::migrate::Migrate::list_applied_migrations(connection, "_sqlx_migrations");
}

fn migration_ddl_helper(connection: &mut sqlx::PgConnection) {
    #[expect(clippy::disallowed_methods, reason = "probe: a migration DDL helper")]
    let _ = sqlx::migrate::Migrate::ensure_migrations_table(connection, "_sqlx_migrations");
}
