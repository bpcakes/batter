# ADR-013: Managed database objects after migrations

## Status

Accepted, 2026-10-15 (`batter-54d0`). Amended 2026-10-16 (`batter-n2s1`,
constraint triggers), 2026-10-26 (`batter-aouh`, scoped application SQL before
commit), and 2026-11-05 (`batter-ofom`, release-revision fencing). API shape
follows [ADR-010](010-agent-only-consumption.md); exact item contracts live in
`batter_sqlx::managed` and `batter_sqlx::verification` rustdoc.

## Context

Storing PostgreSQL routines and triggers inside forward-only SQLx migrations
forces every edit to copy whole object bodies into an append-only log, hides
diffs from review, and lets parallel branches silently overwrite each other.
Because SQL-language routines validate against catalog tables at creation and
triggers bind routines created alongside them, repeatable object definitions
must run *after* migrations and *before* serving verification. Ordering apply
after migrations, atomicity, revision fencing, and an explicit `PUBLIC`
`EXECUTE` policy are library-enforceable lifecycle invariants under ADR-010.

## Decision

`batter-sqlx` applies and verifies a consumer-declared manifest of PostgreSQL
functions, procedures, plain triggers, and constraint triggers. Migrations
continue to own tables, columns, constraints, policies, and data migrations;
applications continue to own object SQL source, ownership transfer, non-`PUBLIC`
grants, revision numbering, and rollout policy.

### Manifest and combined entry point

- `managed::ManagedObjectManifest::new(revision, ledger, public_execute, objects, retirements)`
  validates bounds (up to 10,000 entries + retirements, 1 MiB per source, 64 MiB
  total), rejects temporary namespaces and the SQLx ledger name, enforces single
  statement lexical headers matching each declared kind (`CREATE OR REPLACE` for
  routines/plain triggers; `CREATE CONSTRAINT TRIGGER` without `OR REPLACE` for
  constraint triggers), requires an explicit `PublicExecute` policy (`Revoke` or
  `Unmanaged`), and computes a deterministic `ManagedObjectDigest`.
- Apply exists **only** combined with migrations on one lease:
  `PgLease::migrate_and_apply(migrator, &manifest)` and
  `PgLease::migrate_and_apply_with(migrator, &manifest, callback)`. There is no
  apply-only entry point. One session advisory lock keyed by the ledger spans
  migrations and object apply so concurrent appliers cannot interleave.

### Apply, trigger locking, and release fencing

1. **Ledger & release fence**: A single `READ COMMITTED` transaction creates or
   validates the six-column ledger (`identity`, `kind`, `source_checksum`,
   `rendered_checksum`, `applied_at`, `release_revision`), locks it
   `ACCESS EXCLUSIVE`, upgrades legacy five-column ledgers only when the
   baseline digest matches, and rejects lower revisions or equal revisions with
   a different `ManagedObjectDigest`.
2. **Deadlock-safe trigger locking & retirement**: Before any DDL, apply gathers
   every table (and partition tree via `pg_inherits`) affected by pending
   trigger drops or replacements, acquiring locks via savepointed `NOWAIT`
   retries without holding partial table locks while waiting. Under the lock,
   retired triggers and triggers changing between plain and constraint kinds are
   re-read and dropped only when the live kind and relation match, never with
   `CASCADE`. Retired routines are dropped next.
3. **Creation & catalog verification**: New, changed, or drifted routines run
   before triggers, under canonical rendering settings for library inspection
   and session settings for consumer SQL. Every executed statement must write
   its declared catalog identity (`xmin` in current transaction), and
   `PublicExecute::Revoke` verifies `PUBLIC` holds no `EXECUTE` after revoking.
4. **Scoped application SQL (`migrate_and_apply_with`)**: Optional consumer SQL
   (such as ownership transfers and role grants) runs over `PgScopedSql` after
   managed definitions exist and before `COMMIT`. Deferred triggers are fired
   and catalog definitions, `PUBLIC` policy, ledger rows, and transaction
   continuity are re-verified before commit so the callback cannot alter managed
   definitions or escape the transaction.

### Read-only verification and limits

`VerificationPlan::managed_objects(&manifest)` acquires `ACCESS SHARE` on the
ledger before its `REPEATABLE READ` snapshot so catalog-cache deparser reads
serialize cleanly with `migrate_and_apply`, reporting missing/malformed ledgers,
revision or digest mismatches, drifted or missing live definitions, remaining
retired objects, and `PUBLIC` `EXECUTE` violations.

Routine signature/return-type changes that PostgreSQL cannot `CREATE OR REPLACE`
still require a forward migration drop before creation; unconfirmed `COMMIT`
remains uncertain (`ManagedApplyError::CommitUnconfirmed`) and never proves
remote rollback.
