# batter-runledger

Optional Batter adapter for the native [`runledger`](../../runledger/README.md)
packages, also exposed as `batter::runledger`.

## Capabilities

- **Managed process ownership (`register_in`, `NativeReport`)**: consumes inert
  native supervisor preparation inside `Startup`, links process drain/cancellation
  clocks, and retains native `RuntimeSettlement` evidence before dependent LIFO
  cleanup runs.
- **Phased job handlers (`PhasedJob`, `PhasedJobHandler`)**: derives work and
  reserved finalization `OperationPhases` from each native `JobExecution`
  deadline and cancels them on invocation exit.
- **Worker-free handler testing (`test-support` feature)**: `HandlerInvocation`
  drives a `JobHandler` in memory with real deadline and progress semantics.
- **Database and atomic bridges**: re-exports `RunledgerDatabase`,
  `run_atomic*`, `verify_schema`, and `native::{core, postgres, runtime}` so
  single-dependency `batter` consumers share one `PgProfiledPool` and SQLx
  foundation.

Durable leasing, retries, workflows, and descendant supervision remain owned by
the native Runledger packages ([ADR-011](../../docs/adr/011-native-runledger-workspace.md)).
This crate follows the workspace's [Unix-only platform policy](../../README.md#platform-support).
Full contracts live in rustdoc.

```sh
cargo test -p batter-runledger --all-features --locked
```

Version 0.0.1; Rust 1.100.0 minimum; PostgreSQL 18+; MIT licensed.
