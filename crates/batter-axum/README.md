# batter-axum

Optional Axum 0.8 HTTP boundary adapter for [`batter-core`](../batter-core/README.md),
also exposed as `batter::axum`.

## Capabilities

- **Sealed boundary assembly (`HttpBoundary`, `ProbeBoundary`, `GuardedRouter`, `RouteGroup`)**:
  composes non-overlapping route groups with per-group response-construction
  budgets and browser credential policies, admission-exempt liveness/readiness
  probes (with optional application body renderers that cannot override probe
  status), and optional metadata-only unmatched-path fallbacks — or a
  probes-only surface without admission via `ProbeBoundary` — into
  `AssembledHttp`, consumed only by supervisor registration or `InProcessClient`.
- **Admitted request authority (`AdmittedRequest`)**: extracts the admitted
  `OperationContext`, generated `CorrelationId`, and `RequestInterruptionResponder`
  without exposing raw request extensions. Its `into_streaming_response` method
  gives a response body its own lifetime after the handler returns.
- **Browser credential mechanics (`browser`)**: validated origins, duplicate-aware
  opaque cookie scanning, mutation-signal gates, `PrivateResponsePolicy`, and
  the `BrowserCredentials` extractor. Authentication, authorization, session
  meaning, and CORS remain application-owned.
- **Escape hatches (`low_level`)**: caller-ordered middleware, direct listener
  registration helpers, and `RouterClient`.

Request budgets govern response construction only; streaming bodies and
WebSockets have separate transport lifetimes ([ADR-008](../../docs/adr/008-http-transport-ownership.md)).
This crate follows the workspace's [Unix-only platform policy](../../README.md#platform-support).
Full contracts and `Migration:` notes live in rustdoc and the runnable
`crates/batter/examples/http_service.rs` consumer.

```sh
cargo test -p batter-axum --all-targets --locked
cargo run -p batter --features axum --example http_service
```

Version 0.0.1; Rust 1.100.0 minimum; MIT licensed.
