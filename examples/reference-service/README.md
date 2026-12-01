# Reference service and compatibility probes

Unpublished reference composition (`batter-example-reference-service`) exercising
`batter`, `batter-axum`, `batter-sqlx`, `batter-runledger`, `batter-runlimit`,
`batter-otlp`, and external `postgres-test-harness` fixtures together:

- Protected startup, readiness approval, and Unix signal drain for HTTP serving,
  Runledger workers, and finite commands.
- Atomic authenticated delivery submission, durable enqueue intents, and
  fenced provider-effect reconciliation.
- Explicit settings parsing, validated native constructors, and opt-in OTLP
  metrics export.

Follows the workspace's [Unix-only platform policy](../../README.md#platform-support).

```sh
cargo test -p batter-example-reference-service --all-features --locked
# Live PostgreSQL 18 + harness suite:
bash scripts/test_reference_live.sh
```
