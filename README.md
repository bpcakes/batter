# Batter

Batter provides process supervision, cleanup and bounded operations for native Rust/Tokio services. Applications can adopt the core alone or enable adapters on the `batter` facade.

## Platform support

Linux and macOS are supported. Batter’s PostgreSQL integrations require PostgreSQL 18 or newer. [Rust toolchain](rust-toolchain.toml)

## Run an example

```sh
cargo run -p batter --features axum --example http_service
cargo doc --open -p batter --all-features --no-deps --locked
```

The [examples](crates/batter/examples) include a finite command, a maintenance worker and an outbound HTTP exchange. The [reference service](examples/reference-service/README.md) composes HTTP, durable work and database transactions.

The experimental [flags adapter](crates/batter-flags/README.md) supports startup settings and an audited PostgreSQL control plane. The [rollout example](crates/batter/examples/rollout.rs) demonstrates both modes.

## SQLx migrations

Use the [build helper](crates/batter-migrations/README.md) to archive released SQL while preserving SQLx history. The [Batter CLI](crates/batter-cli/README.md) inspects, exports and verifies complete migration bundles. Use [schema lookups](crates/batter-cli/schema.md) to inspect a table, view or routine after application setup.

For a bundle in this workspace, record its repository-relative directory and reader package directories in [the reader registry](scripts/migration_readers.json). Land the reader, a compiled catalog parity test and an empty `history.json` before packing. The [workspace checks](scripts/check_workspace_contracts.py) verify changes against the parent, and [the Rust source check](crates/batter/tests/migration_readers.rs) rejects direct SQLx macros that would bypass an adopted bundle.

## Development

Use `python3 scripts/test.py -q` for local iteration. It runs the locked default Cargo tests and doctests with up to four concurrent Cargo invocations. Omit `-q` for full logs on success. Use `--jobs 1` for a serial run across binaries.

| Scope | Command |
| --- | --- |
| One test | `cargo test --locked -p batter-core --test scheduling delayed_unjoined_start` |
| One package | `python3 scripts/test.py -p batter-core` |
| PostgreSQL integration tests and library tests | `python3 scripts/test.py -p runledger-postgres --tests` |
| Workspace including examples and benches | `python3 scripts/test.py --workspace --all-features --all-targets` |
| Complete verification including lint and consumers | `bash scripts/verify.sh` |

Runledger database suites need Docker by default. Each suite shares a server, and each test gets its own database. With `RUNLEDGER_TEST_ADMIN_DATABASE_URL` set, parallel runs default to at most four test threads per process to limit connections to the shared server. Set `RUST_TEST_THREADS` or reduce `--jobs` to tune concurrency.

[Architecture](docs/architecture.md) · [Security](SECURITY.md) · [License](LICENSE)
