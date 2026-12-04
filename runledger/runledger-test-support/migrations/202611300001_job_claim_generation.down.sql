-- Dropping the column loses every generation. Run this only after every binary
-- that compares the generation, and every lease it holds, has been drained.
DROP TRIGGER IF EXISTS trg_job_queue_status_transition ON job_queue;
DROP FUNCTION IF EXISTS record_job_queue_status_transition();
ALTER TABLE job_queue DROP COLUMN claim_generation;
