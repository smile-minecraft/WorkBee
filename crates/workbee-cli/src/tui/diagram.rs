//! The swarm as a box-and-arrow diagram: callers → work items → bees, laid out left to right.
//!
//! ```text
//! ┌──────────────┐    ┌────────────┐    ┌──────────────────────┐
//! │ claude-code  │──┬▶│ work W-1   │──┬▶│ ● editor · running   │
//! │ MCP · 1 activ│  │ │ 2 bees     │  │ │ 3/16 · 12.5s · …AAAA │
//! └──────────────┘  │ └────────────┘  │ └──────────────────────┘
//! ```
//!
//! Bees are stacked top to bottom; every parent box is centred on the span of its children, so
//! parents never overlap. The whole diagram is drawn on a virtual [`Canvas`] and the visible window
//! is copied into the frame, which lets the view scroll to the selected node.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use workbee_broker::protocol::{CallerKind, SessionState, SessionStatus};
use workbee_core::StopReason;

use crate::ops::profile_name;
use crate::status::{CallerGroup, WorkGroup, human_duration, state_label, steps_progress};

/// One selectable node, addressed by its position in the caller → work → bee tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Node {
    Caller(usize),
    Work(usize, usize),
    Bee(usize, usize, usize),
}

/// Every node in depth-first order: the order `↑`/`↓` walks.
pub(super) fn nodes(tree: &[CallerGroup]) -> Vec<Node> {
    let mut nodes = Vec::new();
    for (c, caller) in tree.iter().enumerate() {
        nodes.push(Node::Caller(c));
        for (w, work) in caller.works.iter().enumerate() {
            nodes.push(Node::Work(c, w));
            nodes.extend((0..work.sessions.len()).map(|s| Node::Bee(c, w, s)));
        }
    }
    nodes
}

/// Height of every box: border, two text lines, border.
const BOX_HEIGHT: usize = 4;
/// Columns between a parent box and its children: `──┬─▶`.
const GAP: usize = 5;
/// Blank lines between two stacked bees.
const LEAF_GAP: usize = 1;

/// Column widths of the caller, work and bee boxes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Columns {
    caller: usize,
    work: usize,
    bee: usize,
}

impl Columns {
    /// Shares `width` between the three columns: first enough for every caller and work summary,
    /// then room for the bees, then whatever is left back to callers and work items.
    fn fit(width: usize) -> Self {
        const MIN: Columns = Columns {
            caller: 12,
            work: 12,
            bee: 22,
        };
        const READABLE: usize = 18;
        const MAX: Columns = Columns {
            caller: 24,
            work: 24,
            bee: 32,
        };
        let mut columns = MIN;
        let mut spare = width.saturating_sub(MIN.caller + MIN.work + MIN.bee + 2 * GAP);
        columns.share_side_columns(READABLE, &mut spare);
        let bee = (MAX.bee - columns.bee).min(spare);
        columns.bee += bee;
        spare -= bee;
        columns.share_side_columns(MAX.caller, &mut spare);
        columns
    }

    /// Widens the caller and work columns one column at a time, narrower first, up to `to`.
    fn share_side_columns(&mut self, to: usize, spare: &mut usize) {
        while *spare > 0 && (self.caller < to || self.work < to) {
            if self.work < self.caller || self.caller >= to {
                self.work += 1;
            } else {
                self.caller += 1;
            }
            *spare -= 1;
        }
    }

    fn x(self, node: Node) -> usize {
        match node {
            Node::Caller(..) => 0,
            Node::Work(..) => self.caller + GAP,
            Node::Bee(..) => self.caller + GAP + self.work + GAP,
        }
    }

    fn width(self, node: Node) -> usize {
        match node {
            Node::Caller(..) => self.caller,
            Node::Work(..) => self.work,
            Node::Bee(..) => self.bee,
        }
    }
}

/// Where each node sits on the virtual canvas.
#[derive(Debug, Clone)]
pub(super) struct Layout {
    nodes: Vec<Node>,
    /// Top line of each node, parallel to `nodes`.
    tops: Vec<usize>,
    columns: Columns,
    /// Total lines the diagram needs.
    pub(super) height: usize,
}

impl Layout {
    pub(super) fn new(tree: &[CallerGroup], width: usize) -> Self {
        let nodes = nodes(tree);
        let mut tops = vec![0; nodes.len()];
        let mut next_leaf = 0;
        let mut index = 0;
        for caller in tree {
            let caller_index = index;
            index += 1;
            let mut caller_span = (usize::MAX, 0);
            for work in &caller.works {
                let work_index = index;
                index += 1;
                let first = next_leaf;
                for _ in &work.sessions {
                    tops[index] = next_leaf;
                    next_leaf += BOX_HEIGHT + LEAF_GAP;
                    index += 1;
                }
                let span = (first, next_leaf - LEAF_GAP);
                tops[work_index] = centred(span);
                caller_span = (caller_span.0.min(span.0), caller_span.1.max(span.1));
            }
            tops[caller_index] = centred(caller_span);
        }
        Self {
            nodes,
            tops,
            columns: Columns::fit(width),
            height: next_leaf.saturating_sub(LEAF_GAP),
        }
    }

    /// Lines `[top, bottom)` the node at `index` occupies.
    pub(super) fn span(&self, index: usize) -> Option<(usize, usize)> {
        self.tops.get(index).map(|&top| (top, top + BOX_HEIGHT))
    }

    /// Children of the node at `index` (the next level down that sits right after it).
    fn children(&self, index: usize) -> Vec<usize> {
        let depth = |node: Node| match node {
            Node::Caller(..) => 0,
            Node::Work(..) => 1,
            Node::Bee(..) => 2,
        };
        let own = depth(self.nodes[index]);
        self.nodes[index + 1..]
            .iter()
            .take_while(|node| depth(**node) > own)
            .enumerate()
            .filter(|(_, node)| depth(**node) == own + 1)
            .map(|(offset, _)| index + 1 + offset)
            .collect()
    }
}

fn centred((top, bottom): (usize, usize)) -> usize {
    top + (bottom - top).saturating_sub(BOX_HEIGHT) / 2
}

/// Connector directions of one cell, merged into the matching box-drawing glyph.
const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

fn junction(bits: u8) -> &'static str {
    match bits {
        b if b == LEFT | RIGHT || b == LEFT || b == RIGHT => "─",
        b if b == UP | DOWN || b == UP || b == DOWN => "│",
        b if b == DOWN | RIGHT => "┌",
        b if b == DOWN | LEFT => "┐",
        b if b == UP | RIGHT => "└",
        b if b == UP | LEFT => "┘",
        b if b == UP | DOWN | RIGHT => "├",
        b if b == UP | DOWN | LEFT => "┤",
        b if b == LEFT | RIGHT | DOWN => "┬",
        b if b == LEFT | RIGHT | UP => "┴",
        _ => "┼",
    }
}

/// Cells of the whole diagram before it is clipped to the visible window.
struct Canvas {
    width: usize,
    cells: Vec<(String, Style)>,
    links: Vec<u8>,
}

impl Canvas {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            cells: vec![(" ".to_string(), Style::new()); width * height],
            links: vec![0; width * height],
        }
    }

    fn index(&self, x: usize, y: usize) -> Option<usize> {
        (x < self.width && y * self.width + x < self.cells.len()).then_some(y * self.width + x)
    }

    fn put(&mut self, x: usize, y: usize, symbol: &str, style: Style) {
        if let Some(i) = self.index(x, y) {
            self.cells[i] = (symbol.to_string(), style);
        }
    }

    /// Writes `text` from `x`, clipped to `max` display columns with a trailing `…`, and returns
    /// the number of columns used.
    ///
    /// A wide character (CJK, most emoji) takes two cells: the symbol and a blank cell the terminal
    /// draws over, as ratatui's own `Buffer::set_stringn` does. Zero-width characters such as
    /// combining marks join the symbol before them.
    fn text(&mut self, x: usize, y: usize, text: &str, max: usize, style: Style) -> usize {
        let fits = display_width(text) <= max;
        let budget = if fits { max } else { max.saturating_sub(1) };
        let mut column = 0;
        let mut last: Option<usize> = None;
        for ch in text.chars() {
            let mut utf8 = [0; 4];
            let symbol = ch.encode_utf8(&mut utf8);
            let width = display_width(symbol);
            if width == 0 {
                if let Some(i) = last {
                    self.cells[i].0.push(ch);
                }
                continue;
            }
            if column + width > budget {
                break;
            }
            self.put(x + column, y, symbol, style);
            last = self.index(x + column, y);
            for pad in 1..width {
                self.put(x + column + pad, y, " ", style);
            }
            column += width;
        }
        if !fits && max > 0 {
            self.put(x + column, y, "…", style);
            column += 1;
        }
        column
    }

    fn link(&mut self, x: usize, y: usize, bits: u8) {
        if let Some(i) = self.index(x, y) {
            self.links[i] |= bits;
        }
    }

    fn boxed(&mut self, x: usize, y: usize, width: usize, style: Style, heavy: bool) {
        let [tl, tr, bl, br, h, v] = if heavy {
            ["┏", "┓", "┗", "┛", "━", "┃"]
        } else {
            ["┌", "┐", "└", "┘", "─", "│"]
        };
        let right = x + width - 1;
        let bottom = y + BOX_HEIGHT - 1;
        for column in x + 1..right {
            self.put(column, y, h, style);
            self.put(column, bottom, h, style);
        }
        for line in y + 1..bottom {
            self.put(x, line, v, style);
            self.put(right, line, v, style);
        }
        self.put(x, y, tl, style);
        self.put(right, y, tr, style);
        self.put(x, bottom, bl, style);
        self.put(right, bottom, br, style);
    }
}

/// Width of `text` in terminal columns.
fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Text and colors of one box.
struct Card {
    border: Color,
    title: Vec<(String, Style)>,
    detail: String,
    /// Appended to `detail` as ` · {suffix}` only when the whole line fits.
    suffix: Option<String>,
}

fn caller_card(caller: &CallerGroup) -> Card {
    let face = match caller.caller.as_ref().map(|info| info.kind) {
        Some(CallerKind::Acp) => "ACP",
        Some(CallerKind::Mcp) => "MCP",
        Some(CallerKind::Cli) => "CLI",
        None => "",
    };
    Card {
        border: Color::Yellow,
        title: vec![(
            caller.title(),
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )],
        detail: if face.is_empty() {
            format!("{} active", caller.active())
        } else {
            format!("{face} · {} active", caller.active())
        },
        suffix: None,
    }
}

fn work_card(work: &WorkGroup) -> Card {
    let active = work
        .sessions
        .iter()
        .filter(|session| !session.state.is_finished())
        .count();
    Card {
        border: Color::Magenta,
        title: vec![(work.title(), Style::new().fg(Color::Magenta))],
        detail: format!("{active}/{} active", work.sessions.len()),
        suffix: None,
    }
}

fn bee_card(session: &SessionStatus) -> Card {
    let color = state_color(session);
    let tail: String = {
        let chars: Vec<char> = session.session_id.chars().collect();
        chars[chars.len().saturating_sub(6)..].iter().collect()
    };
    Card {
        border: color,
        title: vec![
            ("● ".to_string(), Style::new().fg(color)),
            (
                format!(
                    "{} · {}",
                    profile_name(session.profile),
                    state_label(session)
                ),
                Style::new().add_modifier(Modifier::BOLD),
            ),
        ],
        detail: format!(
            "{} · {}",
            steps_progress(session.steps, session.max_steps),
            human_duration(session.elapsed_ms)
        ),
        suffix: Some(format!("…{tail}")),
    }
}

/// Border and dot color of a bee: gray queued, green running, cyan done, red otherwise.
pub(super) fn state_color(session: &SessionStatus) -> Color {
    match session.state {
        SessionState::Queued => Color::DarkGray,
        SessionState::Running => Color::Green,
        SessionState::Finished if session.stop_reason == Some(StopReason::Completed) => Color::Cyan,
        SessionState::Finished => Color::Red,
    }
}

/// Draws the lines `[scroll, scroll + area.height)` of the diagram into `area`.
pub(super) fn render(
    tree: &[CallerGroup],
    layout: &Layout,
    selected: Option<usize>,
    scroll: usize,
    area: Rect,
    buf: &mut Buffer,
) {
    let columns = layout.columns;
    let width = columns.caller + columns.work + columns.bee + 2 * GAP;
    let mut canvas = Canvas::new(width, layout.height);
    let wire = Style::new().fg(Color::DarkGray);

    for (index, node) in layout.nodes.iter().enumerate() {
        let x = columns.x(*node);
        let w = columns.width(*node);
        let y = layout.tops[index];
        let card = match *node {
            Node::Caller(c) => caller_card(&tree[c]),
            Node::Work(c, w) => work_card(&tree[c].works[w]),
            Node::Bee(c, w, s) => bee_card(&tree[c].works[w].sessions[s]),
        };
        let heavy = selected == Some(index);
        let border = if heavy {
            Style::new().fg(card.border).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(card.border)
        };
        canvas.boxed(x, y, w, border, heavy);
        let inner = w.saturating_sub(4);
        let mut column = x + 2;
        for (text, style) in &card.title {
            let room = (x + 2 + inner).saturating_sub(column);
            column += canvas.text(column, y + 1, text, room, *style);
        }
        let detail = match &card.suffix {
            Some(suffix) if display_width(&card.detail) + 3 + display_width(suffix) <= inner => {
                format!("{} · {suffix}", card.detail)
            }
            _ => card.detail.clone(),
        };
        canvas.text(x + 2, y + 2, &detail, inner, wire);

        // Wire this node to its children: ──┬─▶ with one trunk per parent.
        let children = layout.children(index);
        if let Some(&last) = children.last() {
            let from = y + 1;
            let trunk = x + w + 2;
            for column in x + w..trunk {
                canvas.link(column, from, LEFT | RIGHT);
            }
            canvas.link(trunk, from, LEFT);
            let to_last = layout.tops[last] + 1;
            let to_first = layout.tops[children[0]] + 1;
            for line in from.min(to_first)..from.max(to_last) {
                canvas.link(trunk, line, DOWN);
                canvas.link(trunk, line + 1, UP);
            }
            for child in children {
                let to = layout.tops[child] + 1;
                let child_x = columns.x(layout.nodes[child]);
                canvas.link(trunk, to, RIGHT);
                for column in trunk + 1..child_x - 1 {
                    canvas.link(column, to, LEFT | RIGHT);
                }
                canvas.put(child_x - 1, to, "▶", wire);
            }
        }
    }
    for i in 0..canvas.links.len() {
        if canvas.links[i] != 0 {
            canvas.cells[i] = (junction(canvas.links[i]).to_string(), wire);
        }
    }

    for line in 0..area.height as usize {
        let y = scroll + line;
        if y >= layout.height {
            break;
        }
        let visible = (area.width as usize).min(width);
        for column in 0..visible {
            let (symbol, style) = &canvas.cells[y * width + column];
            let cell = &mut buf[(area.x + column as u16, area.y + line as u16)];
            // A wide symbol cut by the right edge would spill past the panel.
            if column + display_width(symbol) > visible {
                cell.set_symbol(" ");
            } else {
                cell.set_symbol(symbol);
            }
            cell.set_style(*style);
        }
    }
}

/// Moves `scroll` the least amount that keeps the selected node fully visible.
pub(super) fn follow(
    layout: &Layout,
    selected: Option<usize>,
    scroll: usize,
    view: usize,
) -> usize {
    let max = layout.height.saturating_sub(view);
    let mut scroll = scroll.min(max);
    if let Some((top, bottom)) = selected.and_then(|index| layout.span(index)) {
        if top < scroll {
            scroll = top;
        } else if bottom > scroll + view {
            scroll = bottom.saturating_sub(view);
        }
    }
    scroll.min(max)
}

/// Bee counts along the lifecycle: queued → running → done, plus bees that stopped otherwise.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Census {
    pub(super) queued: usize,
    pub(super) running: usize,
    pub(super) done: usize,
    pub(super) stopped: usize,
}

impl Census {
    pub(super) fn of(sessions: &[SessionStatus]) -> Self {
        let mut census = Self::default();
        for session in sessions {
            match session.state {
                SessionState::Queued => census.queued += 1,
                SessionState::Running => census.running += 1,
                SessionState::Finished if session.stop_reason == Some(StopReason::Completed) => {
                    census.done += 1
                }
                SessionState::Finished => census.stopped += 1,
            }
        }
        census
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::fixtures::snapshot;

    #[test]
    fn parents_are_centred_on_their_children_and_never_overlap() {
        let tree = snapshot().tree();
        let layout = Layout::new(&tree, 100);
        // Fixture: unknown(1 work, 1 bee), claude-code(W-1: 2 bees), t3code(1 work, 1 bee).
        let claude = layout
            .nodes
            .iter()
            .position(|node| *node == Node::Caller(1))
            .expect("claude caller");
        let bees: Vec<usize> = layout.children(claude + 1);
        assert_eq!(bees.len(), 2);
        let (first, _) = layout.span(bees[0]).unwrap();
        let (_, last) = layout.span(bees[1]).unwrap();
        let (top, bottom) = layout.span(claude).unwrap();
        assert!(first <= top && bottom <= last);
        assert!((top - first).abs_diff(last - bottom) <= 1);

        let mut caller_spans: Vec<(usize, usize)> = layout
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| matches!(node, Node::Caller(..)))
            .map(|(i, _)| layout.span(i).unwrap())
            .collect();
        caller_spans.sort();
        assert!(caller_spans.windows(2).all(|pair| pair[0].1 <= pair[1].0));
    }

    #[test]
    fn columns_grow_bees_first_and_stay_within_the_width() {
        let narrow = Columns::fit(56);
        assert_eq!((narrow.caller, narrow.work, narrow.bee), (12, 12, 22));
        // An 80-column terminal: summaries readable first, then the bees grow.
        let medium = Columns::fit(76);
        assert_eq!((medium.caller, medium.work, medium.bee), (18, 18, 30));
        let wide = Columns::fit(200);
        assert_eq!((wide.caller, wide.work, wide.bee), (24, 24, 32));
        for width in 56..200 {
            let fit = Columns::fit(width);
            assert!(
                fit.caller + fit.work + fit.bee + 2 * GAP <= width.max(56),
                "{width}"
            );
        }
    }

    #[test]
    fn scrolling_follows_the_selection_both_ways() {
        let tree = snapshot().tree();
        let layout = Layout::new(&tree, 100);
        let last = layout.nodes.len() - 1;
        let (_, bottom) = layout.span(last).unwrap();
        let down = follow(&layout, Some(last), 0, 6);
        assert_eq!(down, bottom - 6);
        assert_eq!(follow(&layout, Some(0), down, 6), layout.span(0).unwrap().0);
        assert_eq!(follow(&layout, None, 999, 6), layout.height - 6);
    }
}
