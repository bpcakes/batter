WITH eligible_resource_jobs AS MATERIALIZED (
    SELECT
        jq.id,
        jq.execution_resource_key,
        jq.priority,
        jq.next_run_at,
        jq.created_at
    FROM job_queue jq
    WHERE jq.status = 'PENDING'
      AND jq.next_run_at <= now()
      AND ($2::text[] IS NULL OR jq.job_type = ANY($2::text[]))
      AND jq.execution_resource_key IS NOT NULL
      AND NOT EXISTS (
          SELECT 1
          FROM job_execution_resource_claims rc
          WHERE rc.resource_key = jq.execution_resource_key
      )
    ORDER BY
        jq.priority DESC,
        jq.next_run_at ASC,
        jq.created_at ASC,
        jq.id ASC
    LIMIT $3
),
resource_heads AS MATERIALIZED (
    SELECT DISTINCT ON (eligible.execution_resource_key)
        eligible.id
    FROM eligible_resource_jobs eligible
    ORDER BY
        eligible.execution_resource_key,
        eligible.priority DESC,
        eligible.next_run_at ASC,
        eligible.created_at ASC,
        eligible.id ASC
),
candidates AS MATERIALIZED (
    -- Pass over jobs whose step is locked: a claim that waited for the step would stall,
    -- or deadlock, behind the transaction holding the run. The step lookup is a scalar
    -- subquery because PostgreSQL hashes the whole table for NOT EXISTS here.
    -- Keep resource-claim inserts out of this query so claims never wait on
    -- job_execution_resource_claims while holding workflow_steps locks.
    SELECT due.*
    FROM (
        SELECT
            jq.id,
            jq.execution_resource_key,
            jq.priority,
            jq.next_run_at,
            jq.created_at
        FROM job_queue jq
        WHERE jq.status = 'PENDING'
          AND jq.next_run_at <= now()
          AND ($2::text[] IS NULL OR jq.job_type = ANY($2::text[]))
          AND (
              jq.execution_resource_key IS NULL
              OR (
                  NOT EXISTS (
                      SELECT 1
                      FROM job_execution_resource_claims rc
                      WHERE rc.resource_key = jq.execution_resource_key
                  )
                  AND jq.id IN (SELECT id FROM resource_heads)
              )
          )
        ORDER BY
            jq.priority DESC,
            jq.next_run_at ASC,
            jq.created_at ASC,
            jq.id ASC
        FOR UPDATE OF jq SKIP LOCKED
    ) due
    WHERE (SELECT 1 FROM workflow_steps ws WHERE ws.job_id = due.id) IS NULL
       OR EXISTS (
           SELECT 1
           FROM workflow_steps ws
           WHERE ws.job_id = due.id
           FOR NO KEY UPDATE SKIP LOCKED
       )
    LIMIT $1
)
SELECT
    c.id AS "id!",
    (c.execution_resource_key IS NOT NULL) AS "has_execution_resource_key!"
FROM candidates c
ORDER BY
    c.priority DESC,
    c.next_run_at ASC,
    c.created_at ASC,
    c.id ASC
