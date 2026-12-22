# batter-sqlx

SQLx integration for PostgreSQL 18+, including profiled pools, atomic work, checked scalar and execute decision queries, and schema verification. The `test-support` feature provides database fixtures. [Crate rustdoc](src/lib.rs)

Atomic runners on `PgProfiledPool` return only confirmed commits. Release has the pool's acquisition time budget for session reset, profile verification and SQLx's ping. Failed or overdue cleanup discards the connection. A raw `PgPool` still loses the connection on every atomic outcome, even with an explicit profile.

Drain existing pools before changing PostgreSQL composite layouts in place. SQLx 0.9.1 retains type metadata by OID across statement cache resets, so a warm connection may decode the new layout with its old description.

## Plans kept between checkouts

The release reset clears session settings, roles, locks, temporary objects and prepared statements. On PostgreSQL 18.6 and later it keeps the plans of statements inside routines. PostgreSQL plans such a statement again when its `search_path`, role, role memberships, `row_security` or an object it uses has changed. Older servers discard the plans on every return.

A kept plan lasts until the connection closes, so set `max_lifetime` and check that no routine relies on being planned again:

- An `IMMUTABLE` routine must not read a setting, the clock or a table. The planner stores its result in the plan.
- Do not write `'now'`, `'today'` or a `timestamptz` literal without an offset inside a routine. PostgreSQL converts it once, under the `TimeZone` of the first caller.
- Drain pools before changing a column's type. PL/pgSQL expressions on a record field, such as `NEW.amount`, keep the earlier type and fail.
- A `BEFORE ROW` trigger that a cascading foreign key can fire must not read a table under forced row-level security. The cascade runs as the table owner without that security, and the owner's later calls could reuse the plan.
- Foreign-key checks and routine statements can keep a generic plan while a table grows. `ANALYZE` causes a new one.

## Prepared statements kept between checkouts

By default the release reset also clears SQLx's prepared statements, so the first use of a query in each checkout costs two round trips: one to prepare it and one to run it. `PgSessionProfile::with_kept_prepared_statements` keeps them, and a repeated query then costs one. It applies only to connections returned to a `PgProfiledPool`, on PostgreSQL 18.6 and later. Older servers still clear them, and so does 19.0, whose version SQLx cannot tell from a beta without the needed fix. The same servers discard routine plans.

Settings, roles, locks and temporary objects are cleared as before. The reset compares the server's statements with SQLx's cache and clears both when they differ, for example after SQL `PREPARE`, `DEALLOCATE` or `DISCARD ALL`. Statements are always cleared for a profile with a role or schema name that is not ASCII, and where `EXECUTE` on `pg_advisory_unlock_all()` is revoked.

Check these before you turn it on:

- **Schema changes.** A kept query whose result columns change type, or gain a column through `SELECT *`, fails once with `0A000` inside a transaction. Batter then retires that connection. During a rolling release each open connection can fail this way once, so list columns explicitly and drain pools before changing a column's type.
- **Date and time literals.** A kept query must not contain `'now'`, `'today'` or a literal that depends on `TimeZone` or `DateStyle`. PostgreSQL converts it once, when the statement is prepared. Use `now()`, `CURRENT_DATE` or a parameter.
- **Parameter types.** SQLx finds a cached statement by its SQL text alone. Two call sites that send the same text with different Rust parameter types share one statement, and PostgreSQL reads the second one's bytes as the first one's types. The checked macros reject this at compile time unless the argument has an `as` cast or the macro is an `_unchecked` one. Look for it there and in `sqlx::query` calls. The number of parameters must match too. A `sqlx::query` call that binds a value its text does not use makes the next call with that text fail with `08P01`. Test helpers that run a list of statements with the same binds often do this.
- **Named types.** SQLx also keeps its map from type names to OIDs. Drain pools before you drop, recreate or rename an enum or composite type that a query binds. Until then such a query fails with a type error each time it runs on a kept connection.
- **Plans.** After five executions PostgreSQL may keep a generic plan for the query itself, not only for statements inside routines. A query without parameters keeps its first plan at once. Test the queries that depend on their parameter values, or set `plan_cache_mode` for them.
- **Memory.** Each connection keeps up to `statement_cache_capacity` statements, 100 by default. A busy connection with more distinct queries than that spends an extra round trip to close the oldest.
