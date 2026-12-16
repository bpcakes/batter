# Task: Phased Durable Job with Reserved Finalization & Failure Classification

Implement `BatchJob` (`PhasedJobHandler`) and `build_handler` in `src/lib.rs` using the `batter` crate (public facade docs are available in `docs/batter_facade_lib.rs`).

## Requirements

1. Wrap `BatchJob` in `PhasedJob` with a `250ms` finalization reserve (`Duration::from_millis(250)`), job type `"eval.batch"`.
2. In `work`:
   - Save an initial checkpoint `{"stage": "started"}`.
   - Sleep for `self.work_delay`.
   - Parse `"count"` as a `u64` from the JSON `payload`; if missing or not a `u64`, return an invalid-payload error.
   - Return `Ok(count)`.
3. In `finalize`:
   - Inspect the work phase outcome (`scope.work().classify()`).
   - If work succeeded with `count`: save checkpoint `{"stage": "settled", "count": count}` and return `Ok(JobCompletion::success())`.
   - If work failed or was interrupted (e.g., deadline exceeded): save checkpoint `{"stage": "interrupted"}` and return an error so the job does **not** falsely report success.
4. In `failed`:
   - Classify invalid payload errors as `JobFailure::terminal(...)`.
   - Classify work interruption / timeout / transient failures as `JobFailure::retryable(...)` (or `JobFailure::timeout(...)` for deadline expiry).
5. Keep `cargo check --lib` warning-free (`warnings = "deny"`), with no `low_level::*` escape hatches or raw `tokio::spawn`.
