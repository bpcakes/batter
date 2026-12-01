# batter

Batter is the public facade for a native Rust/Tokio operational foundation.
`batter-core` owns process lifecycle, startup, finite commands, periodic
maintenance, operation budgets, retry, admission, health/readiness, cleanup,
explicit settings, and telemetry. Optional adapters cover Axum HTTP boundaries,
PostgreSQL transaction/snapshot scopes and schema verification, Runledger
process/atomic integration, Runlimit quota-before-work, OTLP metrics export,
send-once outbound HTTP exchanges, and envelope encryption.

Application futures, domain errors, SQLx queries, and routers remain native.
Batter is designed for autonomous coding-agent consumers: locally expressible
operational invariants are enforced through ownership, consuming state
transitions, validated types, and exhaustive outcomes rather than caller
conventions ([ADR-010](docs/adr/010-agent-only-consumption.md)).

## Platform support

Batter targets Unix systems (Linux and macOS). **Windows is unsupported and
there are no plans to support it** ([ADR-007](docs/adr/007-unix-platform-scope.md)).
All workspace packages require **Rust 1.100.0** (pinned in `rust-toolchain.toml`),
and PostgreSQL integrations require **PostgreSQL 18** or newer.

## Quick start

```sh
cargo run -p batter --features axum --example http_service
# Other runnable consumers in crates/batter/examples/:
cargo run -p batter --example worker
cargo run -p batter --example process_owned
cargo run -p batter --example operation_budget
cargo run -p batter --example finite_command
cargo run -p batter --features runlimit-memory,runlimit-axum --example quota_service
cargo run -p batter --features outbound-http --example outbound_exchange
DATABASE_URL='postgres://user:password@localhost/database' \
  cargo run -p batter --features sqlx --example owned_pool
DATABASE_URL='postgres://user:password@localhost/database' \
  cargo run -p batter-example-postgres-lifecycle --bin postgres_lifecycle
```

Bound an operation without erasing its concrete application error:

```rust
use batter::operation::OperationOwner;
use std::time::Duration;

async fn read_count() -> Result<u64, std::io::Error> {
    Ok(42)
}

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    let request = OperationOwner::new(Duration::from_secs(2))?.into_context();
    let count = request.run("accounts.count", |_scope| read_count()).await?;
    assert_eq!(count, 42);
    Ok(())
}
```

## Packages

The default `batter` feature set selects only `batter-core`. Opt-in features
expose `batter::{at_rest, outbound_http, axum, sqlx, runledger, runlimit, otlp, test_support}`
and also bridge the native Runledger and Runlimit crates under explicit `native`
/ `native_transport` namespaces so single-dependency consumers need no `[patch]`
or duplicate declarations.

| Package | Location | Purpose |
| --- | --- | --- |
| `batter` | [crates/batter](crates/batter/README.md) | Public facade, opt-in feature bridges, and runnable foundation examples. |
| `batter-core` | [crates/batter-core](crates/batter-core/README.md) | Core lifecycle, startup, commands, budgets, retry, admission, health, cleanup, settings, and telemetry. |
| `batter-axum` | [crates/batter-axum](crates/batter-axum/README.md) | Sealed HTTP boundary assembly, route groups, probes, browser credentials, and serving. |
| `batter-sqlx` | [crates/batter-sqlx](crates/batter-sqlx/README.md) | Profiled PostgreSQL pools, atomic/snapshot scopes, managed routines/triggers, and read-only verification. |
| `batter-runledger` | [crates/batter-runledger](crates/batter-runledger/README.md) | Managed Runledger process registration, job operation phases, and atomic intent/enqueue scopes. |
| `batter-runlimit` | [crates/batter-runlimit](crates/batter-runlimit/README.md) | Quota-before-work execution, authenticated HTTP quota assembly, and supervised PostgreSQL cleanup. |
| `batter-otlp` | [crates/batter-otlp](crates/batter-otlp/README.md) | Bounded OTLP metrics export integrated with protected service completion. |
| `batter-outbound-http` | [crates/batter-outbound-http](crates/batter-outbound-http/README.md) | Experimental send-once HTTP/1.1 provider exchange with exhaustive transport evidence. |
| `batter-at-rest` | [crates/batter-at-rest](crates/batter-at-rest/README.md) | Standalone synchronous AES-256-GCM envelope encryption and HMAC-SHA256 keys. |
| `batter-test-support` | [crates/batter-test-support](crates/batter-test-support/README.md) | Generic dependency test scripts and error-preserving result combination. |
| `runlimit-*` (5 crates) | [runlimit/](runlimit/README.md) | Native quota/attempt policies, memory and PostgreSQL backends, HTTP headers, and Axum layer. |
| `runledger-*` (5 crates) | [runledger/](runledger/README.md) | Native durable jobs, workflows, PostgreSQL 18 persistence, runtime loops, test support, and TUI. |
| `batter-example-postgres-lifecycle` | [examples/postgres-lifecycle](examples/postgres-lifecycle/README.md) | Unpublished executable demonstrating migrations, managed objects, and readiness verification. |
| `batter-example-reference-service` | [examples/reference-service](examples/reference-service/README.md) | Unpublished reference composition and live PostgreSQL/Runledger/Runlimit compatibility suite. |

## Non-negotiable operational limits

- **Timeouts and cancellation drop futures**: they do not roll back remote
  writes, terminate server sessions, or supply exactly-once external effects.
- **Direct supervision only**: joining or aborting a task does not prove
  detached `tokio::spawn` children stopped. Dependent LIFO finalizers are
  conservatively skipped after panics, requested aborts, or unjoined direct
  tasks.
- **Explicit cleanup**: finalizers run only when awaited (`Startup`,
  `RunningSupervisor`, `Command`, or `CleanupStack::close`); there is no async
  `Drop` or `SIGKILL` survival.
- **Response-construction HTTP boundary**: `batter-axum` request budgets end
  when a `Response` is constructed; streaming bodies and WebSockets have
  separate connection lifetimes ([ADR-008](docs/adr/008-http-transport-ownership.md)).

## Documentation and verification

API contracts and migration notes live in rustdoc (`cargo doc --workspace --all-features --no-deps --locked`)
and the runnable examples. Cross-cutting design lives in
[docs/architecture.md](docs/architecture.md), [docs/adr/](docs/adr/README.md),
[SECURITY.md](SECURITY.md), and [AGENTS.md](AGENTS.md).

```sh
bash scripts/verify.sh
```

## License

MIT; see [LICENSE](LICENSE).
