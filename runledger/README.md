# Runledger

Durable jobs, workflows and worker supervision for PostgreSQL 18+. The native [producer](runledger-runtime/examples/producer_worker/producer.rs) and [worker](runledger-runtime/examples/producer_worker/worker.rs) share a [job specification](runledger-runtime/examples/producer_worker/shared.rs) and [database setup](runledger-runtime/examples/support/database.rs).

With `DATABASE_URL` set to the local database, start the worker in one terminal and enqueue from another.

```sh
cargo run -p runledger-runtime --example worker
cargo run -p runledger-runtime --example producer -- Ada greeting:1
```

The operator TUI runs with `cargo run -p runledger-tui -- --scope global`. [Runtime rustdoc](runledger-runtime/src/lib.rs) · [Import provenance](IMPORT.md) · [License](LICENSE)

## Enqueue intents and job retention

Record intents before taking any job locks in a `READ COMMITTED` transaction. Recording never locks job definitions. A concurrent recorder with the same job type, organization and idempotency key may have to wait for the first transaction to finish. Budget for that wait. The shared key lock prevents deletion while allowing promotion to update the status.

Promotion checks eligibility before opening a transaction. Work that arrives after an idle check waits for the next pass. A busy pass holds a shared retention fence and uses a savepoint per intent. The batch cap of 24 keeps retries within PostgreSQL’s cached subtransaction limit. The metrics API counts retries and age only for pending intents. Use the list API for terminal history older than 24 hours.

The application schedules retention. A cutoff can remove old promoted intents independently. To delete jobs and their links atomically, select up to 1,000 job IDs **without locking rows**, then call `delete_promoted_job_enqueue_intents_for_jobs_tx` as the first locking operation under `READ COMMITTED`. A promoted intent may point to an older, existing job, so matching cutoffs can miss links. An empty ID list does nothing.

The exclusive fence waits for current promotions and blocks new ones until commit. Cleanup deletes promoted links, leaves pending and conflicted intents alone, then locks jobs in UUID order. Delete the selected jobs and commit promptly. Stronger isolation levels are rejected because their snapshot could miss a promotion that committed while waiting for the fence.

| Operation | Maximum wait with default settings |
| --- | --- |
| Promotion | 5 seconds per lock, 25 seconds for the transaction |
| Atomic retention | 30 seconds for the fence, 5 seconds per subsequent lock, 35 seconds per statement during cleanup |

Stricter timeouts still apply. A promotion fence timeout aborts the pass. If the transaction timeout expires, PostgreSQL terminates the session and SQLx drops the connection. Retry the pass. On a retention timeout or deadlock, roll back and retry the entire transaction.

## Integration tests

Run `cargo test --locked -p runledger-postgres --test jobs job_continuation::` to exercise one module. Run `cargo test --locked -p runledger-postgres -p runledger-runtime --tests` for both packages.

Each test gets its own database. Tests in one binary share a Docker server and clone databases from sealed migration templates. With `RUNLEDGER_TEST_ADMIN_DATABASE_URL` set, migrations run separately for each test on that server.

Both packages list their test binaries in `Cargo.toml`. Add new integration modules to one suite root, such as `runledger-postgres/tests/jobs.rs`. Run `python3 scripts/check_runledger_workspace.py` to verify registration.
