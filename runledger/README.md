# Runledger

Durable jobs, workflows and worker supervision for PostgreSQL 18+. The native [producer](runledger-runtime/examples/producer_worker/producer.rs) and [worker](runledger-runtime/examples/producer_worker/worker.rs) share a [job specification](runledger-runtime/examples/producer_worker/shared.rs) and [database setup](runledger-runtime/examples/support/database.rs).

With `DATABASE_URL` set to the local database, start the worker in one terminal and enqueue from another.

```sh
cargo run -p runledger-runtime --example worker
cargo run -p runledger-runtime --example producer -- Ada greeting:1
```

The operator TUI runs with `cargo run -p runledger-tui -- --scope global`. [Runtime rustdoc](runledger-runtime/src/lib.rs) · [Import provenance](IMPORT.md) · [License](LICENSE)
