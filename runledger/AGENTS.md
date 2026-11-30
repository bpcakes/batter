# Native Runledger packages

Follow the root Batter guide and nearest package guide. These five packages own
native durable jobs, persistence, supervision, test support and the operator TUI.
They are members of the root Cargo workspace, not an independent nested workspace.
They must not depend on the Batter facade. Preserve package names, native public
contracts, strict package lint policy, coordinated version 0.13.0, and
publication restricted to crates.io.

`batter-runledger` reexports the four library packages as
`batter::runledger::native::{core, postgres, runtime, test_support}`, the last
behind an opt-in feature. That is reachability for consumers, not a dependency on
the facade and not a transfer of ownership: durable job policy, persistence,
scheduling, descendant supervision and Docker provisioning stay here. Renaming or
removing a public native item still changes the facade's surface, so treat these
packages' public APIs as consumer-facing. Public cuts follow the root guide's
hard-cut rule: break the API without a `#[deprecated]` shim or alias. The
deprecated items that remain predate that rule and are tracked for removal as
`batter-cmuo`. `runledger-tui` is binary-only and has no namespace.
`runledger-postgres` re-exports the `batter-sqlx` atomic outcome and policy types
(`PgAtomicError`, `PgCommitNotSubmitted`, `PgFailurePolicy` and their causes)
unchanged, so whether a workflow never submitted `COMMIT` is decided only by the
foundation runner; its native `Error::CommitUnconfirmed` is a separate type for
Runledger's own internal transactions.

PostgreSQL 18 is the authoritative database baseline. Native database tests use
`runledger-test-support` and Docker's `postgres:18` image by default. Record exact
server versions with live evidence; other PostgreSQL majors remain unverified.
Batter's own SQLx fixture provisioning remains external and separate.

`migrations/` is the canonical native schema source. Never rewrite applied SQL.
A migration that builds an index on an existing, possibly populated table
must declare it in `runledger-postgres/src/migrations/online.rs` so the
protected runner builds it with `CREATE INDEX CONCURRENTLY`; spell the
statement with `IF NOT EXISTS` so external tooling can adopt a prebuilt index.
Keep `runledger-postgres/migrations/` and `runledger-test-support/migrations/`
identical. Keep canonical `.sqlx/` synchronized with each checked-query package's
copy. Do not delete tests or bypass container lifecycle checks to make migration
verification pass. See the root testing guide and [import provenance](IMPORT.md).

Use the root Beads tracker; the old repository's tracker/plans remain historical
upstream records. Run commands from the Batter root. Root verification includes
native packages; use `cargo test -p runledger-core -p runledger-postgres
-p runledger-runtime -p runledger-test-support -p runledger-tui --locked` for the
focused native suite. Publication/deployment still needs an explicit decision.
