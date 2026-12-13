//! PostgreSQL integration-test support for Runledger on Unix-like systems.
//!
//! Runledger does not support Windows. The container lifecycle implementation
//! relies on Unix process groups and shell semantics.

mod container_lifecycle;
mod container_start;
mod db_lifecycle;
mod docker;
mod env;
mod locks;
mod postgres_container;
mod version;

pub use db_lifecycle::{
    EphemeralDatabase, TestDbConnectionBudgetPermit, acquire_test_db_connection_budget,
    create_ephemeral_database, drop_database, setup_ephemeral_pool, setup_ephemeral_pool_through,
    setup_ephemeral_pool_with_untracked_migrations, setup_unmigrated_ephemeral_pool,
    teardown_ephemeral_pool,
};
pub use env::ScopedEnv;
pub use locks::assert_waits_for_lock;
pub use version::{assert_postgres_18, record_postgres_server_version};
