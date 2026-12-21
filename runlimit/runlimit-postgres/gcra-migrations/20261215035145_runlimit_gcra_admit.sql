-- The caller pins the limiter schema and both timeouts in a separate
-- statement. A timeout set here would not bound this call.
CREATE FUNCTION runlimit_gcra_admit(
    p_fingerprints BYTEA[], p_subjects BYTEA[],
    p_quotas BIGINT[], p_periods BIGINT[], p_costs BIGINT[], p_capacities BIGINT[],
    p_maximum BIGINT
)
RETURNS TABLE (
    input_index BIGINT, shard SMALLINT, shard_row_count BIGINT, shard_observed_at_ms BIGINT,
    tat_scaled TEXT, expires_at_ms BIGINT, database_now TIMESTAMPTZ, response_now TIMESTAMPTZ,
    written_tat TEXT, written_expiry BIGINT, counters_complete BOOLEAN, watermarks_complete BOOLEAN
)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER
AS $$
DECLARE
    n INTEGER := pg_catalog.cardinality(p_fingerprints);
    shards SMALLINT[];
    ledger RECORD;
    locked INTEGER := 0;
    counts BIGINT[] := pg_catalog.array_fill(NULL::BIGINT, ARRAY[256], ARRAY[0]);
    observed BIGINT[] := counts;
    pending INTEGER[] := pg_catalog.array_fill(0, ARRAY[256], ARRAY[0]);
    logical_ms BIGINT := 0;
    prior_tats NUMERIC[];
    prior_expiries BIGINT[];
    next_tats NUMERIC[] := '{}';
    next_expiries BIGINT[] := '{}';
    scaled_now NUMERIC;
    candidate NUMERIC;
    denied BOOLEAN := false;
    changed BIGINT;
    i INTEGER;
BEGIN
    SELECT pg_catalog.array_agg((pg_catalog.get_byte(k.fingerprint, 0)
                               # pg_catalog.get_byte(k.subject, 0))::SMALLINT ORDER BY k.ordinality)
    INTO shards
    FROM ROWS FROM (pg_catalog.unnest(p_fingerprints), pg_catalog.unnest(p_subjects))
        WITH ORDINALITY AS k(fingerprint, subject, ordinality);

    -- Cleanup and older replicas take the same locks in the same order.
    -- The counter read needs a fresh snapshot after the last lock wait.
    FOR ledger IN
        SELECT g.capacity_shard, g.row_count, g.observed_at_ms FROM runlimit_gcra_shards AS g
        WHERE g.capacity_shard = ANY(shards) ORDER BY g.capacity_shard FOR UPDATE
    LOOP
        counts[ledger.capacity_shard] := ledger.row_count;
        observed[ledger.capacity_shard] := ledger.observed_at_ms;
        logical_ms := greatest(logical_ms, ledger.observed_at_ms);
        locked := locked + 1;
    END LOOP;

    FOREACH shard IN ARRAY shards LOOP
        IF counts[shard] IS NULL THEN
            RETURN;
        END IF;
    END LOOP;

    database_now := pg_catalog.clock_timestamp();
    logical_ms := greatest(logical_ms,
        pg_catalog.floor(extract(epoch FROM database_now) * 1000::numeric)::BIGINT);
    SELECT pg_catalog.array_agg(c.tat_scaled ORDER BY k.ordinality),
           pg_catalog.array_agg(c.expires_at_ms ORDER BY k.ordinality)
    INTO prior_tats, prior_expiries
    FROM ROWS FROM (pg_catalog.unnest(p_fingerprints), pg_catalog.unnest(p_subjects))
        WITH ORDINALITY AS k(fingerprint, subject, ordinality)
    LEFT JOIN runlimit_gcra AS c ON c.config_fingerprint = k.fingerprint AND c.subject_key = k.subject;

    FOR i IN 1 .. n LOOP
        -- Reject corrupt debt before even a trigger can observe a write.
        -- Rust classifies the exact invariant from the returned prior state.
        IF pg_catalog.div(prior_tats[i] + p_quotas[i] - 1, p_quotas[i]) <> prior_expiries[i] THEN
            denied := true;
            EXIT;
        END IF;
        -- Epoch milliseconds times a quota can exceed bigint. Keep the
        -- numerator integral through the final ceiling division.
        scaled_now := logical_ms::NUMERIC * p_quotas[i];
        candidate := greatest(scaled_now,
            CASE WHEN prior_expiries[i] > logical_ms THEN prior_tats[i] END)
            + p_costs[i]::NUMERIC * p_periods[i];
        IF candidate > scaled_now + p_capacities[i]::NUMERIC * p_periods[i] THEN
            denied := true;
            EXIT;
        END IF;
        IF prior_tats[i] IS NULL THEN
            IF counts[shards[i]] + pending[shards[i]] >= p_maximum THEN
                denied := true;
                EXIT;
            END IF;
            pending[shards[i]] := pending[shards[i]] + 1;
        END IF;
        next_tats[i] := candidate;
        next_expiries[i] := pg_catalog.div(candidate + p_quotas[i] - 1, p_quotas[i])::BIGINT;
    END LOOP;

    IF NOT denied THEN
        INSERT INTO runlimit_gcra (config_fingerprint, subject_key, tat_scaled, expires_at_ms)
        SELECT * FROM ROWS FROM (pg_catalog.unnest(p_fingerprints), pg_catalog.unnest(p_subjects),
                                pg_catalog.unnest(next_tats), pg_catalog.unnest(next_expiries))
        ON CONFLICT (config_fingerprint, subject_key) DO UPDATE
        SET tat_scaled = EXCLUDED.tat_scaled, expires_at_ms = EXCLUDED.expires_at_ms;
        GET DIAGNOSTICS changed = ROW_COUNT;
        counters_complete := changed = n;
        IF counters_complete THEN
            UPDATE runlimit_gcra_shards AS g SET observed_at_ms = logical_ms
            WHERE g.capacity_shard = ANY(shards);
            GET DIAGNOSTICS changed = ROW_COUNT;
            watermarks_complete := changed = locked;
        END IF;
    END IF;
    response_now := pg_catalog.clock_timestamp();

    -- Return the prior snapshot even on denial. Rust checks the decision
    -- and each proposed transition before it can submit COMMIT.
    FOR i IN 1 .. n LOOP
        input_index := i - 1;
        shard := shards[i];
        shard_row_count := counts[shard];
        shard_observed_at_ms := observed[shard];
        tat_scaled := prior_tats[i]::pg_catalog.text;
        expires_at_ms := prior_expiries[i];
        IF NOT denied THEN
            written_tat := next_tats[i]::pg_catalog.text;
            written_expiry := next_expiries[i];
        END IF;
        RETURN NEXT;
    END LOOP;
END;
$$;

REVOKE ALL ON FUNCTION runlimit_gcra_admit(
    BYTEA[], BYTEA[], BIGINT[], BIGINT[], BIGINT[], BIGINT[], BIGINT
) FROM PUBLIC;

-- A migration role may grant EXECUTE to named roles by default. Only the
-- admission grant fragment may select a non-owner for this function.
DO $revoke$
DECLARE
    admission CONSTANT pg_catalog.regprocedure :=
        'runlimit_gcra_admit(bytea[],bytea[],bigint[],bigint[],bigint[],bigint[],bigint)';
    grantee_name TEXT;
BEGIN
    FOR grantee_name IN
        SELECT pg_catalog.pg_get_userbyid(a.grantee)
        FROM pg_catalog.pg_proc AS p CROSS JOIN LATERAL pg_catalog.aclexplode(p.proacl) AS a
        WHERE p.oid = admission AND a.grantee <> p.proowner AND a.grantee <> 0
    LOOP
        EXECUTE pg_catalog.format('REVOKE ALL ON FUNCTION %s FROM %I', admission, grantee_name);
    END LOOP;
END;
$revoke$;
