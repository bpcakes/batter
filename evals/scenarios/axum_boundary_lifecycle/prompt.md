# Task: HTTP Service Boundary, Readiness Gating, and LIFO Cleanup

Implement `build_service` in `src/lib.rs` using the `batter` crate (public facade docs are available in `docs/batter_facade_lib.rs`).

## Requirements

1. Construct an unapproved lifecycle pair (`ShutdownHandle` + `ReadinessApproval`) so the service starts **not ready** until the caller explicitly approves readiness.
2. Assemble an HTTP boundary (`AssembledHttp`) with:
   - A liveness probe at `/live` (always 200 while the process is alive).
   - A lifecycle-backed readiness probe at `/ready` (503 before readiness approval and immediately 503 once shutdown is requested; 200 while ready).
   - A `/work` GET route governed by `request_budget`, which runs a bounded operation (`work_delay`) under the admitted request context and returns `200 OK` (`"ok"`) on completion, or renders the request's interruption responder if cancelled or timed out.
3. Register two cleanup finalizers in `CleanupStack` in order: first `"cache"`, then `"pool"`. Each finalizer appends its name to `cleanup_log` when `CleanupStack::close` runs (resulting in LIFO order: `["pool", "cache"]`).
4. Do not use `low_level::*` escape hatches, raw `tokio::spawn`, or `#[allow(unused_must_use)]`. Keep `cargo check --lib` warning-free (`warnings = "deny"`).
