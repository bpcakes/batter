WITH applied AS MATERIALIZED (
    SELECT pg_catalog.set_config(setting.name, setting.value, false)
    FROM ROWS FROM (pg_catalog.unnest($1::text[]), pg_catalog.unnest($2::text[]))
         WITH ORDINALITY AS setting(name, value, position)
    ORDER BY setting.position
)
SELECT session_user::text AS login, current_user::text AS role,
       pg_catalog.pg_has_role(session_user, current_user, 'SET') AS can_set_role,
       CASE WHEN _applied.n >= 0 THEN pg_catalog.current_setting('search_path') END AS path,
       ARRAY(SELECT COALESCE((SELECT pg_catalog.has_schema_privilege(n.oid, 'USAGE')
                              FROM pg_catalog.pg_namespace n
                              WHERE n.nspname = declared.name), false)
             FROM pg_catalog.unnest($3::text[]) WITH ORDINALITY AS declared(name, position)
             WHERE _applied.n >= 0
             ORDER BY declared.position) AS schemas,
       ARRAY(SELECT (EXTRACT(EPOCH FROM pg_catalog.current_setting(declared.name, true)::interval)
                     * 1000)::bigint
             FROM pg_catalog.unnest($4::text[]) WITH ORDINALITY AS declared(name, position)
             WHERE _applied.n >= 0
             ORDER BY declared.position) AS timeouts,
       ARRAY(SELECT pg_catalog.current_setting(declared.name)
             FROM pg_catalog.unnest($5::text[]) WITH ORDINALITY AS declared(name, position)
             WHERE _applied.n >= 0
             ORDER BY declared.position) AS settings,
       pg_catalog.pg_current_xact_id_if_assigned()::text AS xid,
       pg_catalog.current_setting('transaction_isolation') AS isolation,
       pg_catalog.current_setting('transaction_read_only') AS read_only
FROM (SELECT count(*) AS n FROM applied) AS _applied
