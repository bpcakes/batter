# batter

The facade exposes the operational core and opt-in adapters for Rust/Tokio applications. The [runnable examples](examples) exercise the facade under its Cargo features. [Crate rustdoc](src/lib.rs)

Enable `flags` for declared [flags and kill switches](../batter-flags/README.md). Add `flags-postgres` for the control plane, `flags-axum` for route groups, `flags-runledger` for jobs or `flags-test-support` for test fixtures. See the [rollout example](examples/rollout.rs) and [operator command](../batter-flags-cli/README.md).
