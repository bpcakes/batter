# Runlimit

Native quota and attempt policies with bounded in-memory and PostgreSQL backends. HTTP header encoding and Axum integration are separate packages. The [decision model](runlimit-core/src/lib.rs) documents admission outcomes.

Run `python3 scripts/test_matrix.py runlimit` to exercise the native packages. [Import provenance](IMPORT.md) · [MIT](LICENSE-MIT) · [Apache 2.0](LICENSE-APACHE)

## PostgreSQL admission

To bound the number of checks waiting for a connection or using one, create one admission limit per process and share it with the limiters that use that budget.

```rust
use runlimit_postgres::{PostgresAdmissionLimit, PostgresLimiter, attempts::PostgresAttemptLimiter};

let limit = PostgresAdmissionLimit::new(max_in_flight)?;
let quotas = PostgresLimiter::new(pool.clone(), schema.clone()).with_admission_limit(limit.clone());
let attempts = PostgresAttemptLimiter::new(pool, schema).with_admission_limit(limit);
```

Each single check, atomic batch, or new attempt reservation takes one permit. When all permits are in use, admission immediately returns `CheckError::Overloaded` with `NotConsumed`. A batch wraps it in `BatchCheckError::Check`. The cap is opt-in. Leave pool capacity for cleanup and attempt completion, which run outside the cap, and budget for the number of service replicas.
