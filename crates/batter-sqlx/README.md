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
