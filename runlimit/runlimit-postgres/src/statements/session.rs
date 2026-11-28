//! The statements that open every limiter transaction and migration.
//!
//! Each runs under the caller's `search_path`, before the limiter pins its
//! own. Each therefore names every function by its `pg_catalog` name and
//! uses no operator: `IS NULL`, `COALESCE`, `CASE`, `EXISTS`, `AND` and `NOT`
//! are SQL syntax, not operators that `search_path` resolves. The schema is
//! one quoted identifier and the path the `search_path` value to pin.
//!
//! Each also refuses a session that holds a temporary relation named like one
//! of the limiter's tables. `pg_temp` stays on the pinned path, last, so the
//! schema's tables win; refusing any look-alike means a limiter table name can
//! resolve only in the schema, even if concurrent DDL drops or renames the
//! permanent table later in the transaction. Only the session itself could
//! create one, and nothing else runs on it meanwhile. The path is set only
//! when every check passes.

statements! {
    /// Sets the transaction's statement and lock timeouts (`$1`, `$2`), checks
    /// that the limiter's schema (`$4`) exists, grants the role `USAGE` and
    /// denies `PUBLIC` `CREATE`, and that the session holds no temporary
    /// relation named like a table in `$5`, and when it does pins the
    /// transaction's `search_path` to `$3`.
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
look_alike (found) AS (
    SELECT EXISTS (
        SELECT
        FROM pg_catalog.unnest($5::pg_catalog.text[]) AS limiter (name)
        WHERE pg_catalog.to_regclass(pg_catalog.concat('pg_temp.', limiter.name)) IS NOT NULL
    )
)
SELECT
    pg_catalog.set_config('statement_timeout', $1, true),
    pg_catalog.set_config('lock_timeout', $2, true),
    checked.schema_oid IS NULL AS schema_missing,
    checked.has_usage,
    checked.public_can_create,
    look_alike.found AS temporary_look_alike,
    CASE
        WHEN checked.schema_oid IS NOT NULL
            AND checked.has_usage
            AND NOT checked.public_can_create
            AND NOT look_alike.found
        THEN pg_catalog.set_config('search_path', $3, true)
    END AS pinned_path
FROM checked, look_alike
";

    /// Makes the same checks, of the schema `$2` and the relations `$3`, for
    /// a migration's connection or a caller-owned transaction, and when they
    /// pass sets `search_path` to `$1`, for the session or, when `$4` is true,
    /// the transaction.
    PIN_SQL = r"
WITH checked (schema_oid, has_usage, public_can_create) AS (
    SELECT
        target.schema_oid,
        COALESCE(pg_catalog.has_schema_privilege(target.schema_oid, 'USAGE'), false),
        COALESCE(
            pg_catalog.has_schema_privilege('public', target.schema_oid, 'CREATE'),
            false
        )
    FROM (SELECT pg_catalog.to_regnamespace($2)) AS target (schema_oid)
),
look_alike (found) AS (
    SELECT EXISTS (
        SELECT
        FROM pg_catalog.unnest($3::pg_catalog.text[]) AS limiter (name)
        WHERE pg_catalog.to_regclass(pg_catalog.concat('pg_temp.', limiter.name)) IS NOT NULL
    )
)
SELECT
    checked.schema_oid IS NULL AS schema_missing,
    checked.has_usage,
    checked.public_can_create,
    look_alike.found AS temporary_look_alike,
    checked.schema_oid::pg_catalog.oid AS schema_oid,
    CASE
        WHEN checked.schema_oid IS NOT NULL
            AND checked.has_usage
            AND NOT checked.public_can_create
            AND NOT look_alike.found
        THEN pg_catalog.set_config('search_path', $1, $4)
    END AS pinned_path
FROM checked, look_alike
";

    /// Makes the checks `PIN_SQL` makes, of the schema `$1` and the
    /// relations `$2`, without changing anything, and reports the schema's
    /// identity and the current `search_path`, so a pin can be confirmed
    /// after a wait or after SQL the limiter does not control.
    CHECK_PIN_SQL = r"
WITH checked (schema_oid, has_usage, public_can_create) AS (
    SELECT
        target.schema_oid,
        COALESCE(pg_catalog.has_schema_privilege(target.schema_oid, 'USAGE'), false),
        COALESCE(
            pg_catalog.has_schema_privilege('public', target.schema_oid, 'CREATE'),
            false
        )
    FROM (SELECT pg_catalog.to_regnamespace($1)) AS target (schema_oid)
),
look_alike (found) AS (
    SELECT EXISTS (
        SELECT
        FROM pg_catalog.unnest($2::pg_catalog.text[]) AS limiter (name)
        WHERE pg_catalog.to_regclass(pg_catalog.concat('pg_temp.', limiter.name)) IS NOT NULL
    )
)
SELECT
    checked.schema_oid IS NULL AS schema_missing,
    checked.has_usage,
    checked.public_can_create,
    look_alike.found AS temporary_look_alike,
    checked.schema_oid::pg_catalog.oid AS schema_oid,
    pg_catalog.current_setting('search_path') AS current_path
FROM checked, look_alike
";

    /// Drops every temporary object of a migration's session, which the
    /// migration closes afterwards anyway, so none can stand in for a type or
    /// relation the migrator or a migration names.
    DISCARD_TEMP_SQL = "DISCARD TEMP";

    /// Releases every session-level advisory lock of a migration's session
    /// before the migration returns, holds the session inherited from an
    /// earlier borrower included; the migration closes it afterwards anyway.
    UNLOCK_ALL_SQL = "SELECT pg_catalog.pg_advisory_unlock_all()";

    /// Refreshes the transaction's statement and lock timeouts (`$1`, `$2`)
    /// before each later statement and the commit, and reports the current
    /// `search_path` and whether the session now holds a temporary relation
    /// named like a table in `$3`, so the transaction confirms its pin before
    /// each of them: a trigger an earlier statement fired could have changed
    /// either. It may therefore run under another path, so it too names only
    /// `pg_catalog` functions and uses no operator.
    SET_LOCAL_TIMEOUTS_SQL = r"
SELECT
    pg_catalog.set_config('statement_timeout', $1, true),
    pg_catalog.set_config('lock_timeout', $2, true),
    pg_catalog.current_setting('search_path') AS current_path,
    EXISTS (
        SELECT
        FROM pg_catalog.unnest($3::pg_catalog.text[]) AS limiter (name)
        WHERE pg_catalog.to_regclass(pg_catalog.concat('pg_temp.', limiter.name)) IS NOT NULL
    ) AS temporary_look_alike
";
}
