BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL search_path = pg_catalog, pg_temp;
SET LOCAL datestyle = 'ISO, YMD';
SET LOCAL intervalstyle = 'postgres';
SET LOCAL timezone = 'UTC';
SET LOCAL extra_float_digits = 1;
SET LOCAL bytea_output = 'hex';
SET LOCAL standard_conforming_strings = on;
SET LOCAL quote_all_identifiers = off;
SET LOCAL lc_monetary = 'C';
SET LOCAL row_security = off;
WITH namespaces AS (
    SELECT oid, nspname FROM pg_catalog.pg_namespace
    WHERE nspname <> 'information_schema' AND nspname !~ '^pg_'
),
relations AS (
    SELECT c.oid, n.nspname, c.relname, c.relkind, c.relrowsecurity,
           c.relforcerowsecurity, c.relispartition, c.relpartbound
    FROM pg_catalog.pg_class c JOIN namespaces n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p', 'f', 'v', 'm')
      AND NOT EXISTS (
          SELECT 1 FROM pg_catalog.pg_depend dep
          WHERE dep.classid = 'pg_catalog.pg_class'::pg_catalog.regclass
            AND dep.objid = c.oid
            AND dep.deptype = 'e'
      )
),
tables AS (
    SELECT format('%I.%I', r.nspname, r.relname) AS name,
        json_build_object(
            'schema', r.nspname,
            'name', r.relname,
            'kind', CASE r.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view'
                WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' ELSE 'table' END,
            'rls', CASE WHEN NOT r.relrowsecurity THEN 'off'
                WHEN r.relforcerowsecurity THEN 'forced' ELSE 'enabled' END,
            'columns', ARRAY(
                SELECT json_build_object(
                    'name', quote_ident(a.attname),
                    'type', format_type(a.atttypid, a.atttypmod),
                    'not_null', a.attnotnull,
                    'not_null_valid', NOT EXISTS (
                        SELECT 1 FROM pg_catalog.pg_constraint c
                        WHERE c.conrelid = r.oid
                          AND c.contype = 'n'
                          AND c.conkey = ARRAY[a.attnum]
                          AND NOT c.convalidated
                    ),
                    'expression', pg_get_expr(d.adbin, d.adrelid),
                    'identity', CASE a.attidentity WHEN 'a' THEN 'ALWAYS' WHEN 'd' THEN 'BY DEFAULT' END,
                    'generated', CASE a.attgenerated WHEN 's' THEN 'STORED' WHEN 'v' THEN 'VIRTUAL' END
                ) FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d
                    ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                WHERE a.attrelid = r.oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum
            ),
            'primary_key', (SELECT pg_get_constraintdef(oid) FROM pg_catalog.pg_constraint
                WHERE conrelid = r.oid AND contype = 'p'),
            'partition_by', CASE WHEN r.relkind = 'p' THEN pg_get_partkeydef(r.oid) END,
            'partition_of', CASE WHEN r.relispartition THEN (
                SELECT format('%s %s', i.inhparent::pg_catalog.regclass, pg_get_expr(r.relpartbound, r.oid))
                FROM pg_catalog.pg_inherits i WHERE i.inhrelid = r.oid
            ) END,
            'constraints', ARRAY(
                SELECT format('CONSTRAINT %I %s', conname, pg_get_constraintdef(oid))
                FROM pg_catalog.pg_constraint
                WHERE conrelid = r.oid
                  AND contype NOT IN ('p', 't')
                  AND (contype <> 'n' OR NOT convalidated)
                  AND (contype <> 'f' OR conparentid = 0)
                ORDER BY conname
            ),
            'references', ARRAY(
                SELECT reference FROM (
                    SELECT format('outgoing %I %s', conname, pg_get_constraintdef(oid))
                    FROM pg_catalog.pg_constraint
                    WHERE conrelid = r.oid AND contype = 'f' AND conparentid = 0
                    UNION ALL
                    SELECT format('incoming %s %I %s', conrelid::pg_catalog.regclass, conname, pg_get_constraintdef(oid))
                    FROM pg_catalog.pg_constraint
                    WHERE confrelid = r.oid AND contype = 'f' AND conparentid = 0
                ) AS refs(reference)
                ORDER BY reference COLLATE pg_catalog."C"
            ),
            'indexes', ARRAY(
                SELECT pg_get_indexdef(indexrelid) FROM pg_catalog.pg_index
                WHERE indrelid = r.oid ORDER BY indexrelid::pg_catalog.regclass::text COLLATE pg_catalog."C"
            ),
            'triggers', ARRAY(
                SELECT json_build_object('name', tgname, 'definition', pg_get_triggerdef(oid),
                    'enabled', tgenabled)
                FROM pg_catalog.pg_trigger WHERE tgrelid = r.oid AND NOT tgisinternal ORDER BY tgname
            ),
            'policies', ARRAY(
                SELECT format('POLICY %I AS %s FOR %s TO %s%s%s', p.polname,
                    CASE WHEN p.polpermissive THEN 'PERMISSIVE' ELSE 'RESTRICTIVE' END,
                    CASE p.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT'
                        WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' ELSE 'ALL' END,
                    (SELECT string_agg(grantee, ', ' ORDER BY grantee COLLATE pg_catalog."C") FROM (
                        SELECT CASE WHEN role = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(role)) END
                        FROM unnest(p.polroles) role
                    ) AS grantees(grantee)),
                    CASE WHEN p.polqual IS NULL THEN '' ELSE format(' USING (%s)', pg_get_expr(p.polqual, r.oid)) END,
                    CASE WHEN p.polwithcheck IS NULL THEN '' ELSE format(' WITH CHECK (%s)', pg_get_expr(p.polwithcheck, r.oid)) END)
                FROM pg_catalog.pg_policy p WHERE p.polrelid = r.oid ORDER BY p.polname
            ),
            'definition', CASE WHEN r.relkind IN ('v', 'm') THEN pg_get_viewdef(r.oid) END
        ) AS details
    FROM relations r
),
routines AS (
    SELECT p.oid::pg_catalog.regprocedure::text AS signature,
        json_build_object(
            'schema', n.nspname,
            'name', p.proname,
            'args', ARRAY(
                SELECT CASE WHEN tn.nspname = 'pg_catalog' THEN t.typname
                    ELSE format('%I.%I', tn.nspname, t.typname) END
                FROM unnest(p.proargtypes) WITH ORDINALITY AS arg(id, i)
                JOIN pg_catalog.pg_type t ON t.oid = arg.id
                JOIN pg_catalog.pg_namespace tn ON tn.oid = t.typnamespace
                ORDER BY arg.i
            ),
            'definition', pg_get_functiondef(p.oid),
            'identity', format('%I.%I(%s)', n.nspname, p.proname, (
                SELECT string_agg(CASE WHEN tn.nspname = 'pg_catalog' THEN t.typname
                    ELSE format('%I.%I', tn.nspname, t.typname) END, ',' ORDER BY arg.i)
                FROM unnest(p.proargtypes) WITH ORDINALITY AS arg(id, i)
                JOIN pg_catalog.pg_type t ON t.oid = arg.id
                JOIN pg_catalog.pg_namespace tn ON tn.oid = t.typnamespace
            ))
        ) AS details
    FROM pg_catalog.pg_proc p JOIN namespaces n ON n.oid = p.pronamespace
    WHERE p.prokind IN ('f', 'p', 'w')
      AND NOT EXISTS (
          SELECT 1 FROM pg_catalog.pg_depend dep
          WHERE dep.classid = 'pg_catalog.pg_proc'::pg_catalog.regclass
            AND dep.objid = p.oid
            AND dep.deptype = 'e'
      )
),
ledgers(name, rows) AS (
    /* LEDGERS */
)
SELECT json_build_object(
    'postgres_major', current_setting('server_version_num')::integer / 10000,
    'ledgers', coalesce((SELECT json_object_agg(name, rows ORDER BY name) FROM ledgers), '{}'::json),
    'tables', coalesce((SELECT json_object_agg(name, details ORDER BY name) FROM tables), '{}'::json),
    'routines', coalesce((SELECT json_object_agg(signature, details ORDER BY signature) FROM routines), '{}'::json)
);
COMMIT;
