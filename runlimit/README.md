# Runlimit

Five native rate-limiting and authentication-attempt crates in the Batter
workspace ([ADR-012](../docs/adr/012-native-runlimit-workspace.md),
[IMPORT.md](IMPORT.md)). None depends on Batter; [`batter-runlimit`](../crates/batter-runlimit/README.md)
provides the optional Batter operational adapter and facade bridges.

## Crates

| Crate | Role |
| --- | --- |
| `runlimit-core` | Runtime-, transport-, and database-independent validated policies (`FixedWindowPolicy`, `GcraPolicy`, `AttemptPolicy`), keyed subject derivation (`KeyHasher`), and exhaustive decisions. |
| `runlimit-memory` | Bounded sharded in-memory fixed-window, GCRA, and attempt stores. |
| `runlimit-postgres` | Replica-safe PostgreSQL fixed-window, GCRA, and attempt limiters with schema-pinned transactions, migrations, and bounded expired-row cleanup. |
| `runlimit-http` | Framework-neutral IETF `RateLimit` Structured Field encoders (`draft_12` and `draft_11`). |
| `runlimit-axum` | Caller-controlled Axum `RateLimitLayer` and `Admissions` extension. |

Full contracts, wire-header rules, and `Migration:` notes live in each crate's
rustdoc.

## Verification

```sh
python3 scripts/test_matrix.py runlimit
python3 scripts/check_runlimit_workspace.py
```

Version 0.4.0; Rust 1.100.0 minimum; licensed under [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE).
