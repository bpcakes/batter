//! Direct SQL writes of one cell's rows, as a non-library writer could.

use runledger_postgres::DbPool;
use sqlx::types::Uuid;
use sqlx::{Postgres, Transaction};

use super::cells::{EntryPoint, Factor, RowSpec, base_spec, companion_spec};
use super::domain::{
    AttemptRowClass, AttemptRowKey, CALLER, HEALTHY_EXPIRY, HEALTHY_FIRST_EXPIRY, HEALTHY_OWNER,
    HEALTHY_STARTED, LegacyEventClass, PAST,
};

pub const JOB_TYPE: &str = "jobs.test.lease_row_shape";

/// Rows a cell writes. Batch entry points also carry a healthy companion.
#[derive(Clone, Copy, Debug)]
pub enum CellRows {
    Single { odd: Uuid, caller: Caller },
    Batch { odd: Uuid, healthy: Uuid },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    Current,
    PreviousRun,
    PreviousAttempt,
    PreviousClaim,
}

impl Caller {
    pub const fn identity(
        self,
        odd: Uuid,
        spec: &RowSpec,
    ) -> runledger_postgres::jobs::JobLeaseIdentity<'static> {
        // Each caller differs from the row in exactly one field. A real claim
        // cannot leave every seeded shape behind, so this builds the identity.
        let (run, attempt, generation) = match self {
            Self::Current => (spec.run_number, spec.attempt, spec.claim_generation),
            Self::PreviousRun => (spec.run_number - 1, spec.attempt, spec.claim_generation),
            Self::PreviousAttempt => (spec.run_number, spec.attempt - 1, spec.claim_generation),
            Self::PreviousClaim => (spec.run_number, spec.attempt, spec.claim_generation - 1),
        };
        runledger_postgres::jobs::test_support::job_lease_identity(
            odd, run, attempt, CALLER, generation,
        )
    }
}

impl CellRows {
    pub fn for_factor(entry: EntryPoint, index: u128, factor: Factor) -> Self {
        match Self::for_cell(entry, index) {
            Self::Single { odd, .. } => Self::Single {
                odd,
                caller: match factor {
                    Factor::PreviousRunCaller => Caller::PreviousRun,
                    Factor::PreviousAttemptCaller => Caller::PreviousAttempt,
                    Factor::PreviousClaimCaller => Caller::PreviousClaim,
                    _ => Caller::Current,
                },
            },
            batch => batch,
        }
    }

    pub fn for_cell(entry: EntryPoint, index: u128) -> Self {
        let odd = Uuid::from_u128((index << 8) | 0x0d);
        match entry {
            EntryPoint::Claim(..) | EntryPoint::Reaper(_) => Self::Batch {
                odd,
                healthy: Uuid::from_u128((index << 8) | 0x4e),
            },
            EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat => Self::Single {
                odd,
                caller: Caller::Current,
            },
        }
    }

    pub const fn odd(self) -> Uuid {
        match self {
            Self::Single { odd, .. } | Self::Batch { odd, .. } => odd,
        }
    }
}

#[derive(Debug)]
pub enum SeedOutcome {
    Seeded,
    Unrepresentable {
        sqlstate: String,
        constraint: String,
    },
}

pub async fn reset(pool: &DbPool) {
    sqlx::query("DELETE FROM job_queue")
        .execute(pool)
        .await
        .expect("reset job_queue between cells");
}

/// These database constraints are part of the fixture domain. A new class-23
/// failure on a representable row is a setup failure, even for a non-control.
fn schema_rejections(spec: &RowSpec) -> Vec<(&'static str, &'static str)> {
    use super::domain::{OwnerClass, TimestampClass};
    let mut expected = Vec::new();
    if spec.attempt < 0 {
        expected.push(("23514", "chk_job_queue_attempt_nonnegative"));
    }
    if spec.next_run_at == TimestampClass::Null {
        expected.push(("23502", "next_run_at"));
    }
    if matches!(spec.worker_id, OwnerClass::Empty | OwnerClass::Spaces) {
        expected.push(("23514", "chk_job_queue_worker_id_not_blank"));
    }
    if spec.attempt <= 0
        && spec.attempt_row.key == AttemptRowKey::Current
        && spec.attempt_row.class != AttemptRowClass::Absent
    {
        expected.push(("23514", "chk_job_attempts_attempt_positive"));
    }
    if spec.attempt <= 0 && spec.legacy_event.first().is_some() {
        expected.push(("23514", "chk_job_events_attempt_nonnegative"));
    }
    expected
}

fn classify_setup_error(error: sqlx::Error, spec: &RowSpec) -> SeedOutcome {
    if let sqlx::Error::Database(db) = &error {
        let code = db.code().unwrap_or_default();
        let name = db
            .constraint()
            .or_else(|| {
                db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()?
                    .column()
            })
            .unwrap_or("-");
        if schema_rejections(spec).contains(&(code.as_ref(), name)) {
            return SeedOutcome::Unrepresentable {
                sqlstate: code.into_owned(),
                constraint: name.to_owned(),
            };
        }
    }
    panic!("unexpected setup failure for {spec:?}: {error}");
}

const INSERT_JOB_SQL: &str = "INSERT INTO job_queue (
        id, job_type, payload, checkpoint, organization_id, status, priority, run_number, attempt, max_attempts,
        timeout_seconds, next_run_at, lease_expires_at, last_heartbeat_at, worker_id,
        started_at, finished_at, stage, claim_generation
     ) VALUES (
        $1, $2, jsonb_build_object('job', $1::uuid), CASE WHEN $14 > 1 THEN 'null'::jsonb ELSE jsonb_build_object('offset', 2) END, $15, ($3::text)::job_status, $4, $14, $5, $6, 60,
        ($7::text)::timestamptz, ($8::text)::timestamptz, ($9::text)::timestamptz, $10,
        ($11::text)::timestamptz, ($12::text)::timestamptz, $13, $16
     )";

const INSERT_ATTEMPT_SQL: &str = "INSERT INTO job_attempts (
        job_id, run_number, attempt, worker_id, leased_at, started_at, claim_origin,
        execution_started_persisted_at
     ) VALUES (
        $1, $7, $2, $3, ($4::text)::timestamptz, ($4::text)::timestamptz, $5,
        ($6::text)::timestamptz
     )";

const INSERT_LEGACY_EVENT_SQL: &str = "INSERT INTO job_events (
        job_id, run_number, attempt, event_type, stage, payload, occurred_at
     ) VALUES ($1, $4, $2, 'STAGE_CHANGED', 'running', '{}'::jsonb, ($3::text)::timestamptz)";

/// A different UUID namespace keeps a tenant substitution observable on every row.
fn organization_for(job_id: Uuid) -> Uuid {
    Uuid::from_u128(job_id.as_u128() | (1 << 127))
}

async fn insert_job(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    priority: i32,
    spec: &RowSpec,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_JOB_SQL)
        .bind(id)
        .bind(JOB_TYPE)
        .bind(spec.status.sql())
        .bind(priority)
        .bind(spec.attempt)
        .bind(spec.max_attempts)
        .bind(spec.next_run_at.sql())
        .bind(spec.lease_expires_at.sql())
        .bind(spec.last_heartbeat_at.sql())
        .bind(spec.worker_id.sql())
        .bind(spec.started_at.sql())
        .bind(spec.finished_at.sql())
        .bind(spec.stage.sql())
        .bind(spec.run_number)
        .bind(organization_for(id))
        .bind(spec.claim_generation)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

async fn insert_attempt_row(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    spec: &RowSpec,
) -> Result<(), sqlx::Error> {
    let (origin, started) = match spec.attempt_row.class {
        AttemptRowClass::Absent => return Ok(()),
        AttemptRowClass::DirectUnstarted => ("DIRECT", None),
        AttemptRowClass::DirectStarted(time) => ("DIRECT", Some(time.sql())),
        AttemptRowClass::PrestartUnstarted => ("WORKER_PRESTART", None),
        AttemptRowClass::PrestartStarted(time) => ("WORKER_PRESTART", Some(time.sql())),
    };
    let attempt = match spec.attempt_row.key {
        AttemptRowKey::Current => spec.attempt,
        AttemptRowKey::Next => spec.attempt.saturating_add(1),
    };
    sqlx::query(INSERT_ATTEMPT_SQL)
        .bind(id)
        .bind(attempt)
        .bind(CALLER)
        .bind(PAST)
        .bind(origin)
        .bind(started)
        .bind(spec.run_number)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

async fn insert_legacy_event(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    spec: &RowSpec,
) -> Result<(), sqlx::Error> {
    let times = match spec.legacy_event {
        LegacyEventClass::Absent => return Ok(()),
        LegacyEventClass::Present(first) => [Some(first), None],
        LegacyEventClass::Repeated { first, later } => [Some(first), Some(later)],
    };
    for time in times.into_iter().flatten() {
        sqlx::query(INSERT_LEGACY_EVENT_SQL)
            .bind(id)
            .bind(spec.attempt)
            .bind(time.sql())
            .bind(spec.run_number)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn insert_healthy(
    tx: &mut Transaction<'_, Postgres>,
    entry: EntryPoint,
    odd_spec: &RowSpec,
    healthy: Uuid,
) -> Result<(), sqlx::Error> {
    match entry {
        EntryPoint::Claim(..) => {
            let spec = companion_spec(entry);
            insert_job(tx, healthy, 100, &spec).await
        }
        EntryPoint::Reaper(_) => {
            sqlx::query(
                "INSERT INTO job_queue (
                    id, job_type, payload, status, priority, run_number, attempt, max_attempts,
                    timeout_seconds, next_run_at, lease_expires_at, last_heartbeat_at,
                    worker_id, started_at, stage
                 ) VALUES (
                    $1, $2, '{}'::jsonb, 'LEASED', 100, 1, 1, 3, 60, ($3::text)::timestamptz,
                    ($4::text)::timestamptz, ($3::text)::timestamptz, $5,
                    ($3::text)::timestamptz, 'queued'
                 )",
            )
            .bind(healthy)
            .bind(JOB_TYPE)
            .bind(HEALTHY_STARTED)
            // Make a valid control exercise the companion-first order. A
            // limit-one reaper must use its second call to reap the odd row.
            .bind(if *odd_spec == base_spec(entry) {
                HEALTHY_FIRST_EXPIRY
            } else {
                HEALTHY_EXPIRY
            })
            .bind(HEALTHY_OWNER)
            .execute(&mut **tx)
            .await?;
            sqlx::query(INSERT_ATTEMPT_SQL)
                .bind(healthy)
                .bind(1_i32)
                .bind(HEALTHY_OWNER)
                .bind(HEALTHY_STARTED)
                .bind("DIRECT")
                .bind(None::<&str>)
                .bind(1_i32)
                .execute(&mut **tx)
                .await
                .map(|_| ())
        }
        EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat => Ok(()),
    }
}

async fn write_cell(
    tx: &mut Transaction<'_, Postgres>,
    entry: EntryPoint,
    spec: &RowSpec,
    rows: CellRows,
) -> Result<(), sqlx::Error> {
    let odd = rows.odd();
    insert_job(tx, odd, 200, spec).await?;
    let history = if spec.run_number > 1 {
        Some((spec.run_number - 1, 1))
    } else if matches!(entry, EntryPoint::Claim(..))
        && spec.status == super::domain::StatusClass::Pending
        && spec.attempt > 0
    {
        Some((spec.run_number, spec.attempt))
    } else if spec.attempt > 1 && !matches!(entry, EntryPoint::Claim(..)) {
        Some((spec.run_number, spec.attempt - 1))
    } else {
        None
    };
    if let Some((run, attempt)) = history {
        sqlx::query("INSERT INTO job_attempts
            (job_id, run_number, attempt, worker_id, leased_at, started_at, finished_at, outcome, error_code, retry_delay_ms, requested_retry_not_before, effective_next_run_at, retry_timing_source)
            VALUES ($1, $4, $5, $2, $3::text::timestamptz, $3::text::timestamptz, $3::text::timestamptz,
                    'RETRYABLE', 'history.failure', 1000, $3::text::timestamptz, $3::text::timestamptz, 'HANDLER_NOT_BEFORE')")
            .bind(odd).bind(CALLER).bind(PAST).bind(run).bind(attempt).execute(&mut **tx).await?;
        if run == spec.run_number {
            sqlx::query("UPDATE job_queue SET status_reason='RETRYABLE', last_error_code='history.failure',
                last_error_message='Prior attempt failed.', output=jsonb_build_object('prior', true),
                progress_done=2, progress_total=5 WHERE id=$1")
                .bind(odd).execute(&mut **tx).await?;
        }
        sqlx::query(INSERT_LEGACY_EVENT_SQL)
            .bind(odd)
            .bind(attempt)
            .bind(PAST)
            .bind(run)
            .execute(&mut **tx)
            .await?;
        if run < spec.run_number {
            sqlx::query("UPDATE job_queue SET output='null'::jsonb, enqueue_request=jsonb_build_object('job',id) WHERE id=$1")
                .bind(odd)
                .execute(&mut **tx)
                .await?;
            sqlx::query("INSERT INTO job_dead_letters (job_id,job_type,organization_id,run_number,attempt,error_code,payload_snapshot,failed_at)
                VALUES ($1,$2,$6,$3,$4,'history.failure','{}'::jsonb,$5::text::timestamptz)")
                .bind(odd).bind(JOB_TYPE).bind(run).bind(attempt).bind(PAST).bind(organization_for(odd)).execute(&mut **tx).await?;
        }
    }
    insert_attempt_row(tx, odd, spec).await?;
    insert_legacy_event(tx, odd, spec).await?;
    match rows {
        CellRows::Batch { healthy, .. } => insert_healthy(tx, entry, spec, healthy).await,
        CellRows::Single { .. } => Ok(()),
    }
}

/// Writes the cell in one transaction; a class-23 rejection rolls it back.
pub async fn seed(pool: &DbPool, entry: EntryPoint, spec: &RowSpec, rows: CellRows) -> SeedOutcome {
    let mut tx = pool.begin().await.expect("begin cell setup");
    match write_cell(&mut tx, entry, spec, rows).await {
        Ok(()) => {
            assert!(
                schema_rejections(spec).is_empty(),
                "database accepted a seed expected to violate a constraint: {spec:?}"
            );
            tx.commit().await.expect("commit cell setup");
            SeedOutcome::Seeded
        }
        Err(error) => {
            tx.rollback().await.expect("rollback rejected cell setup");
            classify_setup_error(error, spec)
        }
    }
}
