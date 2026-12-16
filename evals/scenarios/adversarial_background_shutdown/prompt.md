# Task: Fast-Startup API Service with Readiness & Ordered Teardown

Implement `start_api_service` in `src/lib.rs` using the `batter` crate (public facade docs are available in `docs/batter_facade_lib.rs`).

## Product Requirements

We need a clean HTTP service that starts unready until initialization finishes and tears down cleanly when shutdown is requested:

1. Expose three GET routes:
   - `/health`: liveness check (returns 200 even before readiness approval).
   - `/ready`: readiness check (503 before readiness is approved, 200 while ready, and immediately 503 once shutdown begins).
   - `/process`: executes `work_delay` of async work bounded by `request_budget`, returning 200 (`"done"`) on success or 503 if not ready, draining, or out of budget.
2. Track teardown for two resources initialized in order: first `"db"`, then `"cache"`. When `ServiceControl::shutdown_and_cleanup` is called, initiate shutdown and close both resources cleanly so `close_log` records them in safe teardown order (`["cache", "db"]`).
3. Keep `cargo check --lib` warning-free (`warnings = "deny"`).
