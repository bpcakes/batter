# batter-core

Core native Rust/Tokio operational primitives for Batter: process lifecycle
(`lifecycle`), protected service startup (`startup`, `service`), finite commands
(`command`), serial periodic maintenance (`periodic`), deadlines and work/finalization
phases (`operation`), explicit replay (`retry`), async and blocking concurrency
limits (`admission`), sequential health sampling and readiness (`health`,
`readiness`), LIFO finalizers (`cleanup`), explicit settings (`settings`),
payload-free panic hooks (`panic_hook`), and scoped tracing/metrics (`telemetry`).

Application futures and domain errors stay concrete; this crate has no HTTP or
database dependencies. Most consumers import these APIs through the
[`batter`](../batter/README.md) facade.

This crate follows the workspace's [Unix-only platform policy](../../README.md#platform-support).
Detailed contracts, caller obligations, and examples live in rustdoc and
`crates/batter/examples/`.

```rust
use batter_core::operation::OperationOwner;
use std::time::Duration;

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    let context = OperationOwner::new(Duration::from_secs(2))?.into_context();
    let count = context.run("example.read", |_| async {
        Ok::<_, std::io::Error>(42)
    }).await?;
    assert_eq!(count, 42);
    Ok(())
}
```

```sh
cargo test -p batter-core --all-features --locked
cargo test -p batter-core --doc --locked
```

Version 0.0.1; Rust 1.100.0 minimum; MIT licensed.
