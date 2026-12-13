# Runledger

Durable jobs, workflows and worker supervision for PostgreSQL 18+. The native [producer](runledger-runtime/examples/producer_worker/producer.rs) and [worker](runledger-runtime/examples/producer_worker/worker.rs) share a [job specification](runledger-runtime/examples/producer_worker/shared.rs) and [database setup](runledger-runtime/examples/support/database.rs).

With `DATABASE_URL` set to the local database, start the worker in one terminal and enqueue from another.

```sh
cargo run -p runledger-runtime --example worker
cargo run -p runledger-runtime --example producer -- Ada greeting:1
```

The operator TUI runs with `cargo run -p runledger-tui -- --scope global`. [Runtime rustdoc](runledger-runtime/src/lib.rs) · [Import provenance](IMPORT.md) · [License](LICENSE)

## Integration tests

Run `cargo test --locked -p runledger-postgres --test jobs job_continuation::` to exercise one module. Run `cargo test --locked -p runledger-postgres -p runledger-runtime --tests` for both packages.

Each test gets its own database. Tests in one binary share a Docker server and clone databases from sealed migration templates. With `RUNLEDGER_TEST_ADMIN_DATABASE_URL` set, migrations run separately for each test on that server.

Both packages list their test binaries in `Cargo.toml`. Add new integration modules to one suite root, such as `runledger-postgres/tests/jobs.rs`. Run `python3 scripts/check_runledger_workspace.py` to verify registration.
