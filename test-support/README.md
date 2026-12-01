# Private repository test machinery

`process/` holds private `std`-only Unix subprocess launch, output capture,
`tracing` test-dispatch bootstrapping (`dispatch.rs`, `capture.rs`), owned event
snapshots (`events.rs`), and mode-`0700` temporary directories (`temp_dir.rs`).

It is **not** a Cargo package or public API; integration tests in `batter-core`,
`batter-axum`, `batter-runlimit`, `crates/batter/examples/http_service/`, and
`examples/reference-service` include these files directly via `#[path]`. Check
`git grep -l 'test-support/' -- '*.rs'` and preserve the workspace-relative
directory layout before moving consumers or shared files.
