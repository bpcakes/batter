# batter-sqlx

SQLx integration for PostgreSQL 18+, including profiled pools, atomic work, checked scalar and execute decision queries, and schema verification. The `test-support` feature provides database fixtures. [Crate rustdoc](src/lib.rs)

Atomic runners on `PgProfiledPool` return only confirmed commits. Release has the pool's acquisition time budget for session reset, profile verification and SQLx's ping. Failed or overdue cleanup discards the connection. A raw `PgPool` still loses the connection on every atomic outcome, even with an explicit profile.

Drain existing pools before changing PostgreSQL composite layouts in place. SQLx 0.9.1 retains type metadata by OID across statement cache resets, so a warm connection may decode the new layout with its old description.

[`PgLease::migrate_until`](src/migration/bounded.rs) limits the session and retires it on every outcome. Like `migrate`, it refuses nontransactional forward migrations before sending SQL. [`commit_until`](src/atomic/commit.rs) distinguishes expiry before COMMIT from an unknown acknowledgement. Bounded [operations](src/atomic/bounded.rs) and [snapshots](src/snapshot/bounded.rs) retain application errors across cleanup timeouts.

For low-level savepoint work with a stop signal, await
`PgAtomicTransaction::operation_until_or_interrupt`. A signal during recovery
returns `PgOperationError::RecoveryInterrupted` with the rejection and the
signal. Dropping the outer future can still discard both. Every interruption
retires the owner without confirming rollback on the server.
