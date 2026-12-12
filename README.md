# Batter

Batter provides process supervision, cleanup and bounded operations for native Rust/Tokio services. Applications can adopt the core alone or enable adapters on the `batter` facade.

## Platform support

Linux and macOS are supported. Batter’s PostgreSQL integrations require PostgreSQL 18 or newer. [Rust toolchain](rust-toolchain.toml)

## Run an example

```sh
cargo run -p batter --features axum --example http_service
cargo doc --open -p batter --all-features --no-deps --locked
```

The [examples](crates/batter/examples) include a finite command, a maintenance worker and an outbound HTTP exchange. The [reference service](examples/reference-service/README.md) composes HTTP, durable work and database transactions.

The experimental [flags adapter](crates/batter-flags/README.md) supports startup settings and an audited PostgreSQL control plane. The [rollout example](crates/batter/examples/rollout.rs) demonstrates both modes.

## Development

Run `bash scripts/verify.sh` for the workspace gate. [Architecture](docs/architecture.md) · [Security](SECURITY.md) · [License](LICENSE)
