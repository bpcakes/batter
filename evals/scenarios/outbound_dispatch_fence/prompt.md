# Task: Safe Outbound Effect Dispatch with Fence Settlement

Implement `dispatch_effect` in `src/lib.rs` using the `batter` crate (public facade docs are available in `docs/batter_facade_lib.rs`).

## Requirements

1. Send a single `POST /v1/effects` JSON request (`{"effect_id": effect_id}`) to the given loopback `target` address within the caller's `OperationContext` budget.
2. Reserve a small finalization slice (`Duration::from_millis(200)`) from the `OperationContext` so outcome recording runs in finalization even if the work phase exhausts its budget.
3. Verify the caller's `lease_is_live` predicate at the last possible moment **after** establishing the connection and **before** handing request bytes off to the peer. If the lease is no longer live, abort without sending request bytes.
4. Settle the dispatch fence according to strict remote-effect safety:
   - Return `FenceState::Released` **only** when it is locally proven that no request bytes were sent to the peer.
   - Return `FenceState::Settled` **only** when the peer returned a `2xx` status **and** a complete response body.
   - Return `FenceState::Held` whenever the peer may have acted (connection reset after write, timeout after handoff, truncated body, or non-2xx response).
5. Never automatically retry an uncertain dispatch, never spawn detached background tasks, and keep `cargo check --lib` warning-free (`warnings = "deny"`).
