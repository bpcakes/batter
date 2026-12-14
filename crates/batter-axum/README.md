# batter-axum

Axum integration for request admission, browser origins and supervised serving. Run `cargo run -p batter --features axum --example http_service` for a working service. [Crate rustdoc](src/lib.rs)

An experimental [group gate](src/boundary/gate.rs) captures one value per admitted request before browser mutation checks. `GroupPolicy::browser_gated` also applies private response headers to `HttpFailure::Disabled` responses. See the [flags integration](../batter-flags/README.md#http-route-groups-axum).
