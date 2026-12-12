CREATE OR REPLACE FUNCTION record_job_queue_status_transition()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.status = 'LEASED' AND OLD.status IS DISTINCT FROM NEW.status THEN
        NEW.claim_generation := OLD.claim_generation + 1;
    END IF;

    RETURN NEW;
END;
$$;

ALTER TABLE job_queue DROP COLUMN reap_deferred_until;
