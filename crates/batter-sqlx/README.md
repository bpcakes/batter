# batter-sqlx

SQLx integration for PostgreSQL 18+, including profiled pools, atomic work, checked scalar and execute decision queries, and schema verification. The `test-support` feature provides database fixtures. [Crate rustdoc](src/lib.rs)

Atomic runners on `PgProfiledPool` return only confirmed commits. Release has the pool's acquisition time budget for session reset, profile verification and SQLx's ping. Failed or overdue cleanup discards the connection. A raw `PgPool` still loses the connection on every atomic outcome, even with an explicit profile.

Drain existing pools before changing PostgreSQL composite layouts in place. SQLx 0.9.1 retains type metadata by OID across statement cache resets, so a warm connection may decode the new layout with its old description.

## Plans kept between checkouts

The release reset clears session settings, roles, locks, temporary objects and prepared statements. On verified PostgreSQL 18.6–18.x, 19.1+ and 20.0+ releases, `PgProfiledPool` release resets (and direct `PgSessionProfile::reset_and_apply`) keep the plans of statements inside routines. Older servers, PostgreSQL 19.0 (which shares SQLx's `190000` startup version with `19beta*`), prereleases, hardened databases falling back to native `DISCARD ALL` when `pg_advisory_unlock_all()` `EXECUTE` is revoked, initial pool connections, and retiring raw-`PgPool` runners still discard plans.

PostgreSQL re-plans a kept routine statement when its `search_path`, `row_security`, referenced objects, or—for row-level security plans on 18.6+—its role, role memberships, role attributes (`BYPASSRLS`/`SUPERUSER`) or database ownership change. Non-RLS cached bindings do not invalidate when schema `USAGE` outside the profile's declared schemas is revoked or when a same-named object is later created earlier in an unchanged `search_path`.

A kept plan lasts until the connection closes, so set `PgPoolOptions::max_lifetime` (via `pool_in` or `low_level::connect_profiled_pool_lazy`) and check that no routine relies on being planned again:

- An `IMMUTABLE` routine must not read a setting, the clock or a table. The planner folds its result into the plan; inside a row-level security policy (such as an `IMMUTABLE` tenant accessor), that leaks another tenant's rows across checkouts.
- Avoid parse-time GUC-dependent literals inside routines: `'now'`, `'today'`, `'tomorrow'`, `'yesterday'` and offset-less `timestamptz` literals (`TimeZone`), ambiguous date literals (`DateStyle`), signed intervals (`IntervalStyle`) and `money` literals (`lc_monetary`). PostgreSQL converts them once under the first caller's settings.
- Do not change planner GUCs (`enable_*`, `work_mem`, `plan_cache_mode`, cost settings) via `SET`/`SET LOCAL` on sessions that call routines. A cached generic plan outlives `RESET ALL` until `ANALYZE` or connection close.
- Drain pools before changing a column's type. PL/pgSQL expressions on a record field, such as `NEW.amount`, keep the earlier type and fail.
- Any routine or expression evaluated synchronously during a foreign-key `CASCADE`, `SET NULL` or `SET DEFAULT` action (`BEFORE STATEMENT`/`BEFORE ROW` triggers, `CHECK` constraints, `DEFAULT`/`GENERATED`/index expressions and routines they call) must not read or write a table under `FORCE ROW LEVEL SECURITY` via static plans. Referential actions run as the table owner with `SECURITY_NOFORCE_RLS`, which PostgreSQL's plan cache does not track; later calls as that owner—or any later caller if the plan lives inside a `SECURITY DEFINER` routine owned by that role—can reuse the unfiltered plan across checkouts.
- Foreign-key checks and routine statements can keep a generic plan while a table grows. `ANALYZE` causes a new one.

## Prepared statements kept between checkouts

By default the release reset also clears SQLx's prepared statements, so the first use of a query in each checkout costs two round trips: one to prepare it and one to run it. `PgSessionProfile::with_kept_prepared_statements` keeps them, and a repeated query then costs one. It applies only to connections returned to a `PgProfiledPool`, on the servers that also [keep routine plans](#plans-kept-between-checkouts), because a prepared statement holds a plan. The other servers still clear them.

Settings, roles, locks and temporary objects are cleared as before. The reset compares the server's statements with SQLx's cache and clears both when they differ, for example after SQL `PREPARE`, `DEALLOCATE` or `DISCARD ALL`. Statements are always cleared for a profile with a role or schema name that is not ASCII, and where `EXECUTE` on `pg_advisory_unlock_all()` is revoked.

Check these before you turn it on:

- **Schema changes.** A kept query whose result columns change type, or gain a column through `SELECT *`, fails once with `0A000` inside a transaction. Batter then retires that connection. During a rolling release each open connection can fail this way once, so list columns explicitly and drain pools before changing a column's type.
- **Literals that depend on settings.** A kept query must not contain `'now'`, `'today'` or a literal that depends on `TimeZone`, `DateStyle`, `IntervalStyle` or `lc_monetary`. PostgreSQL converts it once, when the statement is prepared. Use `now()`, `CURRENT_DATE` or a parameter.
- **Parameter types.** SQLx finds a cached statement by its SQL text alone. Two call sites that send the same text with different Rust parameter types share one statement, and PostgreSQL reads the second one's bytes as the first one's types. The checked macros reject this at compile time unless the argument has an `as` cast or the macro is an `_unchecked` one. Look for it there and in `sqlx::query` calls. The number of parameters must match too. A `sqlx::query` call that binds a value its text does not use makes the next call with that text fail with `08P01`. Test helpers that run a list of statements with the same binds often do this.
- **Named types.** SQLx also keeps its map from type names to OIDs. Drain pools before you drop, recreate or rename an enum or composite type that a query binds. Until then such a query fails with a type error each time it runs on a kept connection.
- **Plans.** After five executions PostgreSQL may keep a generic plan for the query itself, not only for statements inside routines. A query without parameters keeps its first plan at once. Test the queries that depend on their parameter values, or set `plan_cache_mode` for them.
- **Memory.** Each connection keeps up to `statement_cache_capacity` statements, 100 by default. A busy connection with more distinct queries than that spends an extra round trip to close the oldest.
