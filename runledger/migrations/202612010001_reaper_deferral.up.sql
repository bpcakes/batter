-- The retry belongs to this lease, independent of the job's next scheduled run.
ALTER TABLE job_queue ADD COLUMN reap_deferred_until timestamptz,
    ADD CONSTRAINT chk_job_queue_reap_deferral CHECK (
        reap_deferred_until IS NULL OR (
            status = 'LEASED' AND isfinite(reap_deferred_until)
            AND reap_deferred_until < TIMESTAMPTZ '262143-01-01 00:00:00+00'
        )
    ) NOT VALID;

CREATE OR REPLACE FUNCTION record_job_queue_status_transition()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF OLD.status IS DISTINCT FROM NEW.status THEN
        NEW.reap_deferred_until := NULL;
        IF NEW.status = 'LEASED' THEN
            NEW.claim_generation := OLD.claim_generation + 1;
        END IF;
    END IF;

    RETURN NEW;
END;
$$;

-- Existing installations may have received PostgreSQL's default routine ACL.
REVOKE EXECUTE ON FUNCTION record_job_queue_status_transition() FROM PUBLIC;
