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
mod tests;
