//! The statements that open every limiter transaction and migration.
//!
//! Each runs under the caller's `search_path`, before the limiter pins its
//! own. Each therefore names every function by its `pg_catalog` name and
//! uses no operator: `IS NULL`, `COALESCE`, `CASE`, `EXISTS`, `AND` and `NOT`
//! are SQL syntax, not operators that `search_path` resolves. The schema is
//! one quoted identifier and the path the `search_path` value to pin. The path
//! is set only when every check passes.

statements! {
    /// Sets the transaction's statement and lock timeouts (`$1`, `$2`), checks
    /// that the limiter's schema (`$4`) exists, grants the role `USAGE`, denies
    /// `PUBLIC` `CREATE` and holds every table in `$5`, and when it does pins
    /// the transaction's `search_path` to `$3`. `to_regclass` is evaluated
    /// only with `USAGE`, since it raises on a schema without it, and finds a
    /// table in the schema itself, never a temporary one.
    OPEN_TRANSACTION_SQL = r"
WITH checked (schema_oid, has_usage, public_can_create) AS (
    SELECT
        target.schema_oid,
        COALESCE(pg_catalog.has_schema_privilege(target.schema_oid, 'USAGE'), false),
        COALESCE(
            pg_catalog.has_schema_privilege('public', target.schema_oid, 'CREATE'),
            false
        )
    FROM (SELECT pg_catalog.to_regnamespace($4)) AS target (schema_oid)
),
present (tables_present) AS (
    SELECT CASE
        WHEN checked.has_usage THEN NOT EXISTS (
            SELECT
            FROM pg_catalog.unnest($5::pg_catalog.text[]) AS required (name)
            WHERE pg_catalog.to_regclass(pg_catalog.concat($4, '.', required.name)) IS NULL
        )
        ELSE false
    END
    FROM checked
)
SELECT
    pg_catalog.set_config('statement_timeout', $1, true),
    pg_catalog.set_config('lock_timeout', $2, true),
    checked.schema_oid IS NULL AS schema_missing,
    checked.has_usage,
    checked.public_can_create,
    present.tables_present,
    CASE
        WHEN checked.schema_oid IS NOT NULL
            AND checked.has_usage
            AND NOT checked.public_can_create
            AND present.tables_present
        THEN pg_catalog.set_config('search_path', $3, true)
    END AS pinned_path
FROM checked, present
";

    /// Checks the limiter's schema (`$2`) like `OPEN_TRANSACTION_SQL`, except
    /// for its tables, which the migration is about to install, and when it
    /// passes pins the session's `search_path` to `$1` for a migration, which
    /// runs several transactions.
    PIN_SESSION_SQL = r"
WITH checked (schema_oid, has_usage, public_can_create) AS (
    SELECT
        target.schema_oid,
        COALESCE(pg_catalog.has_schema_privilege(target.schema_oid, 'USAGE'), false),
        COALESCE(
            pg_catalog.has_schema_privilege('public', target.schema_oid, 'CREATE'),
            false
        )
    FROM (SELECT pg_catalog.to_regnamespace($2)) AS target (schema_oid)
)
SELECT
    checked.schema_oid IS NULL AS schema_missing,
    checked.has_usage,
    checked.public_can_create,
    true AS tables_present,
    CASE
        WHEN checked.schema_oid IS NOT NULL
            AND checked.has_usage
            AND NOT checked.public_can_create
        THEN pg_catalog.set_config('search_path', $1, false)
    END AS pinned_path
FROM checked
";

    /// Refreshes the transaction's statement and lock timeouts before each
    /// later statement and the commit.
    SET_LOCAL_TIMEOUTS_SQL = r"
SELECT
    pg_catalog.set_config('statement_timeout', $1, true),
    pg_catalog.set_config('lock_timeout', $2, true)
";
}
