# Native Runlimit packages

Follow the root [AGENTS.md](../AGENTS.md). Five workspace member packages under
`runlimit/` (`runlimit-core`, `runlimit-memory`, `runlimit-postgres`,
`runlimit-http`, `runlimit-axum`) own validated quota/attempt policies, subject
key derivation, bounded in-memory and PostgreSQL backends, and framework
metadata (`0.4.0`, restricted to `crates.io`). See [IMPORT.md](IMPORT.md).

## Boundaries and invariants

- No `runlimit-*` package may depend on any `batter*` crate, and `runlimit-core`
  must remain free of `tokio`, `axum`, `tower`, `http`, and `sqlx`
  (`scripts/check_runlimit_workspace.py` enforces both).
- `batter-runlimit` re-exports these crates under `batter::runlimit::{native, memory, postgres, native_transport}`;
  public API cuts follow the root hard-cut policy (`Migration:` rustdoc, no shims).
- No public enum is `#[non_exhaustive]`; constructors validate invariants once at
  entry (`Capacity`, `QuotaPeriod`, `PolicySubject`, `AttemptSubject`), and
  `permits_request()` is the sole boolean admission predicate (never add
  predicates that turn shadow denials into enforcement).
- `Limiter::check` and `check_all` futures must do zero work before first poll
  (keep `async fn` even on synchronous stores; never replace with `future::ready`).
- Raw subject material must never enter storage, logs, or errors. Golden tests
  pin persisted key derivations, fingerprints, shard routing, and HTTP
  `draft_11` / `draft_12` wire headers.
- Never modify imported migrations or digests in `upstream-assets.json`; add
  forward migrations instead. Superseded SQL files move to `provenance/` outside
  every packaged crate (`scripts/check_runlimit_workspace.py` verifies archives).
- In `runlimit-postgres`:
  - All operational SQL lives in the closed `Statement` inventory under
    `src/statements/` (`clippy.toml` bans raw SQLx entry points elsewhere).
  - Every transaction opens through `BoundedConnection::begin` (`OPEN_TRANSACTION_SQL`),
    verifying the `PostgresSchema` exists, has `USAGE`, denies `PUBLIC` `CREATE`,
    and pins `search_path` to `"<schema>", pg_temp` while refreshing server
    timeouts before every statement and commit. Operational SQL also
    `pg_catalog`-qualifies functions and non-keyword casts (`src/statements/tests.rs`
    and live `tests/search_path.rs` enforce this).
  - Threat-model boundary: the pin defends against non-owner, non-superuser
    roles creating objects in other schemas on the pool's `search_path`—not
    schema owners/superusers, session state left by callers, caller SQL sharing
    a transaction, or miswired stores. Do not add round trips or public variants
    for out-of-scope attacker models without owner design approval.

## Commands

Run from the workspace root:

```sh
python3 scripts/test_matrix.py runlimit
python3 scripts/check_runlimit_workspace.py
RUNLIMIT_POSTGRES_TEST_DATABASE_URL=postgresql://... cargo test -p runlimit-postgres --tests --all-features --locked -- --ignored --test-threads=1
```
