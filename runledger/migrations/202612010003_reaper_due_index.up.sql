CREATE INDEX IF NOT EXISTS idx_job_queue_reap_due
    ON job_queue ((GREATEST(
        CASE WHEN lease_expires_at < (make_date(262143, 1, 1)::timestamp AT TIME ZONE 'UTC')
             THEN lease_expires_at END,
        reap_deferred_until, '-infinity'::timestamptz)), id)
    WHERE status = 'LEASED';
