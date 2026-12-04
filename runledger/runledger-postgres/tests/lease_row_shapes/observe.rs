//! Byte-level snapshots, row deltas and the library's own read-back.

pub use super::diagnostic::{ObservedError, error_detail};
use chrono::{DateTime, TimeDelta, Utc};
use runledger_core::jobs::{JobStage, JobStatus};
use runledger_postgres::DbPool;
use runledger_postgres::jobs::{
    ClaimedJob, JobQueueRecord, get_job_by_id, test_support::job_lease_identity,
};
use serde_json::Value;
use sqlx::types::Uuid;

/// Text-only snapshot: no persisted timestamp is decoded through chrono.
#[derive(Clone, Debug, PartialEq)]
pub enum Snapshot {
    Present {
        queue: Value,
        attempts: Vec<Value>,
        events: Vec<Value>,
        dead_letter: Option<Value>,
        deferral_statement_at: Option<DateTime<Utc>>,
        sampled_at: DateTime<Utc>,
    },
    Missing,
}

#[derive(sqlx::FromRow)]
struct PersistedRows {
    queue: Value,
    attempts: sqlx::types::Json<Vec<Value>>,
    events: sqlx::types::Json<Vec<Value>>,
    dead_letter: Option<Value>,
    deferral_statement_at: Option<DateTime<Utc>>,
    sampled_at: DateTime<Utc>,
}

/// Compile one raw snapshot query for the migrated schema. PostgreSQL's JSON
/// conversion conflates SQL NULL and JSON null. Omit SQL-NULL keys of every
/// JSON column across all four relations before comparing their records.
pub struct Observer<'a> {
    pub pool: &'a DbPool,
    query: String,
}

impl<'a> Observer<'a> {
    pub async fn new(pool: &'a DbPool) -> Self {
        // Capture the clock of the actual deferral statement independently of
        // the computed deadline. The production trigger timestamps updated_at
        // at BEGIN, which may precede a lock wait.
        sqlx::raw_sql(
            "CREATE TABLE observed_deferrals (
                 job_id uuid PRIMARY KEY REFERENCES job_queue ON DELETE CASCADE,
                 statement_at timestamptz NOT NULL
             );
             CREATE FUNCTION observe_deferral() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 INSERT INTO observed_deferrals VALUES (NEW.id, statement_timestamp())
                 ON CONFLICT (job_id) DO UPDATE SET statement_at = EXCLUDED.statement_at;
                 RETURN NULL;
             END $$;
             CREATE TRIGGER observe_deferral AFTER UPDATE ON job_queue
                 FOR EACH ROW WHEN (NEW.reap_deferred_until IS DISTINCT FROM OLD.reap_deferred_until
                                    AND NEW.reap_deferred_until IS NOT NULL)
                 EXECUTE FUNCTION observe_deferral()",
        )
        .execute(pool)
        .await
        .expect("install deferral clock probe");
        let columns = sqlx::query_as::<_, (String, String)>(
            "SELECT c.relname::text, format('CASE WHEN %I IS NULL THEN %L END', a.attname, a.attname)
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
             WHERE c.oid IN ('job_queue'::regclass, 'job_attempts'::regclass,
                             'job_events'::regclass, 'job_dead_letters'::regclass)
               AND a.attnum > 0 AND NOT a.attisdropped
               AND a.atttypid IN ('json'::regtype, 'jsonb'::regtype)
             ORDER BY a.attnum",
        ).fetch_all(pool).await.expect("inspect JSON columns in the lease snapshot");
        let projection = |table, alias| {
            let keys: Vec<_> = columns
                .iter()
                .filter(|(name, _)| name == table)
                .map(|(_, expression)| expression.as_str())
                .collect();
            // Each projection runs in its own SELECT, with this table local.
            format!(
                "(to_jsonb({alias}) - array_remove(ARRAY[{}]::text[], NULL))",
                keys.join(", ")
            )
        };
        let queue = projection("job_queue", "jq");
        let attempt = projection("job_attempts", "ja");
        let event = projection("job_events", "je");
        let letter = projection("job_dead_letters", "dl");
        let query = format!("SELECT
            {queue} AS queue,
            (SELECT COALESCE(jsonb_agg({attempt} ORDER BY ja.run_number, ja.attempt, ja.id), '[]'::jsonb)
             FROM job_attempts ja WHERE ja.job_id = jq.id) AS attempts,
            (SELECT COALESCE(jsonb_agg({event} ORDER BY je.id), '[]'::jsonb)
             FROM job_events je WHERE je.job_id = jq.id) AS events,
            (SELECT {letter} FROM job_dead_letters dl WHERE dl.job_id = jq.id) AS dead_letter,
            d.statement_at AS deferral_statement_at, clock_timestamp() AS sampled_at
            FROM job_queue jq LEFT JOIN observed_deferrals d ON d.job_id = jq.id WHERE jq.id = $1");
        Self { pool, query }
    }

    async fn snapshot(&self, id: Uuid) -> Snapshot {
        // Table aliases are literals above, catalog names are quoted by PostgreSQL
        // as identifiers (%I) and literals (%L), and the job ID stays bound.
        let row = sqlx::query_as::<_, PersistedRows>(sqlx::AssertSqlSafe(self.query.as_str()))
            .bind(id)
            .fetch_optional(self.pool)
            .await
            .expect("read persisted lease snapshot");
        match row {
            Some(raw) => Snapshot::Present {
                queue: raw.queue,
                attempts: raw.attempts.0,
                events: raw.events.0,
                dead_letter: raw.dead_letter,
                deferral_statement_at: raw.deferral_statement_at,
                sampled_at: raw.sampled_at,
            },
            None => Snapshot::Missing,
        }
    }

    pub async fn read(&self, id: Uuid) -> Observation {
        let snapshot = self.snapshot(id).await;
        let read = read_back(self.pool, id, &snapshot).await;
        Observation { snapshot, read }
    }
}

impl Snapshot {
    pub fn queue_timestamp(&self, column: &str) -> Option<DateTime<Utc>> {
        let Self::Present { queue, .. } = self else {
            return None;
        };
        queue[column].as_str()?.parse().ok()
    }

    pub fn matches_claim(&self, claim: &ClaimedJob) -> bool {
        let Self::Present { queue, .. } = self else {
            return false;
        };
        let (Some(generation), Some(worker)) = (
            queue["claim_generation"].as_i64(),
            queue["worker_id"].as_str(),
        ) else {
            return false;
        };
        // matches_record checks the job, run and attempt against the raw row.
        self.matches_record(claim.record())
            && claim.identity()
                == job_lease_identity(
                    claim.id,
                    claim.run_number,
                    claim.attempt(),
                    worker,
                    generation,
                )
    }

    /// Compare the public lease value against PostgreSQL's independent text representation.
    pub fn matches_record(&self, record: &JobQueueRecord) -> bool {
        let Self::Present { queue, .. } = self else {
            return false;
        };
        let timestamp = |column: &str, returned: Option<DateTime<Utc>>| match returned {
            None => queue.get(column).is_some_and(Value::is_null),
            Some(time) => {
                queue[column]
                    .as_str()
                    .and_then(|raw| raw.parse::<DateTime<Utc>>().ok())
                    == Some(time)
            }
        };
        let retry = match &record.lease {
            runledger_postgres::jobs::JobLeaseState::Leased {
                reap_eligibility: runledger_postgres::jobs::ReapEligibility::DeferredUntil(deadline),
                ..
            } => Some(*deadline),
            _ => None,
        };
        let fields = serde_json::json!({
            "job_type": record.job_type.as_str(), "organization_id": record.organization_id,
            "priority": record.priority, "payload": record.payload, "timeout_seconds": record.timeout_seconds,
            "progress_done": record.progress_done, "progress_total": record.progress_total,
            "idempotency_key": record.idempotency_key,
            "status_reason":record.status_reason, "last_error_code":record.last_error_code, "last_error_message":record.last_error_message,
        });
        fields
            .as_object()
            .expect("record fields")
            .iter()
            .all(|(key, value)| queue.get(key) == Some(value))
            && queue.get("output") == record.output.as_ref()
            && queue.get("checkpoint") == record.checkpoint.as_ref()
            && queue["progress_pct"].as_f64() == record.progress_pct
            && timestamp("reap_deferred_until", retry)
            && timestamp("created_at", Some(record.created_at))
            && timestamp("updated_at", Some(record.updated_at))
            && queue["id"] == record.id.to_string()
            && queue["status"] == record.status().as_db_value()
            && queue["stage"] == record.stage.as_db_value()
            && queue["attempt"] == record.attempt()
            && queue["run_number"] == record.run_number
            && queue["max_attempts"] == record.max_attempts
            && queue["worker_id"] == serde_json::json!(record.owner())
            && match record.status() {
                JobStatus::Leased => {
                    record.quiescence_until().is_none()
                        && timestamp("lease_expires_at", record.lease_expiry())
                }
                JobStatus::Canceled => {
                    record.lease_expiry().is_none()
                        && timestamp("lease_expires_at", record.quiescence_until())
                }
                _ => {
                    record.lease_expiry().is_none()
                        && record.quiescence_until().is_none()
                        && queue["lease_expires_at"].is_null()
                }
            }
            && timestamp("last_heartbeat_at", record.last_heartbeat_at())
            && timestamp("started_at", record.started_at())
            && timestamp("finished_at", record.finished_at())
            && match record.status() {
                JobStatus::Pending => timestamp("next_run_at", record.next_run_at()),
                _ => record.next_run_at().is_none(),
            }
    }
}

pub enum Deadline {
    FromTransaction(&'static str),
    ReaperDeferral,
}

/// Check the exact interval in the persisted row, with its base time bracketed
/// by samples from the same database clock before and after the invocation.
pub fn persisted_deadline(
    before: &Snapshot,
    after: &Snapshot,
    deadline: Deadline,
    delay: TimeDelta,
) -> Option<DateTime<Utc>> {
    let (
        Snapshot::Present {
            sampled_at: lower, ..
        },
        Snapshot::Present {
            deferral_statement_at,
            sampled_at: upper,
            ..
        },
    ) = (before, after)
    else {
        return None;
    };
    let selected_at = after.queue_timestamp("updated_at")?;
    let (base, column) = match deadline {
        Deadline::FromTransaction(column) => (selected_at, column),
        Deadline::ReaperDeferral => ((*deferral_statement_at)?, "reap_deferred_until"),
    };
    let end = after.queue_timestamp(column)?;
    (*lower <= selected_at
        && selected_at <= base
        && base <= *upper
        && base.checked_add_signed(delay)? == end)
        .then_some(end)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangedPart {
    QueueColumn(String),
    AttemptRows,
    EventRows,
    DeadLetter,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RowDelta {
    Unchanged,
    Changed(Vec<ChangedPart>),
    Vanished,
    Appeared,
}

impl RowDelta {
    /// Whether every change is one of the reaper's deferral writes.
    pub fn only_deferral_columns(&self) -> bool {
        match self {
            Self::Changed(parts) => parts.iter().all(|part| {
                matches!(part, ChangedPart::QueueColumn(column)
                    if column == "reap_deferred_until" || column == "updated_at")
            }),
            Self::Unchanged | Self::Vanished | Self::Appeared => false,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Unchanged => "unchanged".to_owned(),
            Self::Vanished => "row deleted".to_owned(),
            Self::Appeared => "row inserted".to_owned(),
            Self::Changed(parts) => {
                let parts: Vec<String> = parts
                    .iter()
                    .map(|part| match part {
                        ChangedPart::QueueColumn(column) => column.clone(),
                        ChangedPart::AttemptRows => "job_attempts".to_owned(),
                        ChangedPart::EventRows => "job_events".to_owned(),
                        ChangedPart::DeadLetter => "job_dead_letters".to_owned(),
                    })
                    .collect();
                format!("changed[{}]", parts.join(","))
            }
        }
    }
}

fn changed_columns(before: &Value, after: &Value) -> Vec<ChangedPart> {
    match (before, after) {
        (Value::Object(before), Value::Object(after)) => {
            let mut columns: Vec<&String> = before.keys().chain(after.keys()).collect();
            columns.sort();
            columns.dedup();
            columns
                .into_iter()
                .filter(|column| before.get(*column) != after.get(*column))
                .map(|column| ChangedPart::QueueColumn(column.clone()))
                .collect()
        }
        _ => panic!("job_queue snapshots must be JSON objects"),
    }
}

pub fn delta(before: &Snapshot, after: &Snapshot) -> RowDelta {
    match (before, after) {
        (Snapshot::Missing, Snapshot::Missing) => RowDelta::Unchanged,
        (Snapshot::Missing, Snapshot::Present { .. }) => RowDelta::Appeared,
        (Snapshot::Present { .. }, Snapshot::Missing) => RowDelta::Vanished,
        (
            Snapshot::Present {
                queue: queue_before,
                attempts: attempts_before,
                events: events_before,
                dead_letter: prior_letter,
                ..
            },
            Snapshot::Present {
                queue: queue_after,
                attempts: attempts_after,
                events: events_after,
                dead_letter: next_letter,
                ..
            },
        ) => {
            let mut parts = changed_columns(queue_before, queue_after);
            if attempts_before != attempts_after {
                parts.push(ChangedPart::AttemptRows);
            }
            if prior_letter != next_letter {
                parts.push(ChangedPart::DeadLetter);
            }
            if events_before != events_after {
                parts.push(ChangedPart::EventRows);
            }
            match parts.is_empty() {
                true => RowDelta::Unchanged,
                false => RowDelta::Changed(parts),
            }
        }
    }
}

/// The library's own decode of the odd row through `get_job_by_id`.
#[derive(Clone, Debug)]
pub enum ReadBack {
    Decodes {
        run_number: i32,
        owner: Option<String>,
        status: JobStatus,
        stage: JobStage,
        attempt: i32,
        max_attempts: i32,
    },
    Inconsistent,
    Rejected(ObservedError),
    Missing,
    Panicked(String),
}

impl ReadBack {
    pub fn describe(&self) -> String {
        match self {
            Self::Decodes {
                status,
                attempt,
                max_attempts,
                ..
            } => format!("decodes({status:?} a={attempt}/{max_attempts})"),
            Self::Rejected(error) => format!("rejected({error})"),
            Self::Inconsistent => "decoded value differs from persisted row".to_owned(),
            Self::Missing => "missing".to_owned(),
            Self::Panicked(message) => format!("read panicked({message})"),
        }
    }
}

async fn read_back(pool: &DbPool, id: Uuid, raw: &Snapshot) -> ReadBack {
    let pool = pool.clone();
    let joined = tokio::spawn(async move { get_job_by_id(&pool, None, id).await }).await;
    match joined {
        Ok(Ok(Some(record))) if !raw.matches_record(&record) => ReadBack::Inconsistent,
        Ok(Ok(Some(record))) => ReadBack::Decodes {
            stage: record.stage,
            run_number: record.run_number,
            owner: record.owner().map(str::to_owned),
            status: record.status(),
            attempt: record.attempt(),
            max_attempts: record.max_attempts,
        },
        Ok(Ok(None)) => ReadBack::Missing,
        Ok(Err(error)) => ReadBack::Rejected(error_detail(&error)),
        Err(join) => ReadBack::Panicked(super::invoke::panic_text(join)),
    }
}

/// A database observation used on either side of an entry point for either job.
pub struct Observation {
    pub snapshot: Snapshot,
    pub read: ReadBack,
}

#[test]
fn a_missing_row_is_observable_at_later_call_boundaries() {
    let row = Snapshot::Present {
        queue: serde_json::json!({}),
        attempts: vec![],
        events: vec![],
        dead_letter: None,
        deferral_statement_at: None,
        sampled_at: DateTime::UNIX_EPOCH,
    };
    assert_eq!(delta(&row, &Snapshot::Missing), RowDelta::Vanished);
    assert_eq!(
        delta(&Snapshot::Missing, &Snapshot::Missing),
        RowDelta::Unchanged
    );
    assert_eq!(delta(&Snapshot::Missing, &row), RowDelta::Appeared);
}

/// Exercise the PostgreSQL projection itself before the matrix relies on it.
pub async fn verify_enqueue_request_nulls(observer: &Observer<'_>) {
    use super::cells::{EntryPoint, base_spec};
    use super::seed::{self, CellRows, SeedOutcome};
    let entry = EntryPoint::ReleaseUnstarted;
    let rows = CellRows::for_cell(entry, 0);
    assert!(matches!(
        seed::seed(observer.pool, entry, &base_spec(entry), rows).await,
        SeedOutcome::Seeded
    ));
    let before = observer.snapshot(rows.odd()).await;
    sqlx::query("UPDATE job_queue SET enqueue_request = 'null'::jsonb WHERE id = $1")
        .bind(rows.odd())
        .execute(observer.pool)
        .await
        .expect("write a present JSON null");
    let after = observer.snapshot(rows.odd()).await;
    let (Snapshot::Present { queue: old, .. }, Snapshot::Present { queue: new, .. }) =
        (&before, &after)
    else {
        panic!("projection self-test row disappeared")
    };
    assert_eq!(old.get("enqueue_request"), None);
    assert_eq!(new.get("enqueue_request"), Some(&Value::Null));
    assert!(matches!(delta(&before, &after), RowDelta::Changed(parts)
        if parts.contains(&ChangedPart::QueueColumn("enqueue_request".into()))));
}
