//! Reflow changed turns only. Store byte offsets for off-screen rows so a
//! long answer does not allocate padding and styles for the entire history.
use super::ThinkingDisplay;
use super::markdown::Markdown;
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use crate::detail::{Detail, Details, Kind};
use crate::protocol::{Anchor, Snapshot, Status, ToolStatus, ToolStep, Turn, safe_text};

#[derive(Debug, Default)]
pub(super) struct Transcript {
    session: String,
    seq: u64,
    width: usize,
    turns: Vec<Block>,
    height: usize,
    details: Details,
    pub(super) thinking: bool,
    hide_label: bool,
    pub(super) expanded: bool,
    dirty: bool,
    changed: std::collections::HashSet<String>,
    overrides: std::collections::BTreeMap<String, std::collections::BTreeSet<Anchor>>,
    viewport: Viewport,
}

#[derive(Debug, Default)]
struct Viewport {
    start: usize,
    height: usize,
    padding: usize,
    leading: usize,
}

impl Transcript {
    pub(super) fn new(mode: ThinkingDisplay) -> Self {
        Self {
            thinking: mode == ThinkingDisplay::Expanded,
            hide_label: mode == ThinkingDisplay::Hidden,
            ..Self::default()
        }
    }

    pub(super) fn update(&mut self, reset: bool, rows: Vec<Detail>) {
        if reset {
            self.details = Details::default();
        }
        self.dirty |= reset;
        for row in rows {
            if (row.kind == Kind::Thinking
                && (self.thinking
                    || self
                        .overrides
                        .get(&row.turn)
                        .is_some_and(|a| a.contains(&row.at))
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
        if thinking {
            self.overrides.clear();
        }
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
            if self.session != session.id {
                self.overrides.clear();
            }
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
        let inner = width;
        self.overrides
            .retain(|id, _| session.turns.iter().any(|turn| &turn.id == id));
        self.height = 2; // The version and one blank line scroll with the turns.
        for (index, turn) in session.turns.iter().enumerate() {
            if let Some(cached) = self.turns.get(index) {
                if dirty
                    || self.changed.contains(&turn.id)
                    || cached.id != turn.id
                    || cached.status != turn.status
                    || cached.bytes != turn.output.len()
                    || cached.tools != turn.tools
                {
                    self.turns[index] = Block::new(turn, inner, self);
                }
            } else {
                self.turns.push(Block::new(turn, inner, self));
            }
            self.height += self.turns[index].len() + usize::from(index > 0);
        }
        self.changed.clear();
        self.height
    }

    // The version stays on the first row until it scrolls away. Insert spare
    // rows after it, keeping the most recent reply close to the editor.
    pub(super) fn page(&mut self, start: usize, height: usize, padding: usize) -> Vec<Line> {
        let mut lines = self.visible(start, height);
        let leading = if self.turns.is_empty() {
            0
        } else {
            height - lines.len()
        };
        if leading != 0 {
            lines.splice(2..2, std::iter::repeat_with(Line::default).take(leading));
        }
        self.viewport = Viewport {
            start,
            height,
            padding,
            leading,
        };
        lines
    }
    pub(super) fn click(&mut self, column: usize, row: usize) -> bool {
        let Viewport {
            start,
            height,
            padding,
            leading,
        } = self.viewport;
        if row >= height || column < padding || column >= padding + self.width {
            return false;
        }
        let Some(mut offset) = (start + row).checked_sub(2 + leading) else {
            return false;
        };
        for block in &self.turns {
            if let Some((_, Row::Thinking(at))) = block.rows.get(offset) {
                let overrides = self.overrides.entry(block.id.clone()).or_default();
                if !overrides.insert(*at) {
                    overrides.remove(at);
                }
                self.changed.insert(block.id.clone());
                return true;
            }
            let Some(rest) = offset.checked_sub(block.len() + 1) else {
                return false;
            };
            offset = rest;
        }
        false
    }

    pub(super) fn visible(&self, mut skip: usize, height: usize) -> Vec<Line> {
        let mut lines = Vec::with_capacity(height.min(self.height));
        if skip == 0 && height > 0 {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line(concat!("v", env!("CARGO_PKG_VERSION")), self.width),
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
    Styled { runs: (u32, u32) },
    Thinking(Anchor),
    Space,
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
    runs: Vec<(u32, Tone)>,
}

enum Part<'a> {
    Step(&'a ToolStep),
    Detail(&'a Detail),
}

impl Block {
    fn new(turn: &Turn, inner: usize, view: &Transcript) -> Self {
        let details = &view.details;
        let expanded = view.expanded;
        let mut block = Self {
            id: turn.id.clone(),
            status: turn.status,
            bytes: turn.output.len(),
            tools: turn.tools.clone(),
            text: String::new(),
            rows: Vec::new(),
            runs: Vec::new(),
        };
        block.push("", Row::Prompt);
        block.wrap(turn.prompt.trim_end_matches('\n'), inner, Row::Prompt);
        block.push("", Row::Prompt);
        // Tools are durable and previews are volatile. Anchor both against the
        // same assistant byte stream, even when the two sockets deliver out of order.
        let mut parts = Vec::new();
        for step in turn.visible_tools() {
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
            if (detail.kind == Kind::Thinking && (view.thinking || !view.hide_label))
                || (detail.kind != Kind::Thinking && expanded)
            {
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
                    block.spacer();
                    block.push(&truncate_line(&step.to_string(), inner), Row::Tool(tone));
                }
                Part::Detail(detail) => match detail.kind {
                    Kind::Thinking => {
                        if detail.text.trim().is_empty() {
                            continue;
                        }
                        let open = view.thinking
                            ^ view
                                .overrides
                                .get(&turn.id)
                                .is_some_and(|a| a.contains(&at));
                        if !open && view.hide_label {
                            continue;
                        }
                        if last_thought != Some(at) {
                            block.spacer();
                        } else if matches!(block.rows.last(), Some((_, Row::Space))) {
                            block.rows.pop();
                        }
                        if open {
                            block.wrap(detail.text.trim(), inner, Row::Thinking(at));
                        } else if last_thought != Some(at) {
                            block.push(&truncate_line("Thinking…", inner), Row::Thinking(at));
                        }
                        block.spacer();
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
        // The viewport and turn separator already provide the final blank row.
        if matches!(block.rows.last(), Some((_, Row::Space))) {
            block.rows.pop();
        }
        let label = match turn.status {
            Status::Queued => Some((Tone::Muted, " ○ Queued")),
            Status::Cancelled => Some((Tone::Muted, " × Cancelled")),
            Status::Interrupted => Some((Tone::Warning, " ! Interrupted")),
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
    fn spacer(&mut self) {
        if !matches!(self.rows.last(), Some((_, Row::Space))) {
            self.push("", Row::Space);
        }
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
        if matches!(self.rows.last(), Some((_, Row::Prompt | Row::Tool(_)))) {
            self.spacer();
        }
        let mut md = Markdown::default();
        let text = safe_text(s);
        let source: Vec<_> = text.split('\n').collect();
        let mut lines = source.as_slice();
        while let Some((&raw, rest)) = lines.split_first() {
            // Parse block structure before soft wrapping can split a delimiter.
            if !md.in_code()
                && let Some((used, table)) = Markdown::table(lines, width)
            {
                for line in table {
                    self.push_styled(&line);
                }
                lines = &lines[used..];
                continue;
            }
            for line in md.line(raw, width) {
                self.push_styled(&line);
            }
            lines = rest;
        }
    }
    fn push_styled(&mut self, line: &Line) {
        let start = self.runs.len() as u32;
        if !matches!(line.runs(), [(_, Tone::Text)]) {
            self.runs
                .extend(line.runs().iter().map(|&(end, tone)| (end as u32, tone)));
        }
        self.push(
            &line.text,
            Row::Styled {
                runs: (start, self.runs.len() as u32),
            },
        );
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
                line.push(Tone::Prompt, text);
                line.fill(Tone::Prompt, width);
            }
            Row::Status(tone) => line.push(tone, &truncate_line(text, width)),
            Row::Styled { runs } => {
                let mut previous = 0;
                for &(end, tone) in &self.runs[runs.0 as usize..runs.1 as usize] {
                    let end = end as usize;
                    line.push(tone, &text[previous..end]);
                    previous = end;
                }
                line.push(Tone::Text, &text[previous..]);
            }
            Row::Tool(tone) => {
                line.push(tone, text);
                line.fill(Tone::ToolResult, width);
            }
            Row::Thinking(_) => line.push(Tone::Thinking, text),
            Row::Space => (),
        }
        line
    }
}
