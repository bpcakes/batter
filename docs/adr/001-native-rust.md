# ADR-001: Native Rust, not an Effect port

Accepted 2026-09-07.

Batter adopted native Rust composition because its consumers already express dependencies with constructors, errors with `Result`, and work with Tokio futures. A shared application root would also have to own the consumers’ differing configuration and shutdown policies.
