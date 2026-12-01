SELECT session_user::pg_catalog.text AS login, current_user::pg_catalog.text AS role,
       pg_catalog.pg_has_role(session_user, current_user, 'SET') AS can_set_role,
       pg_catalog.current_setting('search_path') AS path,
       ARRAY(SELECT COALESCE((SELECT pg_catalog.has_schema_privilege(n.oid, 'USAGE')
                              FROM pg_catalog.pg_namespace n
                              WHERE n.nspname OPERATOR(pg_catalog.=) declared.name), false)
             FROM pg_catalog.unnest($1::pg_catalog.text[]) WITH ORDINALITY AS declared(name, position)
             ORDER BY declared.position) AS schemas,
       ARRAY(SELECT (EXTRACT(EPOCH FROM pg_catalog.current_setting(declared.name, true)::pg_catalog.interval)
                     OPERATOR(pg_catalog.*) 1000)::pg_catalog.int8
             FROM pg_catalog.unnest($2::pg_catalog.text[]) WITH ORDINALITY AS declared(name, position)
             ORDER BY declared.position) AS timeouts,
       pg_catalog.pg_current_xact_id_if_assigned()::pg_catalog.text AS xid,
       pg_catalog.current_setting('transaction_isolation') AS isolation,
       pg_catalog.current_setting('transaction_read_only') AS read_only,
       NULL::pg_catalog.int8 AS setting_position,
       NULL::pg_catalog.text AS setting
UNION ALL
SELECT NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
       setting_declared.position, pg_catalog.current_setting(setting_declared.name)
FROM pg_catalog.unnest($3::pg_catalog.text[]) WITH ORDINALITY AS setting_declared(name, position)
ORDER BY setting_position NULLS FIRST
