-- Number every claim of a job row. A prestart release lowers attempt, so a
-- same-worker reclaim can repeat (job, run, attempt, worker). The generation
-- never repeats on a row, so writes that also compare it refuse a stale claim.
--
-- A constant default adds the column without rewriting the table.
ALTER TABLE job_queue
    ADD COLUMN claim_generation bigint NOT NULL DEFAULT 0;

-- The trigger, not the claim statement, advances the generation. Binaries that
-- predate this column then advance it too, and no claim can skip it. It is
-- never reset, including when a lease is released or a run advances.
CREATE FUNCTION record_job_queue_status_transition()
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

CREATE TRIGGER trg_job_queue_status_transition
BEFORE UPDATE OF status ON job_queue
FOR EACH ROW
EXECUTE FUNCTION record_job_queue_status_transition();

-- Omit this migration from runledger_migration_history: binaries that predate
-- the column keep working against this schema. Their own writes do not compare
-- the generation, so drain them before relying on the new fence.
