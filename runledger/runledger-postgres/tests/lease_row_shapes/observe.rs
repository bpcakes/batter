//! Byte-level snapshots, row deltas and the library's own read-back.

use runledger_core::jobs::JobStatus;
use runledger_postgres::jobs::get_job_by_id;
use runledger_postgres::{DbPool, Error};
use serde_json::Value;
use sqlx::types::Uuid;

/// Text-only snapshot: no persisted timestamp is decoded through chrono.
#[derive(Clone, Debug, PartialEq)]
pub enum Snapshot {
    Present {
        queue: Value,
        attempts: String,
        events: i64,
    },
    Missing,
}

pub async fn snapshot(pool: &DbPool, id: Uuid) -> Snapshot {
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT
            to_jsonb(jq)::text,
            (SELECT COALESCE(jsonb_agg(to_jsonb(ja) ORDER BY ja.run_number, ja.attempt, ja.id),
                             '[]'::jsonb)::text
             FROM job_attempts ja WHERE ja.job_id = jq.id),
            (SELECT count(*) FROM job_events je WHERE je.job_id = jq.id)
         FROM job_queue jq
         WHERE jq.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .expect("snapshot odd row as text");
    match row {
        Some((queue, attempts, events)) => Snapshot::Present {
            queue: serde_json::from_str(&queue).expect("job_queue snapshot is JSON"),
            attempts,
            events,
        },
        None => Snapshot::Missing,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangedPart {
    QueueColumn(String),
    AttemptRows,
    EventCount { before: i64, after: i64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RowDelta {
    Unchanged,
    Changed(Vec<ChangedPart>),
    Vanished,
}

impl RowDelta {
    /// Whether every change is one of the reaper's deferral writes.
    pub fn only_deferral_columns(&self) -> bool {
        match self {
            Self::Changed(parts) => parts.iter().all(|part| {
                matches!(part, ChangedPart::QueueColumn(column)
                    if column == "next_run_at" || column == "updated_at")
            }),
            Self::Unchanged | Self::Vanished => false,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Unchanged => "unchanged".to_owned(),
            Self::Vanished => "row deleted".to_owned(),
            Self::Changed(parts) => {
                let parts: Vec<String> = parts
                    .iter()
                    .map(|part| match part {
                        ChangedPart::QueueColumn(column) => column.clone(),
                        ChangedPart::AttemptRows => "job_attempts".to_owned(),
                        ChangedPart::EventCount { before, after } => {
                            format!("events {before}->{after}")
                        }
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
        (Snapshot::Missing, _) => panic!("odd row snapshot missing before the call"),
        (Snapshot::Present { .. }, Snapshot::Missing) => RowDelta::Vanished,
        (
            Snapshot::Present {
                queue: queue_before,
                attempts: attempts_before,
                events: events_before,
            },
            Snapshot::Present {
                queue: queue_after,
                attempts: attempts_after,
                events: events_after,
            },
        ) => {
            let mut parts = changed_columns(queue_before, queue_after);
            if attempts_before != attempts_after {
                parts.push(ChangedPart::AttemptRows);
            }
            if events_before != events_after {
                parts.push(ChangedPart::EventCount {
                    before: *events_before,
                    after: *events_after,
                });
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
        status: JobStatus,
        attempt: i32,
        max_attempts: i32,
    },
    Rejected {
        code: String,
        detail: String,
    },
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
            } => format!("decodes({status:?} a={attempt}/{max_attempts})"),
            Self::Rejected { code, detail } => format!("rejected({code} {detail})"),
            Self::Missing => "missing".to_owned(),
            Self::Panicked(message) => format!("read panicked({message})"),
        }
    }
}

pub fn error_detail(error: &Error) -> (String, String) {
    match error {
        Error::QueryError(query) => {
            let detail = match (query.lease_decode_error(), query.sqlstate()) {
                (Some(decode), _) => format!("{decode:?}"),
                (None, Some(sqlstate)) => {
                    let context = query
                        .internal_message()
                        .split_once(": ")
                        .map_or("-", |(context, _)| context);
                    format!(
                        "sqlstate={sqlstate} constraint={} at=\"{context}\"",
                        query.constraint().unwrap_or("-")
                    )
                }
                (None, None) => "-".to_owned(),
            };
            (query.code().to_owned(), detail)
        }
        Error::CommitUnconfirmed(_) => ("CommitUnconfirmed".to_owned(), "-".to_owned()),
        Error::RollbackFailure(_) => ("RollbackFailure".to_owned(), "-".to_owned()),
        Error::ConnectionError(_) => ("ConnectionError".to_owned(), "-".to_owned()),
        Error::ConfigError(_) => ("ConfigError".to_owned(), "-".to_owned()),
        Error::MigrationError(_) => ("MigrationError".to_owned(), "-".to_owned()),
    }
}

pub async fn read_back(pool: &DbPool, id: Uuid) -> ReadBack {
    let pool = pool.clone();
    let joined = tokio::spawn(async move { get_job_by_id(&pool, None, id).await }).await;
    match joined {
        Ok(Ok(Some(record))) => ReadBack::Decodes {
            status: record.status(),
            attempt: record.attempt(),
            max_attempts: record.max_attempts,
        },
        Ok(Ok(None)) => ReadBack::Missing,
        Ok(Err(error)) => {
            let (code, detail) = error_detail(&error);
            ReadBack::Rejected { code, detail }
        }
        Err(join) => ReadBack::Panicked(super::invoke::panic_text(join)),
    }
}
