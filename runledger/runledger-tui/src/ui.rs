mod dashboard;
mod definitions;
mod help;
mod job_detail;
mod jobs;
pub mod render;
mod workflows;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Block, Clear, Paragraph};

use crate::app::fetch::FetchStatus;
use crate::app::{ActiveInput, App, FilterTarget};

pub fn draw(f: &mut Frame, app: &mut App, fetch_status: FetchStatus) {
    let area = render::draw_tabs_and_status(f, app, fetch_status);
    if app.show_help {
        help::draw(f);
        return;
    }

    let (title, width, body) = match app.active_input() {
        ActiveInput::None => {
            if render::draw_cached_screen(f, area, app).is_none() {
                render::draw_loading(f, area, &app.last_error);
            }
            return;
        }
        ActiveInput::Organization { text } => (
            " Organization scope ",
            60,
            format!("Organization UUID (empty = global). Enter confirm, Esc cancel.\n\n> {text}"),
        ),
        ActiveInput::Filter { target, text } => {
            let field = match target {
                FilterTarget::Job => "job_type",
                FilterTarget::Workflow => "workflow_type",
            };
            (
                " Filter ",
                60,
                format!("{field} substring (empty = any)\n\n> {text}"),
            )
        }
        ActiveInput::Search { text } => (
            " Search ",
            60,
            format!("Search current table (empty = clear)\n\n/ {text}"),
        ),
        ActiveInput::Command { text } => (
            " Command ",
            70,
            format!(
                "Commands: filter status dlq | scope global | refresh 5s | copy id\n\n: {text}"
            ),
        ),
    };
    let popup = centered_popup(f.area(), width, 20);
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(body).block(Block::bordered().title(title)),
        popup,
    );
}

fn centered_popup(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    fn centered(percent: u16) -> [Constraint; 3] {
        let side = Constraint::Percentage((100 - percent) / 2);
        [side, Constraint::Percentage(percent), side]
    }

    let middle = Layout::vertical(centered(percent_y)).split(area)[1];
    Layout::horizontal(centered(percent_x)).split(middle)[1]
}
