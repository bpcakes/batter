# Current PostgreSQL objects

Use `batter schema` for the database shape after application setup. Use [migration history](README.md) to understand a backfill, a rollout decision, or how that shape changed.

```sh
batter schema refresh
batter schema status
batter schema table public.accounts
batter schema table public.accounts --constraints --indexes --references
batter schema table public.accounts --triggers --policies
batter schema search accounts --limit 10
batter schema routine 'public.balance(uuid)'
batter schema view public.balances
```

Pass `--dir <path>` to target a project directory other than the current directory. Only `refresh` runs the project's executable. Run it in a trusted checkout. All other commands work offline against the local, ignored `target/batter/schema.json`. A missing, invalid or stale index fails the lookup. Refresh after changing schema inputs. Keep `target/` ignored and out of shared caches. The index contains routine bodies, policies and other definitions.

Each table lookup shows the current source revision, relation, kind (for non-plain relations), row security (for tables), columns (including `NOT NULL NOT VALID` when unvalidated), defaults, generated and identity attributes, primary key and partition clauses. `--references` includes both directions of logical foreign keys, and `--constraints` preserves unvalidated `NOT NULL` constraints alongside checks, uniques and foreign keys. Routine signatures accept PostgreSQL display types or catalog names such as `int8`. Include the schema and all input argument types to select the exact overload. `search` reports each match's kind, matches routine catalog identities as well as display signatures, and notes when `--limit` truncates text output. Use `--json` for one JSON result per line, including when passing several table names. Extension-owned relations and routines in user schemas are excluded from the index.

## Project configuration

Add `batter.json` at the project root. Supply the actual inputs to your setup. Paths are relative to that root, must match the on-disk spelling (including case), must not traverse symlinks and must not overlap `target/batter` (including filesystem aliases). Only list source directories, files and dependency locks, since directory contents are hashed recursively, including untracked and ignored files and the owner executable bit. Nested `.git` entries are skipped. Duplicate JSON keys in `ledgers` and `managed` are rejected.

```json
{
  "schema": {
    "project": "shop",
    "postgres_major": 18,
    "setup": "scripts/schema-index.sh",
    "setup_revision": "bootstrap-v1",
    "dependencies": ["Cargo.lock", "Cargo.toml"],
    "inputs": ["crates/database/build.rs", "crates/database/src", "scripts/with-postgres.sh"],
    "ledgers": {
      "public._sqlx_migrations": { "catalogs": ["migrations"] },
      "jobs._sqlx_migrations": { "catalogs": [], "includes_dependencies": true }
    },
    "managed": {
      "public": {
        "routines": "objects/routines",
        "triggers": ["objects/triggers", "objects/constraint_triggers"]
      }
    }
  }
}
```

- Use one entry per SQLx ledger, with simple lowercase schema and table names. List each local [adopted catalog](../batter-migrations/README.md) at most once across all ledgers. Only declare `includes_dependencies` when the runner also applies migrations supplied by dependencies. The example uses a separate dependency ledger. With a shared ledger add that flag to the application entry instead.
- The query records all versions, success flags and checksums from each ledger (`FROM ONLY`) with `row_security = off`, failing if a policy would filter a ledger. The CLI requires successful rows and exact lowercase SHA-384 matches for every local forward migration with stock SQLx checksums. A dependency ledger must have additional successful rows. The consumer runner is responsible for validating those versions against its pinned dependencies.
- `managed` is optional. Its `routines` and `triggers` paths must be directories. For source links use `name(arg1,arg2).sql` with PostgreSQL catalog type names such as `int8` and `_uuid`, and `table.trigger.sql` for triggers. Include any other managed sources in `inputs`.
- The index records the generator format, query digest, PostgreSQL major, setup revision, configuration, executable and input digests, dependency and managed-source digests, and ordered filenames and checksums per ledger. Update `setup_revision` when external setup behavior changes. Git revisions label results. Uncommitted or ignored inputs get a dirty suffix, while ignored non-SQL files in migration catalogs do not. Inputs inside or containing a nested Git repository or submodule get a worktree label instead. A commit unrelated to the schema can reuse an index with identical inputs.

## Disposable setup contract

The consumer owns creation and teardown of a fresh PostgreSQL 18 or newer instance. Batter starts the configured executable with a multi-statement read-only SQL script on stdin (`BEGIN ...; SET LOCAL ...; SELECT ...; COMMIT;`). The executable runs the application's actual setup, including dependency migrations, managed objects and role grants. Then it executes the supplied script quietly in that database (suppressing command tags such as `BEGIN`/`SET`/`COMMIT`) and emits only the single JSON result on stdout. Send diagnostics to stderr. Return a failure if setup, capture or cleanup fails.

For example, the outer executable can call an existing helper that always creates a temporary cluster, sets `TEST_DATABASE_URL`, runs the inner command and removes the cluster on exit.

```sh
#!/bin/sh
set -eu
exec scripts/with-postgres.sh scripts/capture-schema.sh
```

The inner script is application-specific. Add it and the bootstrap sources to `inputs`.

```sh
#!/bin/sh
set -eu
: "${TEST_DATABASE_URL:?expected a new disposable database}"
DATABASE_URL="$TEST_DATABASE_URL" scripts/bootstrap </dev/null >&2
exec psql -XAtqw -v ON_ERROR_STOP=1 "$TEST_DATABASE_URL"
```

Keep the adapter independent of developer database settings and dotenv files. The CLI starts the setup with a cleared environment containing only non-`PG*`, non-`*DATABASE_URL` inherited variables plus `SQLX_OFFLINE=true`. It locks `target/batter/schema.lock`, re-checks all inputs after capture (reusing verified migration packs), fsyncs and atomically replaces the previous index only on success.

The [live test fixture](tests/fixtures/postgres.sh) uses an isolated PostgreSQL 18 container. Run `cargo test --locked -p batter-cli --test schema -- --include-ignored` with Docker and the local `postgres:18` image.
