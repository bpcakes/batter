use std::time::Duration;

use uuid::Uuid;

use crate::config::Config;
use crate::data::{
    DashboardData, DefinitionsData, JobDetailData, JobsData, QueueStatusFilter, WorkflowDetailData,
    WorkflowsData,
};
use crate::format::truncate_str;
use crate::scope::Scope;

pub(crate) mod fetch;
mod input;
mod search;

use self::fetch::{FetchOutcome, FetchRequest, FetchStatus, FetchedData};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopScreen {
    Dashboard,
    Queue,
    Workflows,
    Definitions,
}

impl TopScreen {
    pub(crate) const ALL: [Self; 4] = [
        Self::Dashboard,
        Self::Queue,
        Self::Workflows,
        Self::Definitions,
    ];

    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Dashboard => "Dashboard",
            Self::Queue => "Queue",
            Self::Workflows => "Workflows",
            Self::Definitions => "Definitions",
        }
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|tab| *tab == self)
            .expect("every top screen has a tab")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    Dashboard,
    Queue,
    JobDetail { job_id: Uuid },
    Workflows,
    WorkflowDetail { run_id: Uuid },
    Definitions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobDetailPane {
    Summary,
    Events,
    Logs,
    Payload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobDetailViewport {
    pub scroll: usize,
    pub visible_rows: usize,
}

impl Default for JobDetailViewport {
    fn default() -> Self {
        Self {
            scroll: 0,
            visible_rows: 1,
        }
    }
}

impl JobDetailViewport {
    #[must_use]
    pub(crate) fn resized(self, visible_rows: usize, line_count: usize) -> Self {
        let visible_rows = visible_rows.max(1);
        Self {
            scroll: self.scroll.min(crate::format::job_payload_scroll_max(
                line_count,
                visible_rows,
            )),
            visible_rows,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterTarget {
    Job,
    Workflow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActiveInput {
    None,
    Organization { text: String },
    Filter { target: FilterTarget, text: String },
    Search { text: String },
    Command { text: String },
}

impl ActiveInput {
    fn allows_fetch(&self) -> bool {
        !matches!(self, Self::Organization { .. } | Self::Filter { .. })
    }

    fn text_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::None => None,
            Self::Organization { text }
            | Self::Filter { text, .. }
            | Self::Search { text }
            | Self::Command { text } => Some(text),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewState {
    pub list_selection: usize,
    pub job_detail_viewport: JobDetailViewport,
    pub job_detail_pane: JobDetailPane,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            list_selection: 0,
            job_detail_viewport: JobDetailViewport::default(),
            job_detail_pane: JobDetailPane::Summary,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenFrame {
    pub screen: Screen,
    pub state: ViewState,
}

impl ScreenFrame {
    fn new(screen: Screen) -> Self {
        Self {
            screen,
            state: ViewState::default(),
        }
    }
}

pub struct App {
    pub config: Config,
    pub scope: Scope,
    pub current_frame: ScreenFrame,
    pub screen_stack: Vec<ScreenFrame>,
    pub top_view_states: [ViewState; TopScreen::ALL.len()],
    pub payload_raw: bool,
    pub payload_wrap: bool,
    pub queue_filter: QueueStatusFilter,
    pub job_type_filter: Option<String>,
    pub workflow_type_filter: Option<String>,
    pub show_help: bool,
    active_input: ActiveInput,
    pub table_search: Option<String>,
    pub refresh_paused: bool,
    pub dashboard: Option<DashboardData>,
    pub jobs: Option<JobsData>,
    pub job_detail: Option<JobDetailData>,
    pub workflows: Option<WorkflowsData>,
    pub workflow_detail: Option<WorkflowDetailData>,
    pub definitions: Option<DefinitionsData>,
    pub last_error: Option<String>,
    pub notice: Option<String>,
    pub should_quit: bool,
}

impl App {
    pub fn new(config: Config) -> Self {
        let scope = config.org.map(Scope::for_org).unwrap_or_else(Scope::global);
        Self {
            config,
            scope,
            current_frame: ScreenFrame::new(Screen::Dashboard),
            screen_stack: Vec::new(),
            top_view_states: [ViewState::default(); TopScreen::ALL.len()],
            payload_raw: false,
            payload_wrap: false,
            queue_filter: QueueStatusFilter::All,
            job_type_filter: None,
            workflow_type_filter: None,
            show_help: false,
            active_input: ActiveInput::None,
            table_search: None,
            refresh_paused: false,
            dashboard: None,
            jobs: None,
            job_detail: None,
            workflows: None,
            workflow_detail: None,
            definitions: None,
            last_error: None,
            notice: None,
            should_quit: false,
        }
    }

    pub(crate) fn active_input(&self) -> &ActiveInput {
        &self.active_input
    }

    pub(crate) fn allows_fetch(&self) -> bool {
        self.active_input.allows_fetch()
    }

    pub fn top_screen_index(&self) -> usize {
        self.top_screen().index()
    }

    pub fn top_screen(&self) -> TopScreen {
        match &self.current_frame.screen {
            Screen::Dashboard => TopScreen::Dashboard,
            Screen::Queue | Screen::JobDetail { .. } => TopScreen::Queue,
            Screen::Workflows | Screen::WorkflowDetail { .. } => TopScreen::Workflows,
            Screen::Definitions => TopScreen::Definitions,
        }
    }

    pub fn screen_title(&self) -> &'static str {
        match &self.current_frame.screen {
            Screen::JobDetail { .. } => "Job",
            Screen::WorkflowDetail { .. } => "Workflow",
            _ => self.top_screen().title(),
        }
    }

    fn save_current_top_view_state(&mut self) {
        if self.screen_stack.is_empty() && self.is_top_level_screen() {
            let index = self.top_screen_index();
            self.top_view_states[index] = self.current_frame.state;
        }
    }

    fn is_top_level_screen(&self) -> bool {
        matches!(
            self.current_frame.screen,
            Screen::Dashboard | Screen::Queue | Screen::Workflows | Screen::Definitions
        )
    }

    pub(crate) fn status_line(&self, fetch_status: FetchStatus) -> String {
        let rows = self.list_len();
        let selected = if rows == 0 {
            "row 0/0".to_owned()
        } else {
            format!(
                "row {}/{}",
                self.current_frame.state.list_selection.min(rows - 1) + 1,
                rows
            )
        };
        let refresh = self.refresh_status_label(fetch_status);
        let query = fetch_status
            .last_fetch_duration
            .map(format_duration)
            .unwrap_or_else(|| "query --".to_owned());
        let filters = self.filter_status_label();
        let message = self
            .last_error
            .as_ref()
            .or(self.notice.as_ref())
            .map(|e| format!(" | {}", truncate_str(e, 52)))
            .unwrap_or_default();
        format!(
            "{} | {} | {} | {} | {}{}",
            self.screen_title(),
            selected,
            filters,
            refresh,
            query,
            message,
        )
    }

    pub fn key_hint_line(&self) -> &'static str {
        match self.current_frame.screen {
            Screen::Dashboard => {
                "Enter queue filter | / search | t type | c clear | p pause | r refresh | ? help | q quit"
            }
            Screen::Queue => {
                "Enter/l open | f status | / search | t type | c clear | y copy id | g/G top/end | p pause"
            }
            Screen::JobDetail { .. } => {
                "h/Esc back | [/] panes | v wrap | R raw | y copy id | . refresh | p pause"
            }
            Screen::Workflows => {
                "Enter/l open | / search | t type | c clear | y copy id | g/G top/end | p pause"
            }
            Screen::WorkflowDetail { .. } => {
                if self.selected_workflow_step_job_id().is_some() {
                    "Enter/l open job | h/Esc back | / search | y copy id | g/G top/end | p pause"
                } else {
                    "h/Esc back | / search | y copy id | g/G top/end | p pause"
                }
            }
            Screen::Definitions => {
                "/ search | t type | c clear | g/G top/end | p pause | r refresh"
            }
        }
    }

    fn refresh_status_label(&self, fetch_status: FetchStatus) -> String {
        let age = fetch_status
            .last_refresh
            .map(|t| format_duration_short(t.elapsed()))
            .unwrap_or_else(|| "never".to_owned());
        let paused = if self.refresh_paused { " paused" } else { "" };
        let fetch = if fetch_status.fetching {
            " fetching"
        } else {
            ""
        };
        format!("refresh {age}{paused}{fetch}")
    }

    fn filter_status_label(&self) -> String {
        let search = self
            .table_search
            .as_deref()
            .map(|q| format!(" search='{q}'"))
            .unwrap_or_default();
        match self.current_frame.screen {
            Screen::Dashboard => format!("scope {}", self.scope.label()) + &search,
            Screen::Queue | Screen::JobDetail { .. } => format!(
                "scope {} status {} type {}{}",
                self.scope.label(),
                self.queue_filter.label(),
                self.job_type_filter.as_deref().unwrap_or("any"),
                search,
            ),
            Screen::Workflows | Screen::WorkflowDetail { .. } => format!(
                "scope {} workflow {}{}",
                self.scope.label(),
                self.workflow_type_filter.as_deref().unwrap_or("any"),
                search,
            ),
            Screen::Definitions => format!(
                "type {}{}",
                self.job_type_filter.as_deref().unwrap_or("any"),
                search,
            ),
        }
    }

    pub fn navigate_top(&mut self, top: TopScreen) {
        self.save_current_top_view_state();
        self.screen_stack.clear();
        self.current_frame = ScreenFrame {
            screen: Self::screen_from_top(top),
            state: self.top_view_states[top.index()],
        };
        self.clamp_selection();
    }

    fn screen_from_top(top: TopScreen) -> Screen {
        match top {
            TopScreen::Dashboard => Screen::Dashboard,
            TopScreen::Queue => Screen::Queue,
            TopScreen::Workflows => Screen::Workflows,
            TopScreen::Definitions => Screen::Definitions,
        }
    }

    fn invalidate_cache(&mut self) {
        self.dashboard = None;
        self.jobs = None;
        self.job_detail = None;
        self.workflows = None;
        self.workflow_detail = None;
        self.definitions = None;
    }

    fn transition_scope(&mut self, scope: Scope) -> bool {
        self.scope = scope;
        self.invalidate_cache();
        true
    }

    fn transition_queue_status_filter(&mut self, filter: QueueStatusFilter) -> bool {
        self.queue_filter = filter;
        self.jobs = None;
        true
    }

    fn transition_job_type_filter(&mut self, filter: Option<String>) -> bool {
        self.job_type_filter = filter;
        self.jobs = None;
        self.definitions = None;
        true
    }

    fn transition_workflow_type_filter(&mut self, filter: Option<String>) -> bool {
        self.workflow_type_filter = filter;
        self.workflows = None;
        true
    }

    fn transition_table_search(&mut self, query: Option<String>) -> bool {
        self.table_search = query;
        self.current_frame.state.list_selection = 0;
        self.clamp_selection();
        false
    }

    fn push_screen(&mut self, frame: ScreenFrame) {
        let previous = std::mem::replace(&mut self.current_frame, frame);
        self.screen_stack.push(previous);
    }

    pub fn push_job_detail(&mut self, job_id: Uuid) {
        self.push_screen(ScreenFrame::new(Screen::JobDetail { job_id }));
        self.job_detail = None;
    }

    pub fn push_workflow_detail(&mut self, run_id: Uuid) {
        self.push_screen(ScreenFrame {
            screen: Screen::WorkflowDetail { run_id },
            state: ViewState {
                list_selection: 0,
                ..self.current_frame.state
            },
        });
        self.workflow_detail = None;
    }

    pub fn pop_screen(&mut self) {
        if let Some(prev) = self.screen_stack.pop() {
            self.current_frame = prev;
            self.clamp_selection();
        }
    }

    pub fn list_len(&self) -> usize {
        match &self.current_frame.screen {
            Screen::Dashboard => self
                .dashboard
                .as_ref()
                .map_or(0, |data| self.visible_dashboard_metrics(data).count()),
            Screen::Queue => self
                .jobs
                .as_ref()
                .map_or(0, |data| self.visible_jobs(&data.jobs).count()),
            Screen::JobDetail { .. } => match self.current_frame.state.job_detail_pane {
                JobDetailPane::Events => self
                    .job_detail
                    .as_ref()
                    .map_or(0, |data| self.visible_job_events(&data.events).count()),
                JobDetailPane::Logs => self
                    .job_detail
                    .as_ref()
                    .map_or(0, |data| self.visible_job_logs(&data.logs).count()),
                _ => 0,
            },
            Screen::Workflows => self
                .workflows
                .as_ref()
                .map_or(0, |data| self.visible_workflow_runs(&data.runs).count()),
            Screen::WorkflowDetail { .. } => self
                .workflow_detail
                .as_ref()
                .map_or(0, |data| self.visible_workflow_steps(&data.steps).count()),
            Screen::Definitions => self.definitions.as_ref().map_or(0, |data| {
                self.visible_definitions(&data.definitions).count()
            }),
        }
    }

    pub(crate) fn fetch_request(&self) -> FetchRequest {
        FetchRequest {
            screen: self.current_frame.screen.clone(),
            scope: self.scope,
            queue_filter: self.queue_filter,
            job_type_filter: self.job_type_filter.clone(),
            workflow_type_filter: self.workflow_type_filter.clone(),
            limit: self.config.limit,
        }
    }

    pub(crate) fn apply_fetch(&mut self, outcome: FetchOutcome) -> bool {
        let refreshed = match outcome {
            Ok(data) => self.update_cache(data),
            Err(error) => {
                self.last_error = Some(error);
                false
            }
        };
        self.clamp_selection();
        refreshed
    }

    fn update_cache(&mut self, data: FetchedData) -> bool {
        match (&self.current_frame.screen, data) {
            (_, FetchedData::Dashboard(data)) => self.dashboard = Some(*data),
            (_, FetchedData::Jobs(data)) => self.jobs = Some(*data),
            (_, FetchedData::Workflows(data)) => self.workflows = Some(*data),
            (_, FetchedData::Definitions(data)) => self.definitions = Some(*data),
            (Screen::JobDetail { job_id }, FetchedData::JobDetail(data))
                if *job_id == data.job.id =>
            {
                self.job_detail = Some(*data);
            }
            (Screen::WorkflowDetail { run_id }, FetchedData::WorkflowDetail(data))
                if *run_id == data.run.id =>
            {
                self.workflow_detail = Some(*data);
            }
            (_, FetchedData::JobDetail(_) | FetchedData::WorkflowDetail(_)) => return false,
        }
        self.last_error = None;
        true
    }

    pub(super) fn clamp_selection(&mut self) {
        let last = self.list_len().saturating_sub(1);
        let selected = &mut self.current_frame.state.list_selection;
        *selected = (*selected).min(last);
    }
}

impl JobDetailPane {
    fn next(self) -> Self {
        match self {
            Self::Summary => Self::Events,
            Self::Events => Self::Logs,
            Self::Logs => Self::Payload,
            Self::Payload => Self::Summary,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Summary => Self::Payload,
            Self::Events => Self::Summary,
            Self::Logs => Self::Events,
            Self::Payload => Self::Logs,
        }
    }
}

fn format_duration(duration: Duration) -> String {
    format!("query {:.0}ms", duration.as_secs_f64() * 1000.0)
}

fn format_duration_short(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use crossterm::event::KeyCode;
    use runledger_core::jobs::{
        JobEventType, JobStage, JobTypeName, StepKeyName, WorkflowRunStatus,
        WorkflowStepExecutionKind, WorkflowStepStatus, WorkflowTypeName,
    };
    use runledger_postgres::jobs::{JobEventRecord, WorkflowRunDbRecord, WorkflowStepDbRecord};

    use crate::data::DashboardContinuationMetrics;
    use crate::test_support::{job_record_with_payload, key, test_app};

    fn job_metrics(job_type: &str) -> runledger_postgres::jobs::JobMetricsRecord {
        runledger_postgres::jobs::JobMetricsRecord {
            job_type: JobTypeName::new(job_type).expect("valid job type"),
            pending_count: 0,
            leased_count: 0,
            stale_leases: 0,
            succeeded_24h: 0,
            retryable_24h: 0,
            terminal_24h: 0,
            panicked_24h: 0,
            timeout_24h: 0,
            dead_lettered_24h: 0,
            p50_duration_ms_24h: None,
            p95_duration_ms_24h: None,
        }
    }

    fn enqueued_event(id: i64, job_id: Uuid, payload: serde_json::Value) -> JobEventRecord {
        JobEventRecord {
            id,
            job_id,
            run_number: 1,
            attempt: None,
            event_type: JobEventType::Enqueued,
            stage: Some(JobStage::Queued),
            progress_done: None,
            progress_total: None,
            payload,
            occurred_at: Utc::now(),
        }
    }

    fn workflow_detail_with_step(job_id: Option<Uuid>) -> WorkflowDetailData {
        let now = Utc::now();
        let run_id = Uuid::new_v4();
        let is_job = job_id.is_some();
        WorkflowDetailData {
            run: WorkflowRunDbRecord {
                id: run_id,
                workflow_type: WorkflowTypeName::new("workflows.test")
                    .expect("valid workflow type"),
                organization_id: None,
                status: WorkflowRunStatus::Running,
                idempotency_key: None,
                result_step_key: None,
                metadata: serde_json::json!({}),
                started_at: now,
                finished_at: None,
                created_at: now,
                updated_at: now,
            },
            steps: vec![WorkflowStepDbRecord {
                id: Uuid::new_v4(),
                workflow_run_id: run_id,
                step_key: StepKeyName::new("step.test").expect("valid step key"),
                execution_kind: if is_job {
                    WorkflowStepExecutionKind::Job
                } else {
                    WorkflowStepExecutionKind::External
                },
                job_type: is_job.then(|| JobTypeName::new("jobs.test").expect("valid job type")),
                organization_id: None,
                payload: serde_json::json!({}),
                priority: None,
                max_attempts: None,
                timeout_seconds: None,
                stage: is_job.then_some(JobStage::Queued),
                allow_handler_continuation: false,
                execution_resource_key: None,
                status: if is_job {
                    WorkflowStepStatus::Enqueued
                } else {
                    WorkflowStepStatus::WaitingForExternal
                },
                job_id,
                released_at: None,
                started_at: None,
                finished_at: None,
                dependency_count_total: 0,
                dependency_count_pending: 0,
                dependency_count_unsatisfied: 0,
                status_reason: None,
                last_error_code: None,
                last_error_message: None,
                output: None,
                created_at: now,
                updated_at: now,
            }],
            dependencies: Vec::new(),
            steps_total: 1,
            dependencies_total: 0,
        }
    }

    fn queue_data(count: usize) -> JobsData {
        JobsData {
            jobs: (0..count)
                .map(|index| {
                    job_record_with_payload(Uuid::new_v4(), serde_json::json!({ "index": index }))
                })
                .collect(),
        }
    }

    fn cached_app() -> App {
        let mut app = test_app();
        app.current_frame.state.list_selection = 7;
        let job_id = Uuid::new_v4();
        app.dashboard = Some(DashboardData {
            metrics: Vec::new(),
            continuation_metrics: std::collections::BTreeMap::new(),
            failed_workflows: 0,
            external_waits: 0,
        });
        app.jobs = Some(queue_data(0));
        app.job_detail = Some(JobDetailData {
            job: job_record_with_payload(job_id, serde_json::json!({})),
            events: Vec::new(),
            logs: Vec::new(),
            workflow_run_id: None,
        });
        app.workflows = Some(WorkflowsData { runs: Vec::new() });
        app.workflow_detail = Some(workflow_detail_with_step(None));
        app.definitions = Some(DefinitionsData {
            definitions: Vec::new(),
        });
        app
    }

    fn assert_invalidated(app: &App, expected: &[&str]) {
        let caches = [
            ("dashboard", app.dashboard.is_none()),
            ("jobs", app.jobs.is_none()),
            ("job_detail", app.job_detail.is_none()),
            ("workflows", app.workflows.is_none()),
            ("workflow_detail", app.workflow_detail.is_none()),
            ("definitions", app.definitions.is_none()),
        ];
        let missing: Vec<_> = caches
            .into_iter()
            .filter_map(|(name, empty)| empty.then_some(name))
            .collect();
        assert_eq!(missing, expected);
    }

    #[test]
    fn only_a_matching_detail_refresh_clears_the_previous_error() {
        let mut app = test_app();
        let current = workflow_detail_with_step(None);
        let run_id = current.run.id;
        app.push_workflow_detail(run_id);
        assert!(!app.apply_fetch(Err("offline".to_owned())));
        app.current_frame.state.list_selection = 9;

        let stale = workflow_detail_with_step(None);
        assert!(!app.apply_fetch(Ok(FetchedData::WorkflowDetail(Box::new(stale)))));
        assert_eq!(app.last_error.as_deref(), Some("offline"));
        assert_eq!(app.current_frame.state.list_selection, 0);
        assert!(app.workflow_detail.is_none());

        assert!(app.apply_fetch(Ok(FetchedData::WorkflowDetail(Box::new(current)))));
        assert_eq!(app.last_error, None);
        assert_eq!(app.workflow_detail.expect("current run").run.id, run_id);
    }

    #[test]
    fn active_input_representation_keeps_modal_modes_mutually_exclusive() {
        let mut app = test_app();

        assert_eq!(app.active_input(), &ActiveInput::None);

        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(
            app.active_input(),
            &ActiveInput::Organization {
                text: String::new()
            }
        );

        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(
            app.active_input(),
            &ActiveInput::Organization {
                text: ":".to_owned()
            },
            "an active organization input routes character keys to its current buffer"
        );

        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(
            app.active_input(),
            &ActiveInput::Command {
                text: String::new()
            }
        );
    }

    #[test]
    fn only_organization_and_filter_inputs_block_fetches() {
        let mut app = test_app();

        assert!(app.allows_fetch());

        app.handle_key(key(KeyCode::Char('o')));
        assert!(!app.allows_fetch());
        app.handle_key(key(KeyCode::Esc));

        app.handle_key(key(KeyCode::Char('t')));
        assert!(!app.allows_fetch());
        app.handle_key(key(KeyCode::Esc));

        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.allows_fetch());
        app.handle_key(key(KeyCode::Esc));

        app.handle_key(key(KeyCode::Char(':')));
        assert!(app.allows_fetch());
    }

    #[test]
    fn ignored_keys_preserve_every_active_input_variant() {
        let mut app = test_app();
        let cases = [
            (
                ActiveInput::Organization {
                    text: "organization".to_owned(),
                },
                KeyCode::Left,
            ),
            (
                ActiveInput::Filter {
                    target: FilterTarget::Workflow,
                    text: "workflow".to_owned(),
                },
                KeyCode::Tab,
            ),
            (
                ActiveInput::Search {
                    text: "search".to_owned(),
                },
                KeyCode::Down,
            ),
            (
                ActiveInput::Command {
                    text: "command".to_owned(),
                },
                KeyCode::PageUp,
            ),
        ];

        for (active_input, ignored_key) in cases {
            app.active_input = active_input.clone();
            assert!(!app.handle_key(key(ignored_key)));
            assert_eq!(app.active_input(), &active_input);
        }
    }

    #[test]
    fn invalid_organization_input_closes_without_changing_scope_or_cache() {
        let mut app = test_app();
        let original_scope = Scope::for_org(Uuid::new_v4());
        app.scope = original_scope;
        app.jobs = Some(queue_data(0));
        app.active_input = ActiveInput::Organization {
            text: "not-a-uuid".to_owned(),
        };

        assert!(!app.handle_key(key(KeyCode::Enter)));
        assert_eq!(app.scope, original_scope);
        assert_eq!(app.last_error.as_deref(), Some("Invalid organization UUID"));
        assert!(app.jobs.is_some());
        assert_eq!(app.active_input(), &ActiveInput::None);
    }

    #[test]
    fn command_input_preserves_refresh_and_non_refresh_return_semantics() {
        let mut app = test_app();
        app.scope = Scope::for_org(Uuid::new_v4());
        app.active_input = ActiveInput::Command {
            text: "scope global".to_owned(),
        };

        assert!(app.handle_key(key(KeyCode::Enter)));
        assert_eq!(app.scope, Scope::global());
        assert_eq!(app.active_input(), &ActiveInput::None);

        app.active_input = ActiveInput::Command {
            text: "refresh 5s".to_owned(),
        };
        assert!(!app.handle_key(key(KeyCode::Enter)));
        assert_eq!(app.config.refresh_ms, 5_000);
        assert_eq!(app.active_input(), &ActiveInput::None);
    }

    #[test]
    fn scope_transition_invalidates_every_cache_without_moving_selection() {
        let mut app = cached_app();
        let scope = Scope::for_org(Uuid::new_v4());

        assert!(app.transition_scope(scope));

        assert_eq!(app.scope, scope);
        assert_invalidated(
            &app,
            &[
                "dashboard",
                "jobs",
                "job_detail",
                "workflows",
                "workflow_detail",
                "definitions",
            ],
        );
        assert_eq!(app.current_frame.state.list_selection, 7);
    }

    #[test]
    fn queue_status_transition_invalidates_only_jobs_and_preserves_selection() {
        let mut app = cached_app();

        assert!(app.transition_queue_status_filter(QueueStatusFilter::Pending));

        assert_eq!(app.queue_filter, QueueStatusFilter::Pending);
        assert_invalidated(&app, &["jobs"]);
        assert_eq!(app.current_frame.state.list_selection, 7);
    }

    #[test]
    fn job_type_transition_invalidates_jobs_and_definitions_and_preserves_selection() {
        let mut app = cached_app();

        assert!(app.transition_job_type_filter(Some("jobs.filtered".to_owned())));

        assert_eq!(app.job_type_filter.as_deref(), Some("jobs.filtered"));
        assert_invalidated(&app, &["jobs", "definitions"]);
        assert_eq!(app.current_frame.state.list_selection, 7);
    }

    #[test]
    fn workflow_type_transition_invalidates_only_workflows_and_preserves_selection() {
        let mut app = cached_app();

        assert!(app.transition_workflow_type_filter(Some("workflows.filtered".to_owned())));

        assert_eq!(
            app.workflow_type_filter.as_deref(),
            Some("workflows.filtered")
        );
        assert_invalidated(&app, &["workflows"]);
        assert_eq!(app.current_frame.state.list_selection, 7);
    }

    #[test]
    fn table_search_transition_reuses_caches_and_resets_selection_without_refresh() {
        let mut app = cached_app();

        assert!(!app.transition_table_search(Some("needle".to_owned())));

        assert_eq!(app.table_search.as_deref(), Some("needle"));
        assert_invalidated(&app, &[]);
        assert_eq!(app.current_frame.state.list_selection, 0);
    }

    #[test]
    fn dashboard_job_type_activation_invalidates_shared_caches_and_preserves_queue_selection() {
        let target_job_type = "jobs.dashboard.target";
        let mut app = test_app();
        app.dashboard = Some(DashboardData {
            metrics: vec![job_metrics(target_job_type)],
            continuation_metrics: std::collections::BTreeMap::new(),
            failed_workflows: 0,
            external_waits: 0,
        });
        app.jobs = Some(queue_data(3));
        app.definitions = Some(DefinitionsData {
            definitions: Vec::new(),
        });
        app.top_view_states[TopScreen::Queue.index()] = ViewState {
            list_selection: 2,
            ..ViewState::default()
        };

        assert!(app.handle_key(key(KeyCode::Enter)));

        assert_eq!(app.current_frame.screen, Screen::Queue);
        assert_eq!(app.job_type_filter.as_deref(), Some(target_job_type));
        assert_eq!(app.queue_filter, QueueStatusFilter::All);
        assert!(app.jobs.is_none());
        assert!(app.definitions.is_none());
        assert_eq!(app.current_frame.state.list_selection, 2);
    }

    #[test]
    fn clearing_definition_job_type_filter_invalidates_queue_and_definition_caches() {
        let mut app = cached_app();
        app.current_frame.screen = Screen::Definitions;
        app.job_type_filter = Some("jobs.filtered".to_owned());

        assert!(app.handle_key(key(KeyCode::Char('c'))));

        assert!(app.job_type_filter.is_none());
        assert!(app.jobs.is_none());
        assert!(app.definitions.is_none());
        assert_eq!(app.current_frame.state.list_selection, 0);
    }

    #[test]
    fn type_filter_input_selects_the_target_and_invalidates_its_cache() {
        let mut app = cached_app();
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(
            app.active_input(),
            &ActiveInput::Filter {
                target: FilterTarget::Job,
                text: String::new()
            }
        );
        app.handle_key(key(KeyCode::Char('j')));
        assert!(app.handle_key(key(KeyCode::Enter)));
        assert_eq!(app.job_type_filter.as_deref(), Some("j"));
        assert!(app.jobs.is_none());
        assert!(app.definitions.is_none());

        app.current_frame.screen = Screen::Workflows;
        app.handle_key(key(KeyCode::Char('t')));
        assert_eq!(
            app.active_input(),
            &ActiveInput::Filter {
                target: FilterTarget::Workflow,
                text: String::new()
            }
        );
        app.handle_key(key(KeyCode::Char('w')));
        assert!(app.handle_key(key(KeyCode::Enter)));
        assert_eq!(app.workflow_type_filter.as_deref(), Some("w"));
        assert!(app.workflows.is_none());
    }

    #[test]
    fn search_input_edits_without_scheduling_a_fetch_and_resets_selection() {
        let mut app = test_app();
        app.current_frame.screen = Screen::Queue;
        app.jobs = Some(queue_data(0));
        app.table_search = Some("saved".to_owned());
        app.current_frame.state.list_selection = 9;

        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(
            app.active_input(),
            &ActiveInput::Search {
                text: "saved".to_owned()
            }
        );
        app.handle_key(key(KeyCode::Backspace));
        app.handle_key(key(KeyCode::Char('d')));
        assert!(!app.handle_key(key(KeyCode::Enter)));

        assert_eq!(app.table_search.as_deref(), Some("saved"));
        assert_eq!(app.current_frame.state.list_selection, 0);
        assert_eq!(app.active_input(), &ActiveInput::None);
    }

    #[test]
    fn workflow_detail_open_hint_tracks_selected_step_job() {
        let mut app = test_app();
        let external_detail = workflow_detail_with_step(None);
        app.current_frame.screen = Screen::WorkflowDetail {
            run_id: external_detail.run.id,
        };
        app.workflow_detail = Some(external_detail);

        assert!(!app.key_hint_line().contains("open job"));

        let job_detail = workflow_detail_with_step(Some(Uuid::new_v4()));
        app.current_frame.screen = Screen::WorkflowDetail {
            run_id: job_detail.run.id,
        };
        app.workflow_detail = Some(job_detail);

        assert!(app.key_hint_line().contains("Enter/l open job"));
    }

    #[test]
    fn workflow_step_search_keeps_count_selection_and_activation_aligned() {
        const SEARCH_SENTINEL: &str = "target-search-step";

        let hidden_job_id = Uuid::new_v4();
        let target_job_id = Uuid::new_v4();
        let mut detail = workflow_detail_with_step(Some(hidden_job_id));
        detail.steps[0].step_key = StepKeyName::new("hidden.step").expect("valid step key");
        let mut target = detail.steps[0].clone();
        target.id = Uuid::new_v4();
        target.step_key = StepKeyName::new(SEARCH_SENTINEL).expect("valid step key");
        target.job_id = Some(target_job_id);
        detail.steps.push(target);
        detail.steps_total = 2;

        let mut app = test_app();
        app.current_frame.screen = Screen::WorkflowDetail {
            run_id: detail.run.id,
        };
        app.workflow_detail = Some(detail);
        app.table_search = Some(SEARCH_SENTINEL.to_owned());

        assert_eq!(app.list_len(), 1);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.current_frame.screen,
            Screen::JobDetail {
                job_id: target_job_id
            }
        );
    }

    #[test]
    fn payload_only_event_search_keeps_count_and_selection_aligned() {
        const SEARCH_SENTINEL: &str = "payload-only-replay-reason";

        let job_id = Uuid::new_v4();
        let mut app = test_app();
        app.current_frame.screen = Screen::JobDetail { job_id };
        app.current_frame.state.job_detail_pane = JobDetailPane::Events;
        app.table_search = Some(SEARCH_SENTINEL.to_owned());
        app.job_detail = Some(JobDetailData {
            job: job_record_with_payload(job_id, serde_json::json!({})),
            events: vec![
                enqueued_event(10, job_id, serde_json::json!({"job_type": "jobs.test"})),
                enqueued_event(
                    11,
                    job_id,
                    serde_json::json!({
                        "job_type": "jobs.test",
                        "reason": SEARCH_SENTINEL
                    }),
                ),
            ],
            logs: Vec::new(),
            workflow_run_id: None,
        });

        let events = &app.job_detail.as_ref().expect("job detail").events;
        let matching_event_ids = app
            .visible_job_events(events)
            .map(|event| event.id)
            .collect::<Vec<_>>();

        assert_eq!(app.list_len(), matching_event_ids.len());
        assert_eq!(matching_event_ids, vec![11]);
        assert_eq!(
            matching_event_ids[app.current_frame.state.list_selection],
            11
        );
    }

    #[test]
    fn every_rendered_dashboard_field_search_activates_the_matching_job_type() {
        const TARGET_JOB_TYPE: &str = "jobs.continuation_target";
        let mut target = job_metrics(TARGET_JOB_TYPE);
        target.pending_count = 10_101;
        target.leased_count = 20_202;
        target.stale_leases = 30_303;
        target.succeeded_24h = 70_707;
        target.dead_lettered_24h = 80_808;
        target.p50_duration_ms_24h = Some(90_909.4);
        target.p95_duration_ms_24h = Some(100_010.6);
        let mut other = job_metrics("jobs.other");
        other.p50_duration_ms_24h = Some(1.0);
        other.p95_duration_ms_24h = Some(2.0);
        let dashboard = DashboardData {
            metrics: vec![other, target],
            continuation_metrics: std::collections::BTreeMap::from([(
                TARGET_JOB_TYPE.to_owned(),
                DashboardContinuationMetrics {
                    continued_24h: 40_404,
                    active_continued_count: 50_505,
                    max_active_run_number: 60_606,
                },
            )]),
            failed_workflows: 0,
            external_waits: 0,
        };

        let assert_activation = |data: &DashboardData, query: &str, expected: &str| {
            let mut app = test_app();
            app.table_search = Some(query.to_owned());
            app.dashboard = Some(data.clone());
            assert_eq!(app.list_len(), 1, "query {query}");
            assert!(app.handle_key(key(KeyCode::Enter)), "query {query}");
            assert_eq!(app.current_frame.screen, Screen::Queue, "query {query}");
            assert_eq!(
                app.job_type_filter.as_deref(),
                Some(expected),
                "query {query}"
            );
        };
        for query in [
            "continuation_target",
            "10101",
            "20202",
            "30303",
            "40404",
            "50505",
            "60606",
            "70707",
            "80808",
            "90909",
            "100011",
        ] {
            assert_activation(&dashboard, query, TARGET_JOB_TYPE);
        }

        let mut app = test_app();
        app.table_search = Some("90909.4".to_owned());
        app.dashboard = Some(dashboard);
        assert_eq!(app.list_len(), 0, "search uses the rendered rounded value");

        let mut duration_other = job_metrics("jobs.duration_other");
        duration_other.p50_duration_ms_24h = Some(1.0);
        duration_other.p95_duration_ms_24h = Some(2.0);
        let missing_duration = DashboardData {
            metrics: vec![duration_other, job_metrics("jobs.no_duration_target")],
            continuation_metrics: std::collections::BTreeMap::new(),
            failed_workflows: 0,
            external_waits: 0,
        };
        assert_activation(&missing_duration, "—", "jobs.no_duration_target");
    }

    #[test]
    fn payload_scroll_uses_last_visible_height_for_up_and_down() {
        let job_id = Uuid::new_v4();
        let payload = serde_json::json!({
            "lines": (0..30).collect::<Vec<_>>()
        });
        let mut app = test_app();
        app.current_frame.screen = Screen::JobDetail { job_id };
        app.current_frame.state.job_detail_pane = JobDetailPane::Payload;
        app.job_detail = Some(JobDetailData {
            job: job_record_with_payload(job_id, payload),
            events: Vec::new(),
            logs: Vec::new(),
            workflow_run_id: None,
        });

        app.current_frame.state.job_detail_viewport.visible_rows = 8;
        let max_scroll = app.payload_scroll_max();
        assert!(max_scroll > 0);

        for _ in 0..(max_scroll + 10) {
            app.move_selection(1);
        }
        assert_eq!(
            app.current_frame.state.job_detail_viewport.scroll,
            max_scroll
        );

        app.move_selection(-1);
        assert_eq!(
            app.current_frame.state.job_detail_viewport.scroll,
            max_scroll - 1
        );
    }

    #[test]
    fn top_navigation_preserves_selection_for_cached_screens() {
        let mut app = test_app();
        app.current_frame.screen = Screen::Queue;
        app.jobs = Some(queue_data(3));
        let queue_state = ViewState {
            list_selection: 2,
            job_detail_viewport: JobDetailViewport {
                scroll: 7,
                visible_rows: 11,
            },
            job_detail_pane: JobDetailPane::Logs,
        };
        app.current_frame.state = queue_state;

        app.navigate_top(TopScreen::Dashboard);
        assert_eq!(app.current_frame.screen, Screen::Dashboard);

        app.navigate_top(TopScreen::Queue);
        assert_eq!(app.current_frame.screen, Screen::Queue);
        assert_eq!(app.current_frame.state, queue_state);
    }

    #[test]
    fn nested_forward_and_back_navigation_restores_every_frame_state_and_filter() {
        let job_id = Uuid::new_v4();
        let mut workflow_detail = workflow_detail_with_step(Some(job_id));
        let run_id = workflow_detail.run.id;
        let mut second_step = workflow_detail.steps[0].clone();
        second_step.id = Uuid::new_v4();
        second_step.step_key = StepKeyName::new("step.second").expect("valid step key");
        workflow_detail.steps.push(second_step);
        workflow_detail.steps_total = 2;

        let other_run = workflow_detail_with_step(None).run;
        let mut app = test_app();
        app.current_frame.screen = Screen::Workflows;
        app.workflows = Some(WorkflowsData {
            runs: vec![other_run, workflow_detail.run.clone()],
        });
        app.queue_filter = QueueStatusFilter::Pending;
        app.job_type_filter = Some("jobs.filtered".to_owned());
        app.workflow_type_filter = Some("workflows.test".to_owned());
        let workflows_state = ViewState {
            list_selection: 1,
            job_detail_viewport: JobDetailViewport {
                scroll: 3,
                visible_rows: 5,
            },
            job_detail_pane: JobDetailPane::Logs,
        };
        app.current_frame.state = workflows_state;

        app.push_workflow_detail(run_id);
        app.workflow_detail = Some(workflow_detail);
        assert_eq!(
            app.current_frame,
            ScreenFrame {
                screen: Screen::WorkflowDetail { run_id },
                state: ViewState {
                    list_selection: 0,
                    ..workflows_state
                },
            }
        );

        let workflow_detail_state = ViewState {
            list_selection: 1,
            job_detail_viewport: JobDetailViewport {
                scroll: 9,
                visible_rows: 13,
            },
            job_detail_pane: JobDetailPane::Events,
        };
        app.current_frame.state = workflow_detail_state;

        app.push_job_detail(job_id);
        assert_eq!(
            app.current_frame,
            ScreenFrame::new(Screen::JobDetail { job_id })
        );

        app.pop_screen();
        assert_eq!(
            app.current_frame,
            ScreenFrame {
                screen: Screen::WorkflowDetail { run_id },
                state: workflow_detail_state,
            }
        );

        app.pop_screen();
        assert_eq!(
            app.current_frame,
            ScreenFrame {
                screen: Screen::Workflows,
                state: workflows_state,
            }
        );
        assert!(app.screen_stack.is_empty());
        assert_eq!(app.queue_filter, QueueStatusFilter::Pending);
        assert_eq!(app.job_type_filter.as_deref(), Some("jobs.filtered"));
        assert_eq!(app.workflow_type_filter.as_deref(), Some("workflows.test"));
    }
}
