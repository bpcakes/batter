BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL search_path = pg_catalog;
WITH namespaces AS (
    SELECT oid, nspname FROM pg_namespace
    WHERE nspname <> 'information_schema' AND nspname !~ '^pg_'
),
relations AS (
    SELECT c.oid, n.nspname, c.relname, c.relkind, c.relrowsecurity, c.relforcerowsecurity
    FROM pg_class c JOIN namespaces n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm')
),
tables AS (
    SELECT format('%I.%I', r.nspname, r.relname) AS name,
        json_build_object(
            'kind', CASE r.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view'
                WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' ELSE 'table' END,
            'rls', CASE WHEN NOT r.relrowsecurity THEN 'off'
                WHEN r.relforcerowsecurity THEN 'forced' ELSE 'enabled' END,
            'columns', ARRAY(
                SELECT json_build_object(
                    'name', quote_ident(a.attname),
                    'type', format_type(a.atttypid, a.atttypmod),
                    'not_null', a.attnotnull,
                    'expression', pg_get_expr(d.adbin, d.adrelid),
                    'identity', CASE a.attidentity WHEN 'a' THEN 'ALWAYS' WHEN 'd' THEN 'BY DEFAULT' END,
                    'generated', CASE a.attgenerated WHEN 's' THEN 'STORED' WHEN 'v' THEN 'VIRTUAL' END
                ) FROM pg_attribute a LEFT JOIN pg_attrdef d
                    ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                WHERE a.attrelid = r.oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum
            ),
            'primary_key', (SELECT pg_get_constraintdef(oid) FROM pg_constraint
                WHERE conrelid = r.oid AND contype = 'p'),
            'constraints', ARRAY(
                SELECT format('CONSTRAINT %I %s', conname, pg_get_constraintdef(oid))
                FROM pg_constraint WHERE conrelid = r.oid AND contype NOT IN ('p', 'n', 't')
                ORDER BY conname
            ),
            'references', ARRAY(
                SELECT format('outgoing %I %s', conname, pg_get_constraintdef(oid))
                FROM pg_constraint WHERE conrelid = r.oid AND contype = 'f'
                UNION ALL
                SELECT format('incoming %s %I %s', conrelid::regclass, conname, pg_get_constraintdef(oid))
                FROM pg_constraint WHERE confrelid = r.oid AND contype = 'f'
                ORDER BY 1
            ),
            'indexes', ARRAY(
                SELECT pg_get_indexdef(indexrelid) FROM pg_index
                WHERE indrelid = r.oid ORDER BY indexrelid::regclass::text
            ),
            'triggers', ARRAY(
                SELECT json_build_object('name', tgname, 'definition', pg_get_triggerdef(oid),
                    'enabled', tgenabled)
                FROM pg_trigger WHERE tgrelid = r.oid AND NOT tgisinternal ORDER BY tgname
            ),
            'policies', ARRAY(
                SELECT format('POLICY %I AS %s FOR %s TO %s%s%s', p.polname,
                    CASE WHEN p.polpermissive THEN 'PERMISSIVE' ELSE 'RESTRICTIVE' END,
                    CASE p.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT'
                        WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' ELSE 'ALL' END,
                    (SELECT string_agg(CASE WHEN role = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(role)) END,
                        ', ' ORDER BY role) FROM unnest(p.polroles) role),
                    CASE WHEN p.polqual IS NULL THEN '' ELSE format(' USING (%s)', pg_get_expr(p.polqual, r.oid)) END,
                    CASE WHEN p.polwithcheck IS NULL THEN '' ELSE format(' WITH CHECK (%s)', pg_get_expr(p.polwithcheck, r.oid)) END)
                FROM pg_policy p WHERE p.polrelid = r.oid ORDER BY p.polname
            ),
            'definition', CASE WHEN r.relkind IN ('v', 'm') THEN pg_get_viewdef(r.oid) END
        ) AS details
    FROM relations r
),
routines AS (
    SELECT p.oid::regprocedure::text AS signature,
        json_build_object(
            'definition', pg_get_functiondef(p.oid),
            'identity', format('%I.%I(%s)', n.nspname, p.proname, (
                SELECT string_agg(CASE WHEN tn.nspname = 'pg_catalog' THEN t.typname
                    ELSE format('%I.%I', tn.nspname, t.typname) END, ',' ORDER BY arg.i)
                FROM unnest(p.proargtypes) WITH ORDINALITY AS arg(id, i)
                JOIN pg_type t ON t.oid = arg.id JOIN pg_namespace tn ON tn.oid = t.typnamespace
            ))
        ) AS details
    FROM pg_proc p JOIN namespaces n ON n.oid = p.pronamespace
    WHERE p.prokind IN ('f', 'p', 'w')
)
SELECT json_build_object(
    'postgres_major', current_setting('server_version_num')::integer / 10000,
    'ledgers', json_build_object(/* LEDGERS */),
    'tables', coalesce((SELECT json_object_agg(name, details ORDER BY name) FROM tables), '{}'::json),
    'routines', coalesce((SELECT json_object_agg(signature, details ORDER BY signature) FROM routines), '{}'::json)
);
COMMIT;
