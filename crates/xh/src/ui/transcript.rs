//! Reflow changed turns only. Store byte offsets for off-screen rows so a
//! long answer does not allocate padding and styles for the entire history.
use super::markdown::Markdown;
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use crate::detail::{Detail, Details, Kind};
use crate::protocol::{Snapshot, Status, ToolStatus, ToolStep, Turn, safe_text};

#[derive(Debug, Default)]
pub(super) struct Transcript {
    session: String,
    seq: u64,
    width: usize,
    turns: Vec<Block>,
    height: usize,
    details: Details,
    pub(super) thinking: bool,
    pub(super) expanded: bool,
    dirty: bool,
    changed: std::collections::HashSet<String>,
}

impl Transcript {
    pub(super) fn update(&mut self, reset: bool, rows: Vec<Detail>) {
        if reset {
            self.details = Details::default();
        }
        self.dirty |= reset;
        for row in rows {
            if (row.kind == Kind::Thinking
                && (self.thinking
                    || self.details.rows.back().is_none_or(|d| {
                        d.at != row.at || d.turn != row.turn || d.kind != row.kind
                    })))
                || (row.kind != Kind::Thinking && self.expanded)
            {
                self.changed.insert(row.turn.clone());
            }
            let discarded = self.details.push(row);
            self.dirty |= discarded;
        }
    }
    // Enrich only the local picker. A raw command, a file body and the
    // provider's tool arguments never belong in the saved tree.
    pub(super) fn annotate(&self, nodes: &mut [crate::protocol::Node]) {
        let paths: std::collections::HashMap<_, _> = self
            .details
            .rows
            .iter()
            .filter_map(|row| {
                let Kind::Call(index) = row.kind else {
                    return None;
                };
                let args = serde_json::from_str::<serde_json::Value>(&row.text).ok()?;
                let label = args
                    .get("path")
                    .or_else(|| args.get("skill"))
                    .or_else(|| args.pointer("/agent/name"))?
                    .as_str()?;
                Some((format!("{}:t{index}", row.turn), sanitize_inline(label)))
            })
            .collect();
        for node in nodes.iter_mut().filter(|node| node.kind == "tool") {
            if let Some(path) = paths.get(&node.id) {
                node.label.push_str("  ");
                node.label.push_str(path);
            }
        }
    }

    pub(super) fn available(&self, thinking: bool) -> bool {
        self.details
            .rows
            .iter()
            .any(|row| (row.kind == Kind::Thinking) == thinking)
    }
    pub(super) fn toggle(&mut self, thinking: bool) -> bool {
        self.dirty = true;
        let visible = if thinking {
            &mut self.thinking
        } else {
            &mut self.expanded
        };
        *visible = !*visible;
        *visible
    }
    pub(super) fn layout(&mut self, session: &Snapshot, width: usize) -> usize {
        if self.width != width || self.session != session.id {
            self.width = width;
            self.session.clone_from(&session.id);
            self.turns.clear();
        } else if !self.dirty && self.changed.is_empty() && self.seq == session.seq {
            return self.height;
        }
        let dirty = std::mem::take(&mut self.dirty);
        self.seq = session.seq;
        // The actor appends text and advances statuses. Existing prompts and
        // completed turns cannot change. A full session window drops its head.
        if let Some(first) = session.turns.first() {
            let dropped = self.turns.iter().take_while(|t| t.id != first.id).count();
            self.turns.drain(..dropped);
        }
        self.turns.truncate(session.turns.len());
        let inner = if width >= 8 { width - 3 } else { width };
        self.height = 2; // The version and one blank line scroll with the turns.
        for (index, turn) in session.turns.iter().enumerate() {
            if let Some(cached) = self.turns.get_mut(index) {
                if dirty
                    || self.changed.contains(&turn.id)
                    || cached.id != turn.id
                    || cached.status != turn.status
                    || cached.bytes != turn.output.len()
                    || cached.tools != turn.tools
                {
                    *cached = Block::new(turn, inner, &self.details, self.thinking, self.expanded);
                }
            } else {
                self.turns.push(Block::new(
                    turn,
                    inner,
                    &self.details,
                    self.thinking,
                    self.expanded,
                ));
            }
            self.height += self.turns[index].len() + usize::from(index > 0);
        }
        self.changed.clear();
        self.height
    }

    pub(super) fn visible(&self, mut skip: usize, height: usize) -> Vec<Line> {
        let mut lines = Vec::with_capacity(height.min(self.height));
        if skip == 0 && height > 0 {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line(concat!("  v", env!("CARGO_PKG_VERSION")), self.width),
            ));
        }
        if skip < 2 && lines.len() < height {
            lines.push(Line::default());
        }
        skip = skip.saturating_sub(2);
        for (index, turn) in self.turns.iter().enumerate() {
            if lines.len() == height {
                break;
            }
            if index > 0 {
                if skip == 0 {
                    lines.push(Line::default());
                } else {
                    skip -= 1;
                }
            }
            let count = turn.len();
            if skip >= count {
                skip -= count;
                continue;
            }
            let end = count.min(skip + (height - lines.len()));
            lines.extend((skip..end).map(|i| turn.row(i, self.width)));
            skip = 0;
        }
        lines
    }

    #[cfg(test)]
    pub(super) fn first_buffer(&self) -> *const u8 {
        self.turns[0].text.as_ptr()
    }
}

#[derive(Debug, Clone, Copy)]
enum Row {
    Prompt,
    Answer(Markdown),
    Note(Tone),
    Tool(Tone),
    Status(Tone),
}

#[derive(Debug)]
struct Block {
    id: String,
    status: Status,
    bytes: usize,
    tools: Vec<ToolStep>,
    text: String,
    rows: Vec<(u32, Row)>,
}

enum Part<'a> {
    Step(&'a ToolStep),
    Detail(&'a Detail),
}

impl Block {
    fn new(turn: &Turn, inner: usize, details: &Details, thinking: bool, expanded: bool) -> Self {
        let mut block = Self {
            id: turn.id.clone(),
            status: turn.status,
            bytes: turn.output.len(),
            tools: turn.tools.clone(),
            text: String::new(),
            rows: Vec::new(),
        };
        block.wrap(turn.prompt.trim_end_matches('\n'), inner, Row::Prompt);
        // Tools are durable and previews are volatile. Anchor both against the
        // same assistant byte stream, even when the two sockets deliver out of order.
        let mut parts = Vec::new();
        for step in turn.tools.iter().filter(|step| !step.is_worker()) {
            parts.push((step.at, 1, Part::Step(step)));
        }
        for detail in details.rows.iter().filter(|d| d.turn == turn.id) {
            if let Kind::Call(index) | Kind::Result(index) = detail.kind
                && turn
                    .tools
                    .iter()
                    .any(|step| step.index == index && step.is_worker())
            {
                continue;
            }
            if detail.kind == Kind::Thinking || expanded {
                parts.push((detail.at, 0, Part::Detail(detail)));
            }
        }
        parts.sort_by_key(|(at, rank, _)| (*at, *rank));
        let mut start = 0;
        let mut last_thought = None;
        for (at, _, part) in parts {
            if at.offset > turn.output.len() || !turn.output.is_char_boundary(at.offset) {
                continue;
            }
            if at.offset > start {
                block.answer(&turn.output[start..at.offset], inner);
                start = at.offset;
            }
            match part {
                Part::Step(step) => {
                    let tone = match step.status {
                        ToolStatus::Running => Tone::Accent,
                        ToolStatus::Done => Tone::Tool,
                        _ => Tone::Warning,
                    };
                    block.push(&truncate_line(&step.to_string(), inner), Row::Tool(tone));
                }
                Part::Detail(detail) => match detail.kind {
                    Kind::Thinking => {
                        if thinking {
                            block.wrap(detail.text.trim(), inner, Row::Note(Tone::Thinking));
                        } else if last_thought != Some(at) {
                            block.push(
                                &truncate_line("Thinking…", inner),
                                Row::Note(Tone::Thinking),
                            );
                        }
                        last_thought = Some(at);
                    }
                    Kind::Call(_) | Kind::Result(_) => {
                        if matches!(detail.kind, Kind::Call(_)) {
                            block.wrap(
                                &format!("Input   {}", detail.text.trim_end_matches('\n')),
                                inner,
                                Row::Tool(Tone::ToolDetail),
                            );
                        } else {
                            block
                                .push(&truncate_line("Result", inner), Row::Tool(Tone::ToolDetail));
                            block.wrap(
                                detail.text.trim_end_matches('\n'),
                                inner,
                                Row::Tool(Tone::ToolResult),
                            );
                        }
                    }
                },
            }
        }
        block.answer(&turn.output[start..], inner);
        let label = match turn.status {
            Status::Queued => Some((Tone::Muted, " ○ Queued")),
            Status::Cancelled => Some((Tone::Muted, " × Cancelled")),
            Status::Interrupted => Some((Tone::Warning, " ! Interrupted")),
            Status::Running
                if turn.output.is_empty()
                    && block.rows.iter().all(|(_, r)| matches!(r, Row::Prompt)) =>
            {
                Some((Tone::Muted, "   Working…"))
            }
            _ => None,
        };
        if let Some((tone, label)) = label {
            let msg = turn.error.as_ref().map_or_else(
                || label.into(),
                |e| format!("{label} · {}", sanitize_inline(e)),
            );
            block.push(&msg, Row::Status(tone));
        }
        block
    }
    fn push(&mut self, s: &str, role: Row) {
        self.text.push_str(s);
        self.rows.push((self.text.len() as u32, role));
    }
    fn wrap(&mut self, s: &str, width: usize, role: Row) {
        for row in wrap_plain(&safe_text(s), width) {
            self.push(&row, role);
        }
    }
    fn answer(&mut self, s: &str, width: usize) {
        let s = s.trim_end_matches('\n');
        if s.is_empty() {
            return;
        }
        let mut md = Markdown::default();
        for row in wrap_plain(&safe_text(s), width) {
            self.push(&row, Row::Answer(md));
            md.advance(&row);
        }
    }
    fn len(&self) -> usize {
        self.rows.len()
    }
    fn row(&self, i: usize, width: usize) -> Line {
        let start = if i == 0 {
            0
        } else {
            self.rows[i - 1].0 as usize
        };
        let (end, role) = self.rows[i];
        let text = &self.text[start..end as usize];
        let mut line = Line::default();
        match role {
            Row::Prompt => {
                if width >= 8 {
                    line.push(Tone::Rail, " ┃ ");
                }
                line.push(Tone::Prompt, text);
                line.fill(Tone::Prompt, width);
            }
            Row::Status(tone) => line.push(tone, &truncate_line(text, width)),
            Row::Answer(md) => {
                if width >= 8 {
                    line.push(Tone::Text, "   ");
                }
                md.push(&mut line, text, width);
            }
            Row::Tool(tone) => {
                if width >= 8 {
                    line.push(Tone::ToolResult, "   ");
                }
                line.push(tone, text);
                line.fill(Tone::ToolResult, width);
            }
            Row::Note(tone) => {
                if width >= 8 {
                    line.push(Tone::Text, "   ");
                }
                line.push(tone, text);
            }
        }
        line
    }
}
