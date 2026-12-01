# batter-runlimit

Optional Batter adapter for the native [`runlimit`](../../runlimit/README.md)
packages, also exposed as `batter::runlimit`. Features (`memory`, `postgres`,
`axum`, `native-http`, `native-axum`) are independent and off by default.

## Capabilities

- **Atomic quota-before-work (`Quota`)**: evaluates a validated `Checks` batch
  under the caller's `OperationContext` before invoking the work factory; quota
  denials and backend errors prevent work, and grants are never automatically
  refunded on later cancellation or failure.
- **Authenticated HTTP assembly (`http::HttpQuota`, feature `axum`)**: enforces
  admission before authentication and quota before body extraction, derives
  policy-bound subject keys inside the boundary, exposes `Authenticated<P>` to
  handlers, supports admission-exempt literal `PublicProbes`, and provides a
  `RouterClient`-backed `TestClient`.
- **Supervised PostgreSQL maintenance (`maintenance::register_in`, feature `postgres`)**:
  registers native expired-row cleanup as a Batter `periodic` component before
  returning `MaintainedLimiter`.
- **Outcome-aware authentication attempts (`attempts::AttemptRunner`, feature `postgres`)**:
  pairs native attempt reservation, out-of-transaction verification, and
  profiled `batter-sqlx` atomic completion.
- **Native reachability**: re-exports `native`, `memory`, `postgres`, and
  `native_transport::{http, axum}` with identical type identity.

Quota algorithms, policy validation, and storage remain in `runlimit/`
([ADR-012](../../docs/adr/012-native-runlimit-workspace.md)). This crate follows
the workspace's [Unix-only platform policy](../../README.md#platform-support).
Full contracts live in rustdoc and `crates/batter/examples/quota_service.rs`.

```sh
cargo test -p batter-runlimit --all-features --locked
cargo run -p batter --features runlimit-memory,runlimit-axum --example quota_service
```

Version 0.0.1; Rust 1.100.0 minimum; MIT licensed.
