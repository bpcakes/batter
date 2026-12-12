# Native Runledger packages

Follow the root [AGENTS.md](../AGENTS.md). Five workspace member packages under
`runledger/` own durable jobs, PostgreSQL persistence, worker/scheduler/reaper
supervision, container test support, and the read-only operator TUI (`0.13.0`,
restricted to `crates.io`).

## Boundaries and invariants

- Native packages must **never** depend on `batter`. `runledger-postgres` uses
  `batter-sqlx` so native and adapter paths share one SQLx foundation.
- `batter-runledger` re-exports the four library crates under
  `batter::runledger::native::*` for single-dependency reachability; durable
  policy, persistence, and descendant supervision remain owned here.
- Public API cuts follow the root hard-cut policy: break cleanly without new
  `#[deprecated]` shims and add `Migration:` notes in replacement rustdoc
  (existing deprecations are tracked under `batter-cmuo`).
- PostgreSQL 18 is required (`postgres:18` via `runledger-test-support`).
- `migrations/` is canonical; never rewrite applied SQL. Any index added to an
  existing table must be registered in `runledger-postgres/src/migrations/online.rs`
  for `CREATE INDEX CONCURRENTLY` (`IF NOT EXISTS`). Keep bundled copies in
  `runledger-postgres/migrations/`, `runledger-test-support/migrations/`, and
  `.sqlx/` query caches identical (`scripts/check_runledger_workspace.py`
  verifies this, along with the four compiled snippets in `README.md`). See
  [IMPORT.md](IMPORT.md) for provenance.

For changes to lease handoff, follow the [model and PostgreSQL verification skill](../.claude/skills/verify-runledger-lease-handoff/SKILL.md).

## Commands

Run from the workspace root:

```sh
cargo test -p runledger-core -p runledger-postgres -p runledger-runtime -p runledger-test-support -p runledger-tui --locked
python3 scripts/check_runledger_workspace.py
python3 scripts/refresh_runledger_sqlx.py # requires live PostgreSQL 18 DATABASE_URL when queries/migrations change
```
