# batter-outbound-http

Experimental standalone send-once HTTP/1.1 provider exchange leaf, also exposed
as `batter::outbound_http` ([ADR-015](../../docs/adr/015-outbound-transport-evidence.md)).

## Capabilities

- **Validated origins and bounded requests (`Origin`, `ResponseLimit`, `Client`, `RequestDraft`)**:
  `Origin::https` (private or public HTTPS), `Origin::public_https` (DNS-filtered
  public addresses only), and `Origin::loopback_http`. Fixes *ring* rustls
  (TLS 1.3/1.2, `http/1.1` ALPN, OS certificate verifier for HTTPS), with no
  connection pool, reuse, redirects, proxy lookup, decompression, or automatic
  replay.
- **Owned connection and phase-gated `Exchange`**: drives one fresh TCP/TLS
  connection and hyper HTTP/1.1 handshake inside the exchange future (never
  spawned), gating before `send_request` and on every write/flush above and
  below TLS. Returns exhaustive `NotStarted`, `NotDispatched`, `Unknown`, or
  `Responded` transport evidence.
- **Pre-handoff decision gate (`send_decided`, `DecidedExchange`)**: asks an
  `AsyncFnOnce` application decision after connection setup and before
  `send_request` inside the same exchange future, returning exhaustive
  `NotAsked`, `Undecided`, `Refused`, `AllowedUnsent`, or `Handed` evidence.
- **Zeroized response-body buffers**: zeroes owned body allocations on growth,
  early drop, and final `Bytes` release.
- **Opt-in `operation` feature**: adds `PreparedRequest::send_in` and
  `PreparedRequest::send_decided_in` over
  `batter_core::operation::OperationContext` (selected automatically by
  `batter/outbound-http`); default features have zero Batter dependencies.

Provider status meaning, idempotency keys, dispatch fences, and reconciliation
remain application-owned. Follows the workspace's
[Unix-only platform policy](../../README.md#platform-support). Full contracts
live in rustdoc and `crates/batter/examples/outbound_exchange.rs`.

```sh
cargo test -p batter-outbound-http --all-features --locked
cargo run -p batter --features outbound-http --example outbound_exchange
```

Version 0.0.1; Rust 1.100.0 minimum; MIT licensed.
