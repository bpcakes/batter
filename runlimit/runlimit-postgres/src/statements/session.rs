//! The statements that open every limiter transaction and migration.
//!
//! Each runs under the caller's `search_path`, before the limiter pins its
//! own. Each therefore names every function by its `pg_catalog` name and
//! uses no operator: `IS NULL`, `COALESCE`, `CASE`, `AND` and `NOT` are SQL
//! syntax, not operators that `search_path` resolves. `$4` (`$2` for the
//! session pin) is the schema as one quoted identifier and `$3` (`$1`) the
//! `search_path` to pin. The path is set only when every check passes: the
//! checks are evaluated once, in a materialized CTE, so the reported result
//! and the pin cannot disagree under a concurrent change of privileges.

statements! {
    /// Sets the transaction's statement and lock timeouts, checks the
    /// limiter's schema and, when it passes, pins the transaction's
    /// `search_path` to it.
    OPEN_TRANSACTION_SQL = r"
WITH checked (schema_missing, has_usage, public_can_create) AS MATERIALIZED (
    SELECT
        target.schema_oid IS NULL,
        COALESCE(pg_catalog.has_schema_privilege(target.schema_oid, 'USAGE'), false),
        COALESCE(pg_catalog.has_schema_privilege('public', target.schema_oid, 'CREATE'), false)
    FROM (SELECT pg_catalog.to_regnamespace($4)) AS target (schema_oid)
)
SELECT
    pg_catalog.set_config('statement_timeout', $1, true),
    pg_catalog.set_config('lock_timeout', $2, true),
    checked.schema_missing,
    checked.has_usage,
    checked.public_can_create,
    CASE
        WHEN NOT checked.schema_missing AND checked.has_usage AND NOT checked.public_can_create
        THEN pg_catalog.set_config('search_path', $3, true)
    END AS pinned_path
FROM checked
";

    /// Checks the limiter's schema and, when it passes, pins the session's
    /// `search_path` to it for a migration, which runs several transactions.
    PIN_SESSION_SQL = r"
WITH checked (schema_missing, has_usage, public_can_create) AS MATERIALIZED (
    SELECT
        target.schema_oid IS NULL,
        COALESCE(pg_catalog.has_schema_privilege(target.schema_oid, 'USAGE'), false),
        COALESCE(pg_catalog.has_schema_privilege('public', target.schema_oid, 'CREATE'), false)
    FROM (SELECT pg_catalog.to_regnamespace($2)) AS target (schema_oid)
)
SELECT
    checked.schema_missing,
    checked.has_usage,
    checked.public_can_create,
    CASE
        WHEN NOT checked.schema_missing AND checked.has_usage AND NOT checked.public_can_create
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
