WITH continuity AS MATERIALIZED (
  SELECT pg_catalog.pg_current_xact_id_if_assigned()::pg_catalog.text AS xid,
         pg_catalog.current_setting('transaction_isolation') AS isolation,
         pg_catalog.current_setting('transaction_read_only') AS read_only
), gate AS MATERIALIZED (
  SELECT $4::pg_catalog.bool AS open FROM continuity
)
SELECT '0'::pg_catalog.int8 AS part,
       continuity.xid, continuity.isolation, continuity.read_only,
       NULL::pg_catalog.text AS login, NULL::pg_catalog.text AS role,
       NULL::pg_catalog.bool AS can_set_role, NULL::pg_catalog.text AS path,
       NULL::pg_catalog.bool[] AS schemas, NULL::pg_catalog.int8[] AS timeouts,
       NULL::pg_catalog.int8 AS setting_position, NULL::pg_catalog.text AS setting
FROM continuity
UNION ALL
SELECT '1'::pg_catalog.int8, NULL, NULL, NULL,
       session_user::pg_catalog.text, current_user::pg_catalog.text,
       pg_catalog.pg_has_role(session_user, current_user, 'SET'),
       pg_catalog.current_setting('search_path'),
       ARRAY(SELECT COALESCE((SELECT pg_catalog.has_schema_privilege(n.oid, 'USAGE')
                              FROM pg_catalog.pg_namespace n
                              WHERE n.nspname OPERATOR(pg_catalog.=) declared.name), false)
             FROM pg_catalog.unnest($1::pg_catalog.text[]) WITH ORDINALITY AS declared(name, position)
             ORDER BY declared.position),
       ARRAY(SELECT (EXTRACT(EPOCH FROM pg_catalog.current_setting(declared.name, true)::pg_catalog.interval)
                     OPERATOR(pg_catalog.*) 1000)::pg_catalog.int8
             FROM pg_catalog.unnest($2::pg_catalog.text[]) WITH ORDINALITY AS declared(name, position)
             ORDER BY declared.position),
       NULL, NULL
FROM gate
WHERE gate.open
UNION ALL
SELECT '2'::pg_catalog.int8, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
       setting_declared.position, pg_catalog.current_setting(setting_declared.name)
FROM gate, pg_catalog.unnest($3::pg_catalog.text[]) WITH ORDINALITY AS setting_declared(name, position)
WHERE gate.open
ORDER BY part, setting_position
