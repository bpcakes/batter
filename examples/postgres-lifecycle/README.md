# Native PostgreSQL lifecycle example

Unpublished executable consumer (`batter-example-postgres-lifecycle`) showing
native SQLx pool acquisition with partial-startup LIFO cleanup,
`PgLease::migrate_and_apply` for migrations plus revision-fenced managed
routines and constraint triggers ([ADR-013](../../docs/adr/013-managed-database-objects.md)),
and a read-only `batter_sqlx::verification` readiness gate.

Follows the workspace's [Unix-only platform policy](../../README.md#platform-support)
and requires PostgreSQL 18+ for live runs.

```sh
cargo test -p batter-example-postgres-lifecycle --locked
DATABASE_URL='postgres://user:password@localhost/database' \
  cargo run -p batter-example-postgres-lifecycle --bin postgres_lifecycle
```
