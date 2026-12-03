# batter-sqlx

Optional PostgreSQL 18+ adapter for SQLx 0.9 and [`batter-core`](../batter-core/README.md),
also exposed as `batter::sqlx`.

## Capabilities

- **Profiled pool ownership (`pool_in`, `PgProfiledPool`, `PgSessionProfile`)**:
  registers pool closure before returning the handle and enforces login/effective
  roles, authoritative schemas, and all four server timeouts (`PgSessionTimeouts`)
  across connect, acquire, and release hooks.
- **Owned transactions and snapshots (`run_atomic*`, `PgQueryHandle`, `snapshot`)**:
  withholds provisional outputs until `COMMIT` is acknowledged, surfaces
  unconfirmed commit/rollback outcomes explicitly (`PgAtomicUncertainty` or
  `PgFailurePolicy`), and retires sessions on completion.
- **One-statement decision reads (`PgDecisionRead`, `PgDecisionQuery`, `decision_query_*!`, `try_get_unique`)**:
  executes one prepared OID-bound decision command on a `PgProfiledPool`
  checkout (text-built or compile-time-checked over SQLx offline `.sqlx/`
  metadata via `decision_query_execute!`, `decision_query_scalar!`, and
  `decision_query_as!`), fails closed on `>1` row in single-row fetches, and
  retires the connection in the poll that observes the result, with no await
  afterward.
- **Managed database objects (`managed`, `PgLease::migrate_and_apply*`)**:
  applies revision-fenced routines, triggers, and constraint triggers on the
  same locked lease after application migrations ([ADR-013](../../docs/adr/013-managed-database-objects.md)).
- **Read-only schema and authority verification (`verification`)**: verifies
  SQLx migration ledgers, managed objects, role privileges, and `SECURITY DEFINER`
  `search_path` rules under a repeatable-read snapshot.
- **Optional fixture support (`test-support` feature)**: isolated disposable
  database and multi-login pool helpers backed by `postgres-test-harness`.

Domain SQL, migration authoring, role provisioning, and replay policy remain
application-owned. This crate follows the workspace's
[Unix-only platform policy](../../README.md#platform-support). Full API contracts
live in rustdoc and the runnable consumers (`crates/batter/examples/owned_pool.rs`,
`crates/batter/examples/verification.rs`, and
[`examples/postgres-lifecycle`](../../examples/postgres-lifecycle/README.md)).

```sh
cargo test -p batter-sqlx --features test-support --locked
```

Version 0.0.1; Rust 1.100.0 minimum; PostgreSQL 18+; MIT licensed.
