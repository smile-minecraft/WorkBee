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
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use workbee_broker::protocol::{CancelSessionParams, SessionStatus};
use workbee_broker::{BrokerClient, BrokerError};
use workbee_core::StepLimit;

use crate::context::RuntimeContext;
use crate::ops::{connect_existing, profile_name};
use crate::status::{
    CallerGroup, Snapshot, bee_line, human_duration, human_tokens, session_tokens, state_label,
    steps_progress,
};

mod diagram;
mod logo;

use diagram::{Census, Node, state_color};

const REFRESH: Duration = Duration::from_secs(1);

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
    /// `snapshot` grouped by caller and work item, rebuilt on every refresh.
    tree: Vec<CallerGroup>,
    /// Selectable nodes in depth-first order.
    nodes: Vec<Node>,
    selected: Option<usize>,
    /// First diagram line shown; follows the selection.
    scroll: usize,
    include_finished: bool,
    confirm_cancel: Option<CancelTarget>,
    message: Option<(String, Instant)>,
    error: Option<String>,
}

/// What a pending `y` confirmation will cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CancelTarget {
    Session(String),
    Batch(String),
}

impl CancelTarget {
    fn label(&self) -> String {
        match self {
            Self::Session(id) => id.clone(),
            Self::Batch(id) => format!("batch {id}"),
        }
    }
}

impl View {
    fn new(snapshot: Snapshot, include_finished: bool) -> Self {
        let mut view = Self {
            snapshot,
            tree: Vec::new(),
            nodes: Vec::new(),
            selected: None,
            scroll: 0,
            include_finished,
            confirm_cancel: None,
            message: None,
            error: None,
        };
        view.regroup(None);
        view
    }

    /// Rebuilds the tree from `snapshot`, keeping `keep` (a bee's session id) selected when it is
    /// still listed, otherwise the same position.
    fn regroup(&mut self, keep: Option<&str>) {
        self.tree = self.snapshot.tree();
        self.nodes = diagram::nodes(&self.tree);
        let by_id = keep.and_then(|id| {
            self.nodes
                .iter()
                .position(|node| self.bee(*node).is_some_and(|bee| bee.session_id == id))
        });
        self.selected = match (by_id, self.selected) {
            (Some(index), _) => Some(index),
            _ if self.nodes.is_empty() => None,
            (None, Some(index)) => Some(index.min(self.nodes.len() - 1)),
            (None, None) => Some(0),
        };
    }

    fn bee(&self, node: Node) -> Option<&SessionStatus> {
        match node {
            Node::Bee(c, w, s) => self.tree.get(c)?.works.get(w)?.sessions.get(s),
            _ => None,
        }
    }

    fn selected_bee(&self) -> Option<&SessionStatus> {
        self.bee(*self.nodes.get(self.selected?)?)
    }

    fn move_selection(&mut self, delta: isize) {
        if self.nodes.is_empty() {
            return;
        }
        let current = self.selected.unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.nodes.len() as isize - 1);
        self.selected = Some(next as usize);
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
        if let Some(target) = self.view.confirm_cancel.take() {
            if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                self.cancel(target);
            } else {
                self.flash("cancel aborted");
            }
            return false;
        }
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return true,
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => return true,
            KeyCode::Down | KeyCode::Char('j') => self.view.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.view.move_selection(-1),
            KeyCode::Home | KeyCode::Char('g') => self.view.move_selection(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.view.move_selection(isize::MAX / 2),
            KeyCode::Char('a') => {
                self.view.include_finished = !self.view.include_finished;
                self.refresh();
            }
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('c') => match self.view.selected_bee() {
                Some(bee) if !bee.state.is_finished() => {
                    self.view.confirm_cancel = Some(CancelTarget::Session(bee.session_id.clone()));
                }
                Some(_) => self.flash("that bee already finished"),
                None => self.flash("select a bee to cancel"),
            },
            KeyCode::Char('b') => match self.view.selected_bee() {
                Some(bee) if !bee.state.is_finished() => match &bee.batch_id {
                    Some(batch) => {
                        self.view.confirm_cancel = Some(CancelTarget::Batch(batch.clone()));
                    }
                    None => self.flash("that bee has no batch id"),
                },
                Some(_) => self.flash("that bee already finished"),
                None => self.flash("select a bee to cancel its batch"),
            },
            KeyCode::Char('m') => self.export_html(),
            _ => {}
        }
        false
    }

    fn flash(&mut self, message: impl Into<String>) {
        self.view.message = Some((message.into(), Instant::now()));
    }

    fn refresh(&mut self) {
        let selected_id = self.view.selected_bee().map(|bee| bee.session_id.clone());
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
        self.view.regroup(selected_id.as_deref());
    }

    fn cancel(&mut self, target: CancelTarget) {
        let Some(client) = self.client.as_mut() else {
            self.flash("broker not running");
            return;
        };
        let (session_ids, batch_ids) = match &target {
            CancelTarget::Session(id) => (vec![id.clone()], Vec::new()),
            CancelTarget::Batch(id) => (Vec::new(), vec![id.clone()]),
        };
        let result = self
            .runtime
            .block_on(client.cancel_session(CancelSessionParams {
                session_ids,
                cleanup_worktrees: false,
                batch_ids,
            }));
        match result {
            Ok(_) => self.flash(format!("cancel requested for {}", target.label())),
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
            Constraint::Length(logo::HEIGHT + 1),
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
            [Constraint::Percentage(64), Constraint::Percentage(36)]
        } else {
            [Constraint::Percentage(62), Constraint::Percentage(38)]
        };
        let [swarm, details] = Layout::default()
            .direction(direction)
            .constraints(constraints)
            .areas(body);
        self.draw_swarm(frame, swarm);
        self.draw_details(frame, details);
        self.draw_footer(frame, footer);
    }

    /// The mascot on the left and three lines about WorkBee and its broker on the right, like the
    /// banner of Claude Code.
    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let [mascot, _, text] = Layout::horizontal([
            Constraint::Length(logo::WIDTH),
            Constraint::Length(3),
            Constraint::Min(0),
        ])
        .areas(area);
        frame.render_widget(Paragraph::new(logo::lines()), mascot);

        let dim = Style::new().fg(Color::DarkGray);
        let mut lines = vec![
            Line::from(""),
            Line::from(vec![
                Span::styled("WorkBee", Style::new().bold()),
                Span::styled(format!(" v{}", env!("CARGO_PKG_VERSION")), dim),
                Span::styled(" · swarm status", dim),
            ]),
        ];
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
                let mut queue = vec![Span::styled(
                    format!(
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
                    ),
                    dim,
                )];
                if self.snapshot.config_matches == Some(false) {
                    queue.push(Span::styled(
                        "  config differs: run `workbee broker restart`",
                        Style::new().fg(Color::Yellow),
                    ));
                }
                lines.push(Line::from(queue));
            }
            None => {
                lines.push(Line::from(Span::styled(
                    "○ broker not running",
                    Style::new().fg(Color::DarkGray).bold(),
                )));
                lines.push(Line::from(Span::styled(
                    self.error
                        .clone()
                        .unwrap_or_else(|| "clients start it on demand; waiting…".to_string()),
                    dim,
                )));
            }
        }
        frame.render_widget(Paragraph::new(lines), text);
    }

    /// The census strip and the caller → work → bee diagram.
    fn draw_swarm(&mut self, frame: &mut Frame, area: Rect) {
        let title = if self.include_finished {
            " swarm · all bees "
        } else {
            " swarm · active bees "
        };
        let block = Block::bordered()
            .title(title)
            .border_style(Style::new().fg(Color::DarkGray));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [strip, _, canvas] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(inner.inner(ratatui::layout::Margin::new(1, 0)));

        let census = Census::of(&self.snapshot.sessions);
        let arrow = || Span::styled("  ─▶  ", Style::new().fg(Color::DarkGray));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("○ ", Style::new().fg(Color::DarkGray)),
                Span::raw(format!("queued {}", census.queued)),
                arrow(),
                Span::styled("● ", Style::new().fg(Color::Green)),
                Span::raw(format!("running {}", census.running)),
                arrow(),
                Span::styled("✓ ", Style::new().fg(Color::Cyan)),
                Span::raw(format!("done {}", census.done)),
                Span::styled("  ·  ", Style::new().fg(Color::DarkGray)),
                Span::styled("✗ ", Style::new().fg(Color::Red)),
                Span::raw(format!("stopped {}", census.stopped)),
            ])),
            strip,
        );

        if self.tree.is_empty() {
            let hint = if self.include_finished {
                "no bees yet: spawn one with bee_spawn or `workbee run`"
            } else {
                "no active bees: press a to include finished ones"
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    hint,
                    Style::new().fg(Color::DarkGray),
                )))
                .wrap(Wrap { trim: true }),
                canvas,
            );
            return;
        }

        let layout = diagram::Layout::new(&self.tree, canvas.width as usize);
        self.scroll = diagram::follow(&layout, self.selected, self.scroll, canvas.height as usize);
        diagram::render(
            &self.tree,
            &layout,
            self.selected,
            self.scroll,
            canvas,
            frame.buffer_mut(),
        );
        if self.scroll + (canvas.height as usize) < layout.height {
            // On the bottom border, so it never covers a box.
            let more = " ▼ more ";
            let x = area.right().saturating_sub(more.chars().count() as u16 + 2);
            frame.buffer_mut().set_string(
                x,
                area.bottom().saturating_sub(1),
                more,
                Style::new().fg(Color::DarkGray),
            );
        }
    }

    fn draw_details(&self, frame: &mut Frame, area: Rect) {
        let selected = self.selected.and_then(|index| self.nodes.get(index));
        let lines: Vec<Line> = match selected {
            Some(Node::Bee(..)) => self.selected_bee().map(bee_details).unwrap_or_default(),
            Some(Node::Caller(c)) => {
                let caller = &self.tree[*c];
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
            Some(Node::Work(c, w)) => {
                let work = &self.tree[*c].works[*w];
                let mut lines = vec![
                    Line::from(Span::styled(work.title(), Style::new().bold())),
                    Line::from(format!("for {}", self.tree[*c].title())),
                ];
                for session in &work.sessions {
                    lines.push(Line::from(format!("  {}", bee_line(session))));
                }
                lines
            }
            None => vec![
                Line::from("Select a caller, work item or bee."),
                Line::from(""),
                Line::from("Callers are the orchestrators that summoned bees: the client name"),
                Line::from("from the ACP/MCP handshake, the workbee pid, and the process that"),
                Line::from("launched it. Work items come from workId/projectId on each spawn."),
            ],
        };
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                Block::bordered()
                    .title(" details ")
                    .border_style(Style::new().fg(Color::DarkGray)),
            ),
            area,
        );
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let text = if let Some(target) = &self.confirm_cancel {
            Line::from(Span::styled(
                format!(
                    "cancel {}? press y to confirm, any other key to keep it",
                    target.label()
                ),
                Style::new().fg(Color::Yellow).bold(),
            ))
        } else if let Some((message, at)) = &self.message
            && at.elapsed() < Duration::from_secs(4)
        {
            Line::from(message.clone())
        } else {
            Line::from(Span::styled(
                "↑↓ move · a all/active · c cancel bee · b cancel batch · m mermaid page · r refresh · q quit",
                Style::new().fg(Color::DarkGray),
            ))
        };
        frame.render_widget(Paragraph::new(text), area);
    }
}

fn bee_details(session: &SessionStatus) -> Vec<Line<'static>> {
    let field = |name: &str, value: String| {
        Line::from(vec![
            Span::styled(format!("{name:<10}"), Style::new().fg(Color::DarkGray)),
            Span::raw(value),
        ])
    };
    let steps = match StepLimit::from_raw(session.max_steps) {
        StepLimit::Unlimited => format!(
            "{} (unlimited)",
            steps_progress(session.steps, session.max_steps)
        ),
        StepLimit::Bounded(_) => steps_progress(session.steps, session.max_steps),
    };
    let mut lines = vec![
        Line::from(Span::styled(
            session.session_id.clone(),
            Style::new().bold().fg(state_color(session)),
        )),
        field("state", state_label(session)),
        field("profile", profile_name(session.profile).to_string()),
        field("steps", steps),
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
    if let Some(cost) = session.cost_usd {
        lines.push(field("cost", crate::status::human_usd(cost)));
    }
    if let Some(batch) = &session.batch_id {
        lines.push(field("batch", batch.clone()));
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
    use ratatui::buffer::Buffer;
    use workbee_broker::protocol::SessionState;

    fn render(view: &mut View, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal.draw(|frame| view.draw(frame)).expect("draw");
        terminal.backend().buffer().clone()
    }

    /// The frame as the terminal shows it: a cell covered by the wide symbol before it is skipped.
    fn text(buffer: &Buffer) -> String {
        let area = buffer.area;
        (0..area.height)
            .map(|y| {
                let mut line = String::new();
                let mut hidden = 0;
                for x in 0..area.width {
                    if hidden > 0 {
                        hidden -= 1;
                        continue;
                    }
                    let symbol = buffer[(x, y)].symbol();
                    hidden = display_width(symbol).saturating_sub(1);
                    line.push_str(symbol);
                }
                line.trim_end().to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn display_width(text: &str) -> usize {
        ratatui::text::Span::raw(text).width()
    }

    fn frame_text(view: &mut View, width: u16, height: u16) -> String {
        let text = text(&render(view, width, height));
        if std::env::var_os("WORKBEE_PRINT_FRAME").is_some() {
            println!("{text}");
        }
        text
    }

    fn select_bee(view: &mut View, suffix: &str) {
        let index = view
            .nodes
            .iter()
            .position(|node| {
                view.bee(*node)
                    .is_some_and(|bee| bee.session_id.ends_with(suffix))
            })
            .expect("bee node");
        view.selected = Some(index);
    }

    #[test]
    fn the_header_shows_the_colored_mascot_beside_the_version_and_broker_state() {
        let mut view = View::new(crate::status::fixtures::snapshot(), false);
        let buffer = render(&mut view, 140, 34);
        let body = Color::Rgb(0xED, 0xB3, 0x47);
        let wing = Color::Rgb(0xBE, 0xDF, 0xE8);
        let mascot: Vec<(Color, Color)> = (0..logo::HEIGHT)
            .flat_map(|y| (0..logo::WIDTH).map(move |x| (x, y)))
            .map(|(x, y)| (buffer[(x, y)].fg, buffer[(x, y)].bg))
            .collect();
        assert!(mascot.iter().any(|(fg, bg)| *fg == body || *bg == body));
        assert!(mascot.iter().any(|(fg, bg)| *fg == wing || *bg == wing));
        let text = text(&buffer);
        let header: Vec<&str> = text.lines().take(logo::HEIGHT as usize).collect();
        assert!(
            header
                .iter()
                .any(|line| line.contains(&format!("WorkBee v{}", env!("CARGO_PKG_VERSION")))),
            "{text}"
        );
        assert!(header.iter().any(|line| line.contains("▀")), "{text}");
        assert!(text.contains("○ broker not running"), "{text}");
    }

    #[test]
    fn the_swarm_is_a_box_diagram_with_arrows_and_a_highlighted_selection() {
        let mut view = View::new(crate::status::fixtures::snapshot(), false);
        select_bee(&mut view, "AAAAAAAA");
        let text = frame_text(&mut view, 140, 34);
        assert!(text.contains("┌"), "{text}");
        assert!(text.contains("claude-code"), "{text}");
        assert!(text.contains("MCP · 1 active"), "{text}");
        assert!(text.contains("work W-1"), "{text}");
        assert!(text.contains("1/2 active"), "{text}");
        assert!(text.contains("● editor · running"), "{text}");
        assert!(text.contains("3/16 · 12.5s · …AAAAAA"), "{text}");
        assert!(text.contains("────▶│ work W-1"), "{text}");
        // W-1 has two bees, so its trunk forks up and down into two arrows.
        assert!(text.contains("┌─▶┃ ● editor · running"), "{text}");
        assert!(text.contains("└─▶│ ● editor · done"), "{text}");
        // Only the selected box is drawn heavy.
        assert_eq!(text.matches('┏').count(), 1, "{text}");
        assert!(
            text.contains("queued 1  ─▶  ● running 2  ─▶  ✓ done 1"),
            "{text}"
        );
        assert!(
            text.contains("sess_01AAAAAAAAAAAAAAAAAAAAAAAA"),
            "details pane: {text}"
        );
        assert!(text.contains("caller    claude-code"), "{text}");
        assert!(text.contains("q quit"), "{text}");

        view.confirm_cancel = Some(CancelTarget::Session(
            "sess_01AAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
        ));
        let text = frame_text(&mut view, 140, 34);
        assert!(text.contains("press y to confirm"), "{text}");
    }

    #[test]
    fn moving_the_selection_scrolls_the_diagram_and_updates_the_details() {
        let mut view = View::new(crate::status::fixtures::snapshot(), true);
        let first = frame_text(&mut view, 90, 26);
        assert!(first.contains("unknown caller"), "{first}");
        view.move_selection(isize::MAX / 2);
        let last = frame_text(&mut view, 90, 26);
        let last_bee = view.selected_bee().expect("last node is a bee");
        assert!(last.contains(&last_bee.session_id), "{last}");
        assert!(view.scroll > 0, "the last bee is below the fold: {last}");
        assert!(
            !last.contains("unknown caller"),
            "scrolled past the top: {last}"
        );
        assert_eq!(last.matches('┏').count(), 1, "{last}");
        view.move_selection(isize::MIN / 2);
        let back = frame_text(&mut view, 90, 26);
        assert_eq!(view.scroll, 0);
        assert!(back.contains("unknown caller"), "{back}");
    }

    #[test]
    fn a_refresh_keeps_the_selected_bee_and_cancel_targets_it() {
        let mut view = View::new(crate::status::fixtures::snapshot(), false);
        select_bee(&mut view, "AAAAAAAA");
        view.regroup(Some("sess_01AAAAAAAAAAAAAAAAAAAAAAAA"));
        let bee = view.selected_bee().expect("still selected");
        assert_eq!(bee.session_id, "sess_01AAAAAAAAAAAAAAAAAAAAAAAA");
        assert_eq!(bee.state, SessionState::Running);
    }

    #[test]
    fn an_unlimited_bee_shows_infinity_instead_of_zero() {
        let mut snapshot = crate::status::fixtures::snapshot();
        for session in &mut snapshot.sessions {
            session.max_steps = 0;
        }
        let mut view = View::new(snapshot, false);
        select_bee(&mut view, "AAAAAAAA");
        let text = frame_text(&mut view, 140, 34);
        assert!(text.contains("3/∞ · 12.5s"), "{text}");
        assert!(text.contains("steps     3/∞ (unlimited)"), "{text}");
        assert!(!text.contains("3/0"), "{text}");
    }

    #[test]
    fn an_empty_swarm_explains_how_to_see_bees() {
        let mut snapshot = crate::status::fixtures::snapshot();
        snapshot.sessions.clear();
        let mut view = View::new(snapshot, false);
        assert_eq!(view.selected, None);
        let text = frame_text(&mut view, 100, 30);
        assert!(text.contains("press a to include finished ones"), "{text}");
        assert!(
            text.contains("Select a caller, work item or bee."),
            "{text}"
        );
    }

    #[test]
    fn a_narrow_terminal_stacks_the_details_under_the_diagram() {
        for (width, height) in [(80, 40), (60, 30), (140, 34)] {
            let mut view = View::new(crate::status::fixtures::snapshot(), true);
            let text = frame_text(&mut view, width, height);
            assert!(
                !text
                    .lines()
                    .any(|line| display_width(line) > width as usize),
                "{width}x{height}: {text}"
            );
            if width < 110 {
                let swarm = text.find("swarm · all bees").expect("swarm title");
                let details = text.find(" details ").expect("details title");
                assert!(details > swarm);
            }
        }
    }

    #[test]
    fn wide_characters_and_emoji_sequences_keep_every_glyph_and_the_box_border() {
        use crate::status::fixtures::{caller, session};
        use workbee_broker::protocol::CallerKind;

        let mut snapshot = crate::status::fixtures::snapshot();
        let client = caller("❤️用戶端", 700, CallerKind::Mcp);
        snapshot.sessions = vec![
            session(
                "sess_01EEEEEEEEEEEEEEEEEEEEEEEE",
                Some(client.clone()),
                Some("工作項目"),
                SessionState::Running,
            ),
            session(
                "sess_01FFFFFFFFFFFFFFFFFFFFFFFF",
                Some(client),
                Some(&format!("👨‍👩‍👧{}", "工作項目".repeat(5))),
                SessionState::Running,
            ),
        ];
        for (width, height) in [(80, 34), (140, 34)] {
            let mut view = View::new(snapshot.clone(), true);
            let text = frame_text(&mut view, width, height);
            assert!(
                !text
                    .lines()
                    .any(|line| display_width(line) > width as usize),
                "{width}x{height}: {text}"
            );
            assert!(text.contains("┃ ❤️用戶端 "), "selected caller box: {text}");
            assert!(text.contains("│ work 工作項目 "), "{text}");
            // The long id is clipped by display width and the right border stays in place.
            let long = text
                .lines()
                .find(|line| line.contains("│ work 👨‍👩‍👧工作項") && line.contains('…'))
                .expect("clipped long work id");
            assert!(long.contains("…│") || long.contains("… │"), "{long}");
        }
    }
}
