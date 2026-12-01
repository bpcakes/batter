# batter

`batter` is the public facade for the native Rust/Tokio operational toolkit.
Foundation types live in [`batter-core`](../batter-core) and are re-exported here
at `batter::*`; optional adapters and native subsystem bridges are selected
through additive Cargo features.

This crate follows the workspace's [Unix-only platform policy](../../README.md#platform-support).
Item-level contracts and `Migration:` notes live in rustdoc and the runnable
examples under `crates/batter/examples/`.

## Feature matrix

The default feature set is empty (`batter-core` only).

| Feature | Namespace or capability |
| --- | --- |
| `at-rest` | `batter::at_rest` ([`batter-at-rest`](../batter-at-rest/README.md)) |
| `outbound-http` | `batter::outbound_http` with its `operation` bridge ([`batter-outbound-http`](../batter-outbound-http/README.md)) |
| `axum` | `batter::axum` ([`batter-axum`](../batter-axum/README.md)) |
| `metrics` | `batter::telemetry::metrics` (`metrics` 0.24 outcome catalog; no recorder installed) |
| `otlp` | `batter::otlp` bounded metrics export via `batter::service::start` ([`batter-otlp`](../batter-otlp/README.md)) |
| `sqlx` | `batter::sqlx` ([`batter-sqlx`](../batter-sqlx/README.md)) |
| `sqlx-test-support` | `batter::sqlx::test_support` + `batter::test_support` |
| `runledger` | `batter::runledger`, `batter::runledger::native::{core, postgres, runtime}`, and `batter::sqlx` ([`batter-runledger`](../batter-runledger/README.md)) |
| `runledger-test-support` | `batter::runledger::test_support` (worker-free handler runner) + `batter::runledger::native::test_support` |
| `runlimit` | `batter::runlimit` and `batter::runlimit::native` ([`batter-runlimit`](../batter-runlimit/README.md)) |
| `runlimit-memory` | `batter::runlimit::memory` + memory error bridge |
| `runlimit-postgres` | `batter::runlimit::{postgres, attempts, grants, maintenance}` |
| `runlimit-axum` | `batter::runlimit::http` + `batter::axum` |
| `runlimit-native-http` | `batter::runlimit::native_transport::http` (caller-controlled response metadata) |
| `runlimit-native-axum` | `batter::runlimit::native_transport::axum` (caller-controlled layer) |
| `test-support` | `batter::test_support` ([`batter-test-support`](../batter-test-support/README.md)) |

The `native`, `memory`, `postgres`, and `native_transport` namespaces re-export
the native workspace crates directly so single-dependency consumers need no
`[patch]` or separate native dependency declarations; prefer the protected
`batter::runledger::register_in` and `batter::runlimit::http` entry points for
application roots.

## Examples and tests

```sh
cargo test -p batter --all-features --locked
cargo run -p batter --example worker
cargo run -p batter --example process_owned
cargo run -p batter --example operation_budget
cargo run -p batter --example finite_command
cargo run -p batter --features axum --example http_service
cargo run -p batter --features runlimit-memory,runlimit-axum --example quota_service
cargo run -p batter --features outbound-http --example outbound_exchange
```

Version 0.0.1; Rust 1.100.0 minimum; MIT licensed.
