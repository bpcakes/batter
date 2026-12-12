//! Startup validation of the trigger that numbers every claim of a job row.
//!
//! Without it, a same-worker reclaim repeats its predecessor's generation and a
//! stale identity passes every lifecycle write, so this fails closed.
//!
//! It checks the live trigger's wiring, not its function's body. Migration
//! checksums establish the body that was applied. A later additive migration
//! may extend the body, and comparing it would stop this binary from starting
//! on that schema. Privileged replacement of the body is not detected.

use std::fmt;

use crate::{PgQueryExecutor, RunledgerDatabase};

use super::SchemaCompatibilityError;

const TRIGGER: &str = "trg_job_queue_status_transition";
const FUNCTION: &str = "record_job_queue_status_transition";
const STATUS_COLUMN: &str = "status";
/// `pg_trigger.tgtype` bits: `ROW` (1), `BEFORE` (2) and `UPDATE` (16).
const BEFORE_ROW_UPDATE_TRIGGER_TYPE: i16 = 19;

/// One reason the `job_queue` status-transition trigger cannot be relied on to
/// give every claim its own generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum JobStatusTriggerProblem {
    /// The trigger does not exist on `job_queue`.
    Missing,
    /// It calls another function.
    WrongFunction,
    /// It is disabled, or fires only in replica mode.
    NotEnabledForOriginWrites,
    /// It is not a `BEFORE UPDATE ... FOR EACH ROW` trigger.
    WrongFiringEvents,
    /// It does not fire when `status` is updated.
    StatusUpdateNotCovered,
    /// It passes arguments to its function.
    UnexpectedTriggerArguments,
    /// A `WHEN` condition can stop it from firing.
    UnexpectedWhenCondition,
}

impl fmt::Display for JobStatusTriggerProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "missing from the expected schema table",
            Self::WrongFunction => {
                "does not call the expected schema zero-argument trigger function"
            }
            Self::NotEnabledForOriginWrites => "does not fire for origin/local writes",
            Self::WrongFiringEvents => "is not a BEFORE ROW UPDATE trigger",
            Self::StatusUpdateNotCovered => "does not fire when status is updated",
            Self::UnexpectedTriggerArguments => "passes unexpected trigger arguments",
            Self::UnexpectedWhenCondition => "has an unexpected WHEN condition",
        })
    }
}

/// Formats the problems for [`SchemaCompatibilityError`]'s `Display`.
pub(super) fn write_problems(
    f: &mut fmt::Formatter<'_>,
    problems: &[JobStatusTriggerProblem],
) -> fmt::Result {
    write!(f, "Runledger claim-generation trigger job_queue.{TRIGGER} ")?;
    for (index, problem) in problems.iter().enumerate() {
        if index != 0 {
            f.write_str(", ")?;
        }
        write!(f, "{problem}")?;
    }
    Ok(())
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct TriggerCatalogRow {
    function_schema: String,
    function_name: String,
    function_argument_count: i16,
    returns_trigger: bool,
    enabled_mode: String,
    trigger_type: i16,
    update_column_names: Vec<String>,
    trigger_argument_count: i16,
    has_when_condition: bool,
}

/// Rejects a schema whose claim-generation trigger is missing or miswired.
pub(super) async fn validate(
    conn: &mut impl PgQueryExecutor,
    database: &RunledgerDatabase,
) -> Result<(), SchemaCompatibilityError> {
    let trigger = sqlx::query_as::<_, TriggerCatalogRow>(
        "SELECT
            function_namespace.nspname::text AS function_schema,
            function_row.proname::text AS function_name,
            function_row.pronargs AS function_argument_count,
            function_row.prorettype = 'pg_catalog.trigger'::pg_catalog.regtype AS returns_trigger,
            trigger_row.tgenabled::text AS enabled_mode,
            trigger_row.tgtype AS trigger_type,
            ARRAY(
                SELECT attribute.attname::text
                FROM pg_catalog.unnest(trigger_row.tgattr::smallint[]) AS covered(attnum)
                JOIN pg_catalog.pg_attribute AS attribute
                  ON attribute.attrelid = relation.oid
                 AND attribute.attnum = covered.attnum
                 AND NOT attribute.attisdropped
            ) AS update_column_names,
            trigger_row.tgnargs AS trigger_argument_count,
            trigger_row.tgqual IS NOT NULL AS has_when_condition
         FROM pg_catalog.pg_namespace AS table_namespace
         JOIN pg_catalog.pg_class AS relation
           ON relation.relnamespace = table_namespace.oid
          AND relation.relkind IN ('r', 'p')
          AND relation.relname = 'job_queue'
         JOIN pg_catalog.pg_trigger AS trigger_row
           ON trigger_row.tgrelid = relation.oid
          AND NOT trigger_row.tgisinternal
          AND trigger_row.tgname = $2
         JOIN pg_catalog.pg_proc AS function_row
           ON function_row.oid = trigger_row.tgfoid
         JOIN pg_catalog.pg_namespace AS function_namespace
           ON function_namespace.oid = function_row.pronamespace
         WHERE table_namespace.nspname = $1",
    )
    .bind(database.schema())
    .bind(TRIGGER)
    .fetch_optional(conn.executor())
    .await?;

    let problems = trigger.map_or_else(
        || vec![JobStatusTriggerProblem::Missing],
        |trigger| problems(&trigger, database.schema()),
    );
    if problems.is_empty() {
        return Ok(());
    }
    Err(SchemaCompatibilityError::JobStatusTriggerInvalid { problems })
}

fn problems(trigger: &TriggerCatalogRow, schema: &str) -> Vec<JobStatusTriggerProblem> {
    let covers_status = trigger.update_column_names.is_empty()
        || trigger
            .update_column_names
            .iter()
            .any(|column| column == STATUS_COLUMN);
    [
        (
            trigger.function_schema != schema
                || trigger.function_name != FUNCTION
                || trigger.function_argument_count != 0
                || !trigger.returns_trigger,
            JobStatusTriggerProblem::WrongFunction,
        ),
        (
            !matches!(trigger.enabled_mode.as_str(), "O" | "A"),
            JobStatusTriggerProblem::NotEnabledForOriginWrites,
        ),
        (
            trigger.trigger_type != BEFORE_ROW_UPDATE_TRIGGER_TYPE,
            JobStatusTriggerProblem::WrongFiringEvents,
        ),
        (
            !covers_status,
            JobStatusTriggerProblem::StatusUpdateNotCovered,
        ),
        (
            trigger.trigger_argument_count != 0,
            JobStatusTriggerProblem::UnexpectedTriggerArguments,
        ),
        (
            trigger.has_when_condition,
            JobStatusTriggerProblem::UnexpectedWhenCondition,
        ),
    ]
    .into_iter()
    .filter_map(|(found, problem)| found.then_some(problem))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> TriggerCatalogRow {
        TriggerCatalogRow {
            function_schema: "public".to_owned(),
            function_name: FUNCTION.to_owned(),
            function_argument_count: 0,
            returns_trigger: true,
            enabled_mode: "O".to_owned(),
            trigger_type: BEFORE_ROW_UPDATE_TRIGGER_TYPE,
            update_column_names: vec![STATUS_COLUMN.to_owned()],
            trigger_argument_count: 0,
            has_when_condition: false,
        }
    }

    #[test]
    fn each_unsafe_property_has_its_own_problem() {
        type Change = fn(&mut TriggerCatalogRow);
        let cases: [(Change, JobStatusTriggerProblem); 9] = [
            (
                |row| row.function_schema = "shadow".to_owned(),
                JobStatusTriggerProblem::WrongFunction,
            ),
            (
                |row| row.function_name = "other".to_owned(),
                JobStatusTriggerProblem::WrongFunction,
            ),
            (
                |row| row.enabled_mode = "D".to_owned(),
                JobStatusTriggerProblem::NotEnabledForOriginWrites,
            ),
            (
                |row| row.enabled_mode = "R".to_owned(),
                JobStatusTriggerProblem::NotEnabledForOriginWrites,
            ),
            // AFTER cannot change the stored row.
            (
                |row| row.trigger_type = 17,
                JobStatusTriggerProblem::WrongFiringEvents,
            ),
            // Statement-level has no OLD or NEW row.
            (
                |row| row.trigger_type = 18,
                JobStatusTriggerProblem::WrongFiringEvents,
            ),
            (
                |row| row.update_column_names = vec!["stage".to_owned()],
                JobStatusTriggerProblem::StatusUpdateNotCovered,
            ),
            (
                |row| row.trigger_argument_count = 1,
                JobStatusTriggerProblem::UnexpectedTriggerArguments,
            ),
            (
                |row| row.has_when_condition = true,
                JobStatusTriggerProblem::UnexpectedWhenCondition,
            ),
        ];
        for (change, expected) in cases {
            let mut row = valid();
            change(&mut row);
            assert_eq!(problems(&row, "public"), vec![expected]);
        }
    }

    #[test]
    fn wider_column_coverage_and_always_enabled_mode_are_accepted() {
        assert!(problems(&valid(), "public").is_empty());

        let mut every_update = valid();
        every_update.update_column_names.clear();
        assert!(problems(&every_update, "public").is_empty());

        let mut wider = valid();
        wider.update_column_names.push("stage".to_owned());
        wider.enabled_mode = "A".to_owned();
        assert!(problems(&wider, "public").is_empty());
    }
}
