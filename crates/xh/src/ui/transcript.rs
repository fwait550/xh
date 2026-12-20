//! Reflow changed turns only. Store byte offsets for off-screen rows so a
//! long answer does not allocate padding and styles for the entire history.
use super::markdown::Markdown;
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use super::{ThinkingDisplay, tool_card::ToolDetails};
use crate::detail::{Detail, Details, Kind};
use crate::protocol::{AgentStep, Anchor, Snapshot, Status, ToolStatus, ToolStep, Turn, safe_text};
use std::collections::{BTreeMap, BTreeSet, HashMap};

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
    overrides: BTreeMap<String, BTreeSet<Anchor>>,
    tool_overrides: BTreeMap<String, BTreeSet<usize>>,
    viewport: Viewport,
    pub(super) clicked_start: Option<usize>,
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
            // A folded label does not change for every streamed token. Tool
            // fields, including a late result on an otherwise unchanged turn,
            // can affect the collapsed preview as well as the expanded one.
            let visible = row.kind != Kind::Thinking
                || self.thinking
                || self.overrides.contains_key(&row.turn)
                || (!self.hide_label
                    && self.details.rows.back().is_none_or(|prev| {
                        prev.at != row.at
                            || prev.turn != row.turn
                            || prev.kind != row.kind
                            || prev.text.trim().is_empty()
                    }));
            if visible {
                self.changed.insert(row.turn.clone());
            }
            let discarded = self.details.push(row);
            self.dirty |= discarded;
        }
    }
    // Enrich only the local picker. A raw command, a file body and the
    // provider's tool arguments never belong in the saved tree.
    pub(super) fn annotate(&self, nodes: &mut [crate::protocol::Node]) {
        let mut live: HashMap<String, ToolDetails<'_>> = HashMap::new();
        for d in &self.details.rows {
            match d.kind {
                Kind::Call(i) => {
                    live.entry(format!("{}:t{i}", d.turn)).or_default().input = Some(&d.text)
                }
                Kind::Result(i) => {
                    live.entry(format!("{}:t{i}", d.turn)).or_default().result = Some(d)
                }
                Kind::Thinking => (),
            }
        }
        for node in nodes.iter_mut().filter(|node| node.kind == "tool") {
            if let Some((name, state)) = node.label.split_once(" · ") {
                let status = match state {
                    "done" => ToolStatus::Done,
                    "failed" => ToolStatus::Failed,
                    "stopped" => ToolStatus::Stopped,
                    "running" => ToolStatus::Running,
                    _ => continue,
                };
                node.label = live
                    .remove(&node.id)
                    .unwrap_or_default()
                    .heading(name, status, 256)
                    .0;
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
            self.overrides.clear();
            &mut self.thinking
        } else {
            self.tool_overrides.clear();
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
                self.tool_overrides.clear();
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
        self.tool_overrides
            .retain(|id, _| session.turns.iter().any(|turn| &turn.id == id));
        self.height = 2; // The version and one blank line scroll with the turns.
        for (index, turn) in session.turns.iter().enumerate() {
            if let Some(cached) = self.turns.get(index) {
                if dirty
                    || self.changed.contains(&turn.id)
                    || cached.id != turn.id
                    || cached.status != turn.status
                    || cached.guidance != turn.guidance.len()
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
            if let Some((_, role)) = block.rows.get(offset) {
                match *role {
                    Row::Thinking(at) => toggle_one(&mut self.overrides, &block.id, at),
                    Row::Tool { index, .. } => {
                        toggle_one(&mut self.tool_overrides, &block.id, index)
                    }
                    _ => return false,
                }
                // The clicked block may grow taller than the viewport. Its first
                // row stays at the same transcript offset across this reflow.
                let preceding = block.rows[..offset]
                    .iter()
                    .rev()
                    .take_while(|(_, prior)| match (*role, *prior) {
                        (Row::Thinking(a), Row::Thinking(b)) => a == b,
                        (Row::Tool { index: a, .. }, Row::Tool { index: b, .. }) => a == b,
                        _ => false,
                    })
                    .count();
                self.clicked_start = Some(start + row - leading - preceding);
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

fn toggle_one<T: Copy + Ord>(map: &mut BTreeMap<String, BTreeSet<T>>, turn: &str, key: T) {
    let set = map.entry(turn.to_owned()).or_default();
    if !set.insert(key) {
        set.remove(&key);
    }
}

#[derive(Debug, Clone, Copy)]
enum Row {
    Prompt,
    Styled {
        runs: (u32, u32),
    },
    Thinking(Anchor),
    Space,
    Tool {
        index: usize,
        tone: Tone,
        split: u32,
    },
    Status(Tone),
}

#[derive(Debug)]
struct Block {
    id: String,
    status: Status,
    bytes: usize,
    tools: Vec<ToolStep>,
    guidance: usize,
    text: String,
    rows: Vec<(u32, Row)>,
    runs: Vec<(u32, Tone)>,
}

enum Part<'a> {
    Step(&'a ToolStep),
    Thinking(&'a str),
    User(&'a str),
}

impl Block {
    fn new(turn: &Turn, inner: usize, view: &Transcript) -> Self {
        let details = &view.details;
        let mut calls: BTreeMap<usize, ToolDetails<'_>> = BTreeMap::new();
        let mut block = Self {
            id: turn.id.clone(),
            status: turn.status,
            bytes: turn.output.len(),
            tools: turn.tools.clone(),
            guidance: turn.guidance.len(),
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
        for input in &turn.guidance {
            parts.push((input.at, 1, Part::User(&input.prompt)));
        }
        for step in turn.visible_tools() {
            parts.push((step.at, 1, Part::Step(step)));
        }
        for detail in details.rows.iter().filter(|d| d.turn == turn.id) {
            match detail.kind {
                Kind::Call(index) => calls.entry(index).or_default().input = Some(&detail.text),
                Kind::Result(index) => calls.entry(index).or_default().result = Some(detail),
                Kind::Thinking if view.thinking || !view.hide_label => {
                    parts.push((detail.at, 0, Part::Thinking(&detail.text)))
                }
                Kind::Thinking => (),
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
                Part::User(text) => {
                    block.spacer();
                    block.push("", Row::Prompt);
                    block.wrap(text.trim_end_matches('\n'), inner, Row::Prompt);
                    block.push("", Row::Prompt);
                    last_thought = None;
                }
                Part::Step(step) => {
                    let open = view.expanded
                        ^ view
                            .tool_overrides
                            .get(&turn.id)
                            .is_some_and(|s| s.contains(&step.index));
                    block.tool(
                        step,
                        calls.remove(&step.index).unwrap_or_default(),
                        open,
                        inner,
                    );
                    last_thought = None;
                }
                Part::Thinking(text) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let continued =
                        last_thought.is_some_and(|prev: Anchor| prev.offset == at.offset);
                    let key = last_thought
                        .filter(|prev| prev.offset == at.offset)
                        .unwrap_or(at);
                    let open = view.thinking
                        ^ view
                            .overrides
                            .get(&turn.id)
                            .is_some_and(|a| a.contains(&key));
                    if !open && (view.hide_label || continued) {
                        continue;
                    }
                    if continued && matches!(block.rows.last(), Some((_, Row::Space))) {
                        block.rows.pop();
                    } else {
                        block.spacer();
                    }
                    if open {
                        block.wrap(text.trim(), inner, Row::Thinking(key));
                    } else {
                        block.push(&truncate_line("Thinking…", inner), Row::Thinking(key));
                    }
                    block.spacer();
                    last_thought = Some(key);
                }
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
            Status::Interrupted => Some((Tone::Error, " ! Interrupted")),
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
    fn tool(&mut self, step: &ToolStep, details: ToolDetails<'_>, open: bool, width: usize) {
        let name = if matches!(step.agent, Some(AgentStep::Delegate)) {
            "delegate"
        } else {
            &step.name
        };
        let (heading, split) = details.heading(name, step.status, width);
        let role = |tone, split| Row::Tool {
            index: step.index,
            split: if step.status == ToolStatus::Done {
                split as u32
            } else {
                0
            },
            tone: match step.status {
                ToolStatus::Done => tone,
                ToolStatus::Running => Tone::ToolPending,
                ToolStatus::Failed | ToolStatus::Stopped => Tone::ToolError,
            },
        };
        let output = role(Tone::ToolResult, 0);
        self.spacer();
        self.push("", output);
        self.push(&heading, role(Tone::Tool, split));
        if open {
            self.push("", output);
            if let Some(input) = details.input {
                self.wrap(
                    &format!("Input   {}", input.trim_end_matches('\n')),
                    width,
                    role(Tone::ToolDetail, 0),
                );
            }
            if let Some(result) = details.result {
                self.push(&truncate_line("Result", width), role(Tone::ToolDetail, 0));
                self.wrap(result.text.trim_end_matches('\n'), width, output);
            } else if details.input.is_none() && step.status != ToolStatus::Running {
                self.push(&truncate_line("Details unavailable", width), output);
            }
        } else {
            let preview = details.summary(name, step.status);
            if !preview.is_empty() {
                self.push("", output);
            }
            for line in preview {
                self.push(&truncate_line(&line, width), output);
            }
        }
        self.push("", output);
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
        if matches!(self.rows.last(), Some((_, Row::Prompt | Row::Tool { .. }))) {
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
            Row::Tool { tone, split, .. } => {
                if split != 0 {
                    line.push(tone, &text[..split as usize]);
                    line.push(Tone::ToolDetail, &text[split as usize..]);
                } else {
                    line.push(tone, text);
                }
                line.fill(
                    if matches!(tone, Tone::ToolPending | Tone::ToolError) {
                        tone
                    } else {
                        Tone::ToolResult
                    },
                    width,
                );
            }
            Row::Thinking(_) => line.push(Tone::Thinking, text),
            Row::Space => (),
        }
        line
    }
}
