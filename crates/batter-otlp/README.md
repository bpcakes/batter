# batter-otlp

Optional bounded OTLP/HTTP metrics exporter for [`batter-core`](../batter-core/README.md)'s
protected service lifecycle (`service::start` / `service::start_with_readiness`),
also exposed as `batter::otlp`.

`prepare(endpoint, service_name, Schedule::new(...)?)` validates an `/v1/metrics`
endpoint (rejecting ambient `OTEL_*` environment variables), configures a fixed
HTTP/1.1 *ring* rustls + bundled WebPKI client without installing a process
crypto provider, and exports only Batter's bounded-cardinality metric catalog
with a final post-shutdown flush allowance.

Follows the workspace's [Unix-only platform policy](../../README.md#platform-support).
Full contracts live in rustdoc and `tests/service.rs`.

```sh
cargo test -p batter-otlp --locked
```

Version 0.0.1; Rust 1.100.0 minimum; MIT licensed.
