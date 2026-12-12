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

Only `refresh` runs the project's executable. Run it in a trusted checkout. All other commands work offline against the local, ignored `target/batter/schema.json`. A missing, invalid or stale index fails the lookup. Refresh after changing schema inputs. Keep `target/` ignored and out of shared caches. The index contains routine bodies, policies and other definitions.

Each table lookup shows the current source revision, relation, row security, columns, defaults, generated and identity attributes and primary key. `--references` includes both directions of foreign keys. Routine signatures accept PostgreSQL display types or catalog names such as `int8`. Include the schema and all input argument types to select the exact overload. Use `--json` for one JSON result per line, including when passing several table names.

## Project configuration

Add `batter.json` at the project root. Supply the actual inputs to your setup. Paths are relative to that root. Only list source directories, files and dependency locks, since directory contents are hashed recursively, including untracked files.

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

- Use one entry per SQLx ledger, with simple lowercase schema and table names. List each local [adopted catalog](../batter-migrations/README.md) exactly once in its ledger. Only declare `includes_dependencies` when the runner also applies migrations supplied by dependencies. The example uses a separate dependency ledger. With a shared ledger add that flag to the application entry instead.
- The query records all versions, success flags and checksums from each ledger. The CLI requires successful rows and exact SHA-384 matches for every local forward migration with stock SQLx checksums. A dependency ledger must have additional successful rows. The consumer runner is responsible for validating those versions against its pinned dependencies.
- `managed` is optional. For source links use `name(arg1,arg2).sql` with PostgreSQL catalog type names such as `int8` and `_uuid`, and `table.trigger.sql` for triggers. Include any other managed sources in `inputs`.
- The index records the generator format, query digest, PostgreSQL major, setup revision, configuration, executable and input digests, dependency and managed-source digests, and ordered filenames and checksums per ledger. Update `setup_revision` when external setup behavior changes. Git revisions label results. Uncommitted inputs get a dirty suffix. A commit unrelated to the schema can reuse an index with identical inputs.

## Disposable setup contract

The consumer owns creation and teardown of a fresh PostgreSQL 18 or newer instance. Batter starts the configured executable with a read-only SQL query on stdin. The executable runs the application's actual setup, including dependency migrations, managed objects and role grants. Then it executes the supplied query in that database and emits only the single JSON result on stdout. Send diagnostics to stderr. Return a failure if setup, capture or cleanup fails.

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

Keep the adapter independent of developer database settings and dotenv files. The CLI clears inherited `PG*` and `*DATABASE_URL` variables and sets `SQLX_OFFLINE=true`. It checks all inputs again after capture and atomically replaces the previous index only on success.

The [live test fixture](tests/fixtures/postgres.sh) uses an isolated PostgreSQL 18 container. Run `cargo test --locked -p batter-cli --test schema -- --include-ignored` with Docker and the local `postgres:18` image.
