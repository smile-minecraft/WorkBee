//! Interactive `workbee status`: a live tree of broker → caller → work → bee.
//!
//! The view polls the running broker once a second over its socket. It never starts a daemon, so
//! opening it cannot change the swarm; the only write it offers is cancelling a selected bee after
//! an explicit `y` confirmation.
//!
//! Keys: `↑`/`↓` (`k`/`j`) move, `a` shows or hides finished bees, `c` cancels the selected bee,
//! `m` writes the Mermaid HTML page and opens it, `r` refreshes, `q` or `Esc` quits.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use workbee_broker::protocol::{CancelSessionParams, SessionState, SessionStatus};
use workbee_broker::{BrokerClient, BrokerError};
use workbee_core::StopReason;

use crate::context::RuntimeContext;
use crate::ops::{clip, connect_existing, profile_name};
use crate::status::{
    Snapshot, bee_line, human_duration, human_tokens, session_tokens, state_label,
};

const REFRESH: Duration = Duration::from_secs(1);

/// One selectable line of the tree.
#[derive(Debug, Clone)]
enum Row {
    Broker,
    Caller {
        index: usize,
        last: bool,
    },
    Work {
        caller: usize,
        index: usize,
        last_caller: bool,
        last: bool,
    },
    Bee {
        session: Box<SessionStatus>,
        last_caller: bool,
        last_work: bool,
        last: bool,
    },
}

/// Broker connection and refresh plumbing around the drawable [`View`].
struct App {
    context: RuntimeContext,
    fingerprint: String,
    runtime: tokio::runtime::Runtime,
    client: Option<BrokerClient>,
    view: View,
}

/// Everything one frame shows; drawing reads nothing else, so it can be rendered in tests.
struct View {
    snapshot: Snapshot,
    rows: Vec<Row>,
    list: ListState,
    include_finished: bool,
    confirm_cancel: Option<String>,
    message: Option<(String, Instant)>,
    error: Option<String>,
}

impl View {
    fn new(snapshot: Snapshot, include_finished: bool) -> Self {
        let rows = build_rows(&snapshot);
        let mut list = ListState::default();
        list.select(Some(0));
        Self {
            snapshot,
            rows,
            list,
            include_finished,
            confirm_cancel: None,
            message: None,
            error: None,
        }
    }
}

/// Runs the TUI until the operator quits.
pub fn run(context: RuntimeContext, include_finished: bool) -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let fingerprint = context.fingerprint();
    let empty = Snapshot {
        broker: None,
        sessions: Vec::new(),
        taken_at: chrono::Utc::now(),
        config_matches: None,
    };
    let mut app = App {
        fingerprint,
        context,
        runtime,
        client: None,
        view: View::new(empty, include_finished),
    };
    app.refresh();
    let terminal = ratatui::init();
    let result = app.event_loop(terminal);
    ratatui::restore();
    result
}

impl App {
    fn event_loop(&mut self, mut terminal: DefaultTerminal) -> std::io::Result<()> {
        let mut last_refresh = Instant::now();
        loop {
            terminal.draw(|frame| self.view.draw(frame))?;
            let wait = REFRESH.saturating_sub(last_refresh.elapsed());
            if event::poll(wait.min(Duration::from_millis(250)))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                if self.handle_key(key.code, key.modifiers) {
                    return Ok(());
                }
                continue;
            }
            if last_refresh.elapsed() >= REFRESH {
                self.refresh();
                last_refresh = Instant::now();
            }
        }
    }

    /// Returns `true` when the operator asked to quit.
    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        if let Some(session_id) = self.view.confirm_cancel.take() {
            if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                self.cancel(session_id);
            } else {
                self.flash("cancel aborted");
            }
            return false;
        }
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return true,
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => return true,
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Home | KeyCode::Char('g') => self.view.list.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') => {
                self.view
                    .list
                    .select(Some(self.view.rows.len().saturating_sub(1)));
            }
            KeyCode::Char('a') => {
                self.view.include_finished = !self.view.include_finished;
                self.refresh();
            }
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('c') => match self.selected_bee() {
                Some(bee) if !bee.state.is_finished() => {
                    self.view.confirm_cancel = Some(bee.session_id.clone());
                }
                Some(_) => self.flash("that bee already finished"),
                None => self.flash("select a bee to cancel"),
            },
            KeyCode::Char('m') => self.export_html(),
            _ => {}
        }
        false
    }

    fn flash(&mut self, message: impl Into<String>) {
        self.view.message = Some((message.into(), Instant::now()));
    }

    fn move_selection(&mut self, delta: isize) {
        if self.view.rows.is_empty() {
            return;
        }
        let current = self.view.list.selected().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.view.rows.len() as isize - 1);
        self.view.list.select(Some(next as usize));
    }

    fn selected_bee(&self) -> Option<&SessionStatus> {
        match self.view.rows.get(self.view.list.selected()?)? {
            Row::Bee { session, .. } => Some(session),
            _ => None,
        }
    }

    fn refresh(&mut self) {
        let selected_id = self.selected_bee().map(|bee| bee.session_id.clone());
        let result: Result<Snapshot, BrokerError> = self.runtime.block_on(async {
            if self.client.is_none() {
                self.client = connect_existing(&self.context).await?;
            }
            let read = Snapshot::read(
                self.client.as_mut(),
                self.view.include_finished,
                &self.fingerprint,
            )
            .await;
            if read.is_err() {
                // The daemon went away (idle exit or restart); reconnect on the next tick.
                self.client = None;
            }
            read
        });
        match result {
            Ok(snapshot) => {
                self.view.snapshot = snapshot;
                self.view.error = None;
            }
            Err(err) => {
                self.view.snapshot.broker = None;
                self.view.snapshot.sessions.clear();
                self.view.error = Some(err.to_string());
            }
        }
        self.view.rows = build_rows(&self.view.snapshot);
        // Keep the cursor on the same bee across refreshes.
        let index = selected_id
            .and_then(|id| {
                self.view.rows.iter().position(
                    |row| matches!(row, Row::Bee { session, .. } if session.session_id == id),
                )
            })
            .or(self.view.list.selected())
            .unwrap_or(0)
            .min(self.view.rows.len().saturating_sub(1));
        self.view.list.select(Some(index));
    }

    fn cancel(&mut self, session_id: String) {
        let Some(client) = self.client.as_mut() else {
            self.flash("broker not running");
            return;
        };
        let result = self
            .runtime
            .block_on(client.cancel_session(CancelSessionParams {
                session_ids: vec![session_id.clone()],
                cleanup_worktrees: false,
            }));
        match result {
            Ok(_) => self.flash(format!("cancel requested for {session_id}")),
            Err(err) => self.flash(format!("cancel failed: {err}")),
        }
        self.refresh();
    }

    fn export_html(&mut self) {
        let path = self.context.layout().data_dir().join("status.html");
        match crate::status::write_html(&path, &self.view.snapshot) {
            Ok(()) => match crate::status::open_in_browser(&path) {
                Ok(()) => self.flash(format!("opened {}", path.display())),
                Err(_) => self.flash(format!("wrote {}", path.display())),
            },
            Err(err) => self.flash(format!("could not write {}: {err}", path.display())),
        }
    }
}

impl View {
    fn draw(&mut self, frame: &mut Frame) {
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        self.draw_header(frame, header);

        let direction = if body.width >= 110 {
            Direction::Horizontal
        } else {
            Direction::Vertical
        };
        let constraints = if direction == Direction::Horizontal {
            [Constraint::Percentage(58), Constraint::Percentage(42)]
        } else {
            [Constraint::Percentage(60), Constraint::Percentage(40)]
        };
        let [tree, details] = Layout::default()
            .direction(direction)
            .constraints(constraints)
            .areas(body);
        self.draw_tree(frame, tree);
        self.draw_details(frame, details);
        self.draw_footer(frame, footer);
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let mut lines = Vec::new();
        match &self.snapshot.broker {
            Some(info) => {
                let model = info
                    .llm
                    .as_ref()
                    .map(|llm| {
                        llm.endpoints
                            .iter()
                            .map(|e| format!("{}={}", profile_name(e.profile), e.model))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_else(|| "no [llm] endpoint".to_string());
                lines.push(Line::from(vec![
                    Span::styled("● broker ", Style::new().fg(Color::Green).bold()),
                    Span::raw(format!(
                        "pid {} · v{} · {} active / {} retained · {}",
                        info.pid, info.version, info.active_sessions, info.retained_sessions, model
                    )),
                ]));
                let budget = info
                    .daily_tokens
                    .budget
                    .map(|budget| format!(" of {}", human_tokens(budget)))
                    .unwrap_or_default();
                let mut second = vec![Span::raw(format!(
                    "io {}/{} · exec {}/{} · ram free {:.0}%{} · tokens today {}{}",
                    info.queue.io.in_use,
                    info.queue.io.limit,
                    info.queue.exec.in_use,
                    info.queue.exec.limit,
                    info.ram_free_ratio * 100.0,
                    if info.ram_throttled {
                        " (throttled)"
                    } else {
                        ""
                    },
                    human_tokens(info.daily_tokens.used),
                    budget
                ))];
                if self.snapshot.config_matches == Some(false) {
                    second.push(Span::styled(
                        "  config differs: run `workbee broker restart`",
                        Style::new().fg(Color::Yellow),
                    ));
                }
                lines.push(Line::from(second));
            }
            None => {
                lines.push(Line::from(Span::styled(
                    "○ broker not running",
                    Style::new().fg(Color::DarkGray).bold(),
                )));
                lines.push(Line::from(self.error.clone().unwrap_or_else(|| {
                    "clients start it on demand; waiting…".to_string()
                })));
            }
        }
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::new()
                    .borders(Borders::BOTTOM)
                    .title(" WorkBee swarm "),
            ),
            area,
        );
    }

    fn draw_tree(&mut self, frame: &mut Frame, area: Rect) {
        let tree = self.snapshot.tree();
        let items: Vec<ListItem> = self
            .rows
            .iter()
            .map(|row| ListItem::new(row_line(row, &tree)))
            .collect();
        let title = if self.include_finished {
            " callers · work · bees (all) "
        } else {
            " callers · work · bees (active) "
        };
        let list = List::new(items)
            .block(Block::bordered().title(title))
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
            .highlight_symbol("› ");
        frame.render_stateful_widget(list, area, &mut self.list);
    }

    fn draw_details(&self, frame: &mut Frame, area: Rect) {
        let tree = self.snapshot.tree();
        let lines: Vec<Line> = match self.list.selected().and_then(|i| self.rows.get(i)) {
            Some(Row::Bee { session, .. }) => bee_details(session),
            Some(Row::Caller { index, .. }) => {
                let caller = &tree[*index];
                let mut lines = vec![
                    Line::from(Span::styled(caller.title(), Style::new().bold())),
                    Line::from(caller.subtitle()),
                    Line::from(format!("{} active bee(s)", caller.active())),
                ];
                for work in &caller.works {
                    lines.push(Line::from(format!(
                        "  {} — {} bee(s)",
                        work.title(),
                        work.sessions.len()
                    )));
                }
                lines
            }
            Some(Row::Work { caller, index, .. }) => {
                let work = &tree[*caller].works[*index];
                let mut lines = vec![
                    Line::from(Span::styled(work.title(), Style::new().bold())),
                    Line::from(format!("for {}", tree[*caller].title())),
                ];
                for session in &work.sessions {
                    lines.push(Line::from(format!("  {}", bee_line(session))));
                }
                lines
            }
            _ => vec![
                Line::from("Select a caller, work item or bee."),
                Line::from(""),
                Line::from("Callers are the orchestrators that summoned bees: the client name"),
                Line::from("from the ACP/MCP handshake, the workbee pid, and the process that"),
                Line::from("launched it. Work items come from workId/projectId on each spawn."),
            ],
        };
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(Block::bordered().title(" details ")),
            area,
        );
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let text = if let Some(id) = &self.confirm_cancel {
            Line::from(Span::styled(
                format!("cancel {id}? press y to confirm, any other key to keep it"),
                Style::new().fg(Color::Yellow).bold(),
            ))
        } else if let Some((message, at)) = &self.message
            && at.elapsed() < Duration::from_secs(4)
        {
            Line::from(message.clone())
        } else {
            Line::from(Span::styled(
                "↑↓ move · a all/active · c cancel bee · m mermaid page · r refresh · q quit",
                Style::new().fg(Color::DarkGray),
            ))
        };
        frame.render_widget(Paragraph::new(text), area);
    }
}

fn build_rows(snapshot: &Snapshot) -> Vec<Row> {
    let mut rows = vec![Row::Broker];
    let tree = snapshot.tree();
    for (ci, caller) in tree.iter().enumerate() {
        let last_caller = ci + 1 == tree.len();
        rows.push(Row::Caller {
            index: ci,
            last: last_caller,
        });
        for (wi, work) in caller.works.iter().enumerate() {
            let last_work = wi + 1 == caller.works.len();
            rows.push(Row::Work {
                caller: ci,
                index: wi,
                last_caller,
                last: last_work,
            });
            for (si, session) in work.sessions.iter().enumerate() {
                rows.push(Row::Bee {
                    session: Box::new(session.clone()),
                    last_caller,
                    last_work,
                    last: si + 1 == work.sessions.len(),
                });
            }
        }
    }
    rows
}

fn state_color(session: &SessionStatus) -> Color {
    match session.state {
        SessionState::Queued => Color::DarkGray,
        SessionState::Running => Color::Green,
        SessionState::Finished if session.stop_reason == Some(StopReason::Completed) => Color::Cyan,
        SessionState::Finished => Color::Red,
    }
}

fn row_line(row: &Row, tree: &[crate::status::CallerGroup]) -> Line<'static> {
    let branch = |last: bool| if last { "└─ " } else { "├─ " };
    let pad = |last: bool| if last { "   " } else { "│  " };
    match row {
        Row::Broker => Line::from(Span::styled("WorkBee broker", Style::new().bold())),
        Row::Caller { index, last } => {
            let caller = &tree[*index];
            Line::from(vec![
                Span::raw(branch(*last).to_string()),
                Span::styled(caller.title(), Style::new().fg(Color::Yellow).bold()),
                Span::styled(
                    format!("  {} active", caller.active()),
                    Style::new().fg(Color::DarkGray),
                ),
            ])
        }
        Row::Work {
            caller,
            index,
            last_caller,
            last,
        } => Line::from(vec![
            Span::raw(format!("{}{}", pad(*last_caller), branch(*last))),
            Span::styled(
                tree[*caller].works[*index].title(),
                Style::new().fg(Color::Magenta),
            ),
        ]),
        Row::Bee {
            session,
            last_caller,
            last_work,
            last,
        } => {
            let prompt = session
                .prompt_preview
                .as_deref()
                .map(|prompt| format!("  {}", clip(prompt, 48)))
                .unwrap_or_default();
            Line::from(vec![
                Span::raw(format!(
                    "{}{}{}",
                    pad(*last_caller),
                    pad(*last_work),
                    branch(*last)
                )),
                Span::styled("● ", Style::new().fg(state_color(session))),
                Span::raw(format!(
                    "{} {} {}/{}",
                    profile_name(session.profile),
                    state_label(session),
                    session.steps,
                    session.max_steps
                )),
                Span::styled(prompt, Style::new().fg(Color::DarkGray)),
            ])
        }
    }
}

fn bee_details(session: &SessionStatus) -> Vec<Line<'static>> {
    let field = |name: &str, value: String| {
        Line::from(vec![
            Span::styled(format!("{name:<10}"), Style::new().fg(Color::DarkGray)),
            Span::raw(value),
        ])
    };
    let mut lines = vec![
        Line::from(Span::styled(
            session.session_id.clone(),
            Style::new().bold().fg(state_color(session)),
        )),
        field("state", state_label(session)),
        field("profile", profile_name(session.profile).to_string()),
        field("steps", format!("{}/{}", session.steps, session.max_steps)),
        field(
            "elapsed",
            format!(
                "{} (queued {})",
                human_duration(session.elapsed_ms),
                human_duration(session.queue_wait_ms)
            ),
        ),
    ];
    if let Some(caller) = &session.caller {
        lines.push(field("caller", caller.display_name()));
    }
    if let Some(work) = &session.work_id {
        lines.push(field("work", work.clone()));
    }
    if let Some(project) = &session.project_id {
        lines.push(field("project", project.clone()));
    }
    if let Some(model) = &session.model {
        lines.push(field("model", model.clone()));
    }
    if let Some(tokens) = session_tokens(session) {
        lines.push(field("tokens", human_tokens(tokens)));
    }
    if let Some(repo) = &session.repo_root {
        lines.push(field("repo", repo.display().to_string()));
    }
    if let Some(path) = &session.worktree_path {
        lines.push(field("worktree", path.display().to_string()));
    }
    if let Some(branch) = &session.branch_name {
        lines.push(field("branch", branch.clone()));
    }
    if !session.tags.is_empty() {
        let tags = session
            .tags
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(field("tags", tags));
    }
    if let Some(prompt) = &session.prompt_preview {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "task",
            Style::new().fg(Color::DarkGray),
        )));
        lines.push(Line::from(prompt.clone()));
    }
    if let Some(summary) = &session.summary {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "result",
            Style::new().fg(Color::DarkGray),
        )));
        for line in summary.lines().take(20) {
            lines.push(Line::from(line.to_string()));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn frame_text(view: &mut View, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal.draw(|frame| view.draw(frame)).expect("draw");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_frame_shows_callers_work_items_bees_and_the_selected_bee() {
        let mut view = View::new(crate::status::fixtures::snapshot(), false);
        // Rows: broker, unknown caller, its work, its bee, claude-code, W-1, bee (running), ...
        let bee_row = view
            .rows
            .iter()
            .position(|row| {
                matches!(row, Row::Bee { session, .. } if session.session_id.ends_with("AAAAAAAA"))
            })
            .expect("claude bee row");
        view.list.select(Some(bee_row));
        let text = frame_text(&mut view, 140, 30);
        if std::env::var_os("WORKBEE_PRINT_FRAME").is_some() {
            println!("{text}");
        }
        assert!(text.contains("broker not running"), "{text}");
        assert!(text.contains("├─ claude-code"), "{text}");
        assert!(text.contains("└─ t3code"), "{text}");
        assert!(text.contains("work W-1"), "{text}");
        assert!(text.contains("editor running 3/16"), "{text}");
        assert!(
            text.contains("sess_01AAAAAAAAAAAAAAAAAAAAAAAA"),
            "details pane: {text}"
        );
        assert!(text.contains("caller    claude-code"), "{text}");
        assert!(text.contains("q quit"), "{text}");

        view.confirm_cancel = Some("sess_01AAAAAAAAAAAAAAAAAAAAAAAA".to_string());
        let text = frame_text(&mut view, 140, 30);
        assert!(text.contains("press y to confirm"), "{text}");
    }

    #[test]
    fn a_narrow_terminal_stacks_the_details_under_the_tree() {
        let mut view = View::new(crate::status::fixtures::snapshot(), true);
        let text = frame_text(&mut view, 80, 40);
        let tree = text
            .find("callers · work · bees (all)")
            .expect("tree title");
        let details = text.find(" details ").expect("details title");
        assert!(details > tree);
        assert!(!text.lines().any(|line| line.chars().count() > 80));
    }
}
