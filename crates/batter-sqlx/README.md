# batter-sqlx

SQLx integration for PostgreSQL 18+, including profiled pools, atomic work, checked scalar and execute decision queries, and schema verification. The `test-support` feature provides database fixtures. [Crate rustdoc](src/lib.rs)

[`PgLease::migrate_until`](src/migration/bounded.rs) limits the session and retires it on every outcome. Like `migrate`, it refuses nontransactional forward migrations before sending SQL. [`commit_until`](src/atomic/commit.rs) distinguishes expiry before COMMIT from an unknown acknowledgement. Bounded [operations](src/atomic/bounded.rs) and [snapshots](src/snapshot/bounded.rs) retain application errors across cleanup timeouts.
