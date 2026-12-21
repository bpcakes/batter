use runledger_postgres::jobs::{
    JobDefinitionRecord, JobEventRecord, JobLogRecord, JobMetricsRecord, JobQueueRecord,
    WorkflowRunDbRecord, WorkflowStepDbRecord,
};

use crate::data::DashboardData;
use crate::format::{job_status_label, workflow_run_status_label, workflow_step_status_label};

use super::App;

struct TableSearch(String);

impl TableSearch {
    fn matches(&self, field: &str) -> bool {
        field.to_ascii_lowercase().contains(&self.0)
    }
}

impl App {
    fn matching_rows<'a, T>(
        &'a self,
        rows: &'a [T],
        matches: impl Fn(&T, &TableSearch) -> bool + 'a,
    ) -> impl Iterator<Item = &'a T> + 'a {
        let search = self
            .table_search
            .as_deref()
            .filter(|query| !query.is_empty())
            .map(|query| TableSearch(query.to_ascii_lowercase()));
        rows.iter()
            .filter(move |row| search.as_ref().is_none_or(|query| matches(row, query)))
    }

    pub(crate) fn visible_dashboard_metrics<'a>(
        &'a self,
        data: &'a DashboardData,
    ) -> impl Iterator<Item = &'a JobMetricsRecord> + 'a {
        self.matching_rows(&data.metrics, |metric, query| {
            data.row_for(metric)
                .into_fields()
                .iter()
                .any(|field| query.matches(field))
        })
    }

    pub(crate) fn visible_jobs<'a>(
        &'a self,
        jobs: &'a [JobQueueRecord],
    ) -> impl Iterator<Item = &'a JobQueueRecord> + 'a {
        self.matching_rows(jobs, |job, query| {
            query.matches(&job.id.to_string())
                || query.matches(job.job_type.as_str())
                || query.matches(job_status_label(job.status))
                || query.matches(job.stage.as_db_value())
                || job.worker_id.as_deref().is_some_and(|id| query.matches(id))
        })
    }

    pub(crate) fn visible_job_events<'a>(
        &'a self,
        events: &'a [JobEventRecord],
    ) -> impl Iterator<Item = &'a JobEventRecord> + 'a {
        self.matching_rows(events, |event, query| {
            query.matches(&event.id.to_string())
                || query.matches(event.event_type.as_db_value())
                || event
                    .stage
                    .is_some_and(|stage| query.matches(stage.as_db_value()))
                || query.matches(&event.payload.to_string())
        })
    }

    pub(crate) fn visible_job_logs<'a>(
        &'a self,
        logs: &'a [JobLogRecord],
    ) -> impl Iterator<Item = &'a JobLogRecord> + 'a {
        self.matching_rows(logs, |log, query| {
            query.matches(&log.id.to_string())
                || query.matches(&log.level)
                || query.matches(&log.message)
        })
    }

    pub(crate) fn visible_payload_lines<'a>(
        &'a self,
        lines: &'a [String],
    ) -> impl Iterator<Item = &'a String> + 'a {
        self.matching_rows(lines, |line, query| query.matches(line))
    }

    pub(crate) fn visible_workflow_runs<'a>(
        &'a self,
        runs: &'a [WorkflowRunDbRecord],
    ) -> impl Iterator<Item = &'a WorkflowRunDbRecord> + 'a {
        self.matching_rows(runs, |run, query| {
            query.matches(&run.id.to_string())
                || query.matches(run.workflow_type.as_str())
                || query.matches(workflow_run_status_label(run.status))
        })
    }

    pub(crate) fn visible_workflow_steps<'a>(
        &'a self,
        steps: &'a [WorkflowStepDbRecord],
    ) -> impl Iterator<Item = &'a WorkflowStepDbRecord> + 'a {
        self.matching_rows(steps, |step, query| {
            query.matches(step.step_key.as_str())
                || query.matches(workflow_step_status_label(step.status))
                || step
                    .job_type
                    .as_ref()
                    .is_some_and(|name| query.matches(name.as_str()))
                || step.job_id.is_some_and(|id| query.matches(&id.to_string()))
        })
    }

    pub(crate) fn visible_definitions<'a>(
        &'a self,
        definitions: &'a [JobDefinitionRecord],
    ) -> impl Iterator<Item = &'a JobDefinitionRecord> + 'a {
        self.matching_rows(definitions, |definition, query| {
            query.matches(definition.job_type.as_str())
                || query.matches(&definition.version.to_string())
                || query.matches(if definition.is_enabled {
                    "enabled"
                } else {
                    "disabled"
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use crate::test_support::test_app;

    #[test]
    fn table_search_does_not_build_fields_without_a_query() {
        let mut app = test_app();
        for (search, expected) in [(None, 0), (Some(""), 0), (Some("NEEDLE"), 1)] {
            app.table_search = search.map(str::to_owned);
            let build_count = Cell::new(0);
            let rows = app.matching_rows(&["needle"], |row, query| {
                build_count.set(build_count.get() + 1);
                query.matches(row)
            });
            assert_eq!(rows.count(), 1);
            assert_eq!(build_count.get(), expected);
        }
    }

    #[test]
    fn payload_and_table_search_fold_only_ascii_case() {
        let mut app = test_app();
        app.table_search = Some("cAfé".to_owned());
        let lines = ["CAFÉ", "café", "Café 2"].map(str::to_owned);
        let visible: Vec<_> = app.visible_payload_lines(&lines).collect();
        assert_eq!(visible, [&lines[1], &lines[2]]);
    }
}
