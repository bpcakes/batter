//! PostgreSQL integration-test support for Runledger on Unix-like systems.
//!
//! Runledger does not support Windows. The container lifecycle implementation
//! relies on Unix process groups and shell semantics.
//!
//! New fixtures refuse PostgreSQL client `PG*` variables. Put the login,
//! DNS or IPv4 host, port and database in `RUNLEDGER_TEST_ADMIN_DATABASE_URL`.
//! Native test proxies require plaintext. Derived URLs include `?sslmode=disable`,
//! so append any further query setting with `&`. Acquired database handles
//! retain their admin options through teardown.

mod container_lifecycle;
mod container_start;
mod db_lifecycle;
mod docker;
mod env;
mod external_admin;
mod postgres_container;

pub use db_lifecycle::{
    EphemeralDatabase, TestDbConnectionBudgetPermit, acquire_test_db_connection_budget,
    create_ephemeral_database, drop_database, setup_ephemeral_pool,
    setup_ephemeral_pool_with_untracked_migrations, setup_unmigrated_ephemeral_pool,
    teardown_ephemeral_pool,
};
pub use env::ScopedEnv;
