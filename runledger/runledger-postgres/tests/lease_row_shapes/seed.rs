//! Direct SQL writes of one cell's rows, as a non-library writer could.

use runledger_postgres::DbPool;
use sqlx::types::Uuid;
use sqlx::{Postgres, Transaction};

use super::cells::{EntryPoint, RowSpec, base_spec};
use super::domain::{
    AttemptRowClass, AttemptRowKey, CALLER, HEALTHY_EXPIRY, HEALTHY_FIRST_EXPIRY, HEALTHY_OWNER,
    HEALTHY_STARTED, LegacyEventClass, PAST,
};

pub const JOB_TYPE: &str = "jobs.test.lease_row_shape";

/// Rows a cell writes. Batch entry points also carry a healthy companion.
#[derive(Clone, Copy, Debug)]
pub enum CellRows {
    Single { odd: Uuid },
    Batch { odd: Uuid, healthy: Uuid },
}

impl CellRows {
    pub fn for_cell(entry: EntryPoint, index: u128) -> Self {
        let odd = Uuid::from_u128((index << 8) | 0x0d);
        match entry {
            EntryPoint::Claim(..) | EntryPoint::Reaper(_) => Self::Batch {
                odd,
                healthy: Uuid::from_u128((index << 8) | 0x4e),
            },
            EntryPoint::ReleaseUnstarted | EntryPoint::Heartbeat => Self::Single { odd },
        }
    }

    pub const fn odd(self) -> Uuid {
        match self {
            Self::Single { odd } | Self::Batch { odd, .. } => odd,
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

fn classify_setup_error(error: sqlx::Error) -> SeedOutcome {
    match &error {
        sqlx::Error::Database(db) if db.code().is_some_and(|code| code.starts_with("23")) => {
            SeedOutcome::Unrepresentable {
                sqlstate: db.code().map(|code| code.into_owned()).unwrap_or_default(),
                constraint: db.constraint().unwrap_or("-").to_owned(),
            }
        }
        _ => panic!("harness setup failed outside SQLSTATE class 23: {error}"),
    }
}

const INSERT_JOB_SQL: &str = "INSERT INTO job_queue (
        id, job_type, payload, status, priority, run_number, attempt, max_attempts,
        timeout_seconds, next_run_at, lease_expires_at, last_heartbeat_at, worker_id,
        started_at, finished_at, stage
     ) VALUES (
        $1, $2, '{}'::jsonb, ($3::text)::job_status, $4, 1, $5, $6, 60,
        ($7::text)::timestamptz, ($8::text)::timestamptz, ($9::text)::timestamptz, $10,
        ($11::text)::timestamptz, ($12::text)::timestamptz, $13
     )";

const INSERT_ATTEMPT_SQL: &str = "INSERT INTO job_attempts (
        job_id, run_number, attempt, worker_id, leased_at, started_at, claim_origin,
        execution_started_persisted_at
     ) VALUES (
        $1, 1, $2, $3, ($4::text)::timestamptz, ($4::text)::timestamptz, $5,
        ($6::text)::timestamptz
     )";

const INSERT_LEGACY_EVENT_SQL: &str = "INSERT INTO job_events (
        job_id, run_number, attempt, event_type, stage, payload, occurred_at
     ) VALUES ($1, 1, $2, 'STAGE_CHANGED', 'running', '{}'::jsonb, ($3::text)::timestamptz)";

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
        AttemptRowClass::DirectStarted => ("DIRECT", Some(PAST)),
        AttemptRowClass::PrestartUnstarted => ("WORKER_PRESTART", None),
        AttemptRowClass::PrestartStarted => ("WORKER_PRESTART", Some(PAST)),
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
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

async fn insert_legacy_event(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    spec: &RowSpec,
) -> Result<(), sqlx::Error> {
    match spec.legacy_event {
        LegacyEventClass::Absent => Ok(()),
        LegacyEventClass::Present => sqlx::query(INSERT_LEGACY_EVENT_SQL)
            .bind(id)
            .bind(spec.attempt)
            .bind(PAST)
            .execute(&mut **tx)
            .await
            .map(|_| ()),
    }
}

async fn insert_healthy(
    tx: &mut Transaction<'_, Postgres>,
    entry: EntryPoint,
    odd_spec: &RowSpec,
    healthy: Uuid,
) -> Result<(), sqlx::Error> {
    match entry {
        EntryPoint::Claim(..) => {
            let spec = base_spec(entry);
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
            tx.commit().await.expect("commit cell setup");
            SeedOutcome::Seeded
        }
        Err(error) => {
            tx.rollback().await.expect("rollback rejected cell setup");
            classify_setup_error(error)
        }
    }
}
