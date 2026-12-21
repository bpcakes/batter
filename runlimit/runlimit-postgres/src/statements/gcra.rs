statements! {
    ADMIT = "SELECT * FROM runlimit_gcra_admit($1, $2, $3, $4, $5, $6, $7) ORDER BY input_index";

    CLEANUP_LOCKS = r"
WITH sample AS MATERIALIZED (
    SELECT pg_catalog.floor(extract(epoch FROM pg_catalog.clock_timestamp()) * 1000::numeric)::BIGINT AS now_ms
), candidates AS MATERIALIZED (
    -- At most 256 indexed probes, each returning at most one candidate. Using
    -- the same shard clock as admission makes logically expired slots
    -- reclaimable even while the physical clock remains behind its watermark.
    SELECT shard.capacity_shard FROM runlimit_gcra_shards AS shard
    CROSS JOIN LATERAL (
        SELECT 1 FROM runlimit_gcra AS counter
        WHERE counter.capacity_shard = shard.capacity_shard
            AND counter.expires_at_ms <= greatest((SELECT now_ms FROM sample), shard.observed_at_ms)
        ORDER BY counter.expires_at_ms LIMIT 1
    ) AS expired
)
SELECT capacity.capacity_shard FROM runlimit_gcra_shards AS capacity
WHERE capacity.capacity_shard IN (SELECT capacity_shard FROM candidates)
ORDER BY capacity.capacity_shard FOR UPDATE OF capacity SKIP LOCKED";

    /// Advances each locked shard's watermark independently on its own clock.
    CLEANUP_ADVANCE_TIME = r"
WITH sample AS MATERIALIZED (
    SELECT pg_catalog.floor(extract(epoch FROM pg_catalog.clock_timestamp()) * 1000::numeric)::BIGINT AS now_ms
)
UPDATE runlimit_gcra_shards
SET observed_at_ms = greatest((SELECT now_ms FROM sample), observed_at_ms)
WHERE capacity_shard = ANY($1)";

    CLEANUP_DELETE = r"
WITH expired AS MATERIALIZED (
    SELECT candidate.config_fingerprint, candidate.subject_key
    FROM runlimit_gcra_shards AS shard
    CROSS JOIN LATERAL (
        SELECT config_fingerprint, subject_key, expires_at_ms FROM runlimit_gcra AS counter
        WHERE counter.capacity_shard = shard.capacity_shard
            AND counter.expires_at_ms <= shard.observed_at_ms
        ORDER BY counter.expires_at_ms LIMIT $2
    ) AS candidate
    WHERE shard.capacity_shard = ANY($1)
    ORDER BY candidate.expires_at_ms LIMIT $2
)
DELETE FROM runlimit_gcra AS stored USING expired
WHERE stored.config_fingerprint = expired.config_fingerprint AND stored.subject_key = expired.subject_key";
}
