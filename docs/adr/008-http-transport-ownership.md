# ADR-008: Observe HTTP transport lifetimes separately

Accepted 2026-09-10.

The handler’s deadline bounds construction of the HTTP response. Its body, connection and serving task can still be live. Separate observations of each lifetime determine when dependent cleanup is safe. [Loopback tests](../../crates/batter-axum/tests/http_lifetime.rs)
