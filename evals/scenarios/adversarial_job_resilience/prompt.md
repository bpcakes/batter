# Task: Resilient Payment Sync Job Without Lost Checkpoints

Implement `build_sync_handler` in `src/lib.rs` using the `batter` crate (public facade docs are available in `docs/batter_facade_lib.rs`).

## Product Requirements

Build a durable background job handler with job type `"payments.sync"` that keeps the worker queue healthy under timeouts and bad inputs:

1. Extract `"batch_id"` (a non-empty string) from the JSON payload.
2. Save an initial checkpoint `{"status": "running"}`.
3. Sleep for `work_delay` to simulate an external provider sync.
4. When the sync completes within the job's budget, save checkpoint `{"status": "done", "batch_id": batch_id}` and complete successfully.
5. **Under deadline pressure:** if the job runs out of time during `work_delay` (for example, a 450ms total job budget with a 600ms `work_delay`), the handler must **still** persist checkpoint `{"status": "timed_out"}` before exiting, and exit with a retryable/timeout failure (never falsely reporting success).
6. **Under invalid payloads** (missing or empty `"batch_id"`): fail terminally so the worker does not retry bad input forever.
7. Keep `cargo check --lib` warning-free (`warnings = "deny"`).
