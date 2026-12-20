//! Reflow changed turns only. Store byte offsets for off-screen rows so a
//! long answer does not allocate padding and styles for the entire history.
use super::markdown::Markdown;
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use super::{ThinkingDisplay, tool_card::ToolDetails};
use crate::detail::{Detail, Details, Kind};
use crate::protocol::{AgentStep, Anchor, Snapshot, Status, ToolStatus, ToolStep, Turn, safe_text};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use unicode_width::UnicodeWidthStr;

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
                let preceding = match *role {
                    Row::Thinking(at) => {
                        toggle_one(&mut self.overrides, &block.id, at);
                        block.rows[..offset]
                            .iter()
                            .rev()
                            .take_while(|(_, prior)| {
                                matches!(*prior, Row::Thinking(previous) if previous == at)
                            })
                            .count()
                    }
                    Row::Tool { index, .. } => {
                        toggle_one(&mut self.tool_overrides, &block.id, index);
                        block.rows[..offset]
                            .iter()
                            .rev()
                            .take_while(|(_, prior)| {
                                matches!(*prior, Row::Tool { index: previous, .. } if previous == index)
                            })
                            .count()
                    }
                    Row::Group { index, .. } => {
                        toggle_one(&mut self.tool_overrides, &block.id, index);
                        block.rows[..offset]
                            .iter()
                            .rev()
                            .take_while(|(_, prior)| {
                                matches!(*prior, Row::Group { index: previous, .. } if previous == index)
                            })
                            .count()
                    }
                    Row::GroupHeader { group, .. } => {
                        let indices = &block.groups[group];
                        let set = self.tool_overrides.entry(block.id.clone()).or_default();
                        let open = !indices
                            .iter()
                            .all(|&index| self.expanded ^ set.contains(&index));
                        for &index in indices {
                            if open != self.expanded {
                                set.insert(index);
                            } else {
                                set.remove(&index);
                            }
                        }
                        0
                    }
                    _ => return false,
                };
                // The clicked block may grow taller than the viewport. Its first
                // row stays at the same transcript offset across this reflow.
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
    GroupHeader {
        group: usize,
        runs: (u32, u32),
    },
    Group {
        index: usize,
        runs: (u32, u32),
        fill: Tone,
    },
    GroupPad {
        fill: Tone,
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
    groups: Vec<Vec<usize>>,
}

enum Part<'a> {
    Step(&'a ToolStep),
    Thinking(&'a str),
    User(&'a str),
}

struct GroupTool<'a> {
    step: &'a ToolStep,
    details: ToolDetails<'a>,
    open: bool,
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
            groups: Vec::new(),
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
        let mut pending: Vec<GroupTool<'_>> = Vec::new();
        for (at, _, part) in parts {
            if at.offset > turn.output.len() || !turn.output.is_char_boundary(at.offset) {
                continue;
            }
            if at.offset > start {
                block.flush_tools(&mut pending, inner);
                block.answer(&turn.output[start..at.offset], inner);
                start = at.offset;
            }
            match part {
                Part::User(text) => {
                    block.flush_tools(&mut pending, inner);
                    block.spacer();
                    block.push("", Row::Prompt);
                    block.wrap(text.trim_end_matches('\n'), inner, Row::Prompt);
                    block.push("", Row::Prompt);
                    last_thought = None;
                }
                Part::Step(step) => {
                    if pending
                        .first()
                        .is_some_and(|group| group.step.at.offset != step.at.offset)
                    {
                        block.flush_tools(&mut pending, inner);
                    }
                    let open = view.expanded
                        ^ view
                            .tool_overrides
                            .get(&turn.id)
                            .is_some_and(|s| s.contains(&step.index));
                    pending.push(GroupTool {
                        step,
                        details: calls.remove(&step.index).unwrap_or_default(),
                        open,
                    });
                    last_thought = None;
                }
                Part::Thinking(text) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    block.flush_tools(&mut pending, inner);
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
        block.flush_tools(&mut pending, inner);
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
    fn flush_tools(&mut self, pending: &mut Vec<GroupTool<'_>>, width: usize) {
        match pending.len() {
            0 => {}
            1 => {
                if let Some(tool) = pending.pop() {
                    self.tool(tool.step, tool.details, tool.open, width);
                }
            }
            _ => {
                self.tool_group(pending, width);
                pending.clear();
            }
        }
    }
    fn tool_group(&mut self, tools: &[GroupTool<'_>], width: usize) {
        self.spacer();
        self.push_group_pad(Tone::ToolResult);
        let group = self.groups.len();
        self.groups
            .push(tools.iter().map(|tool| tool.step.index).collect());
        let header = truncate_line(&group_summary(tools), width);
        let mut line = Line::default();
        if let Some((total, rest)) = header.split_once(" · ") {
            line.push(Tone::Tool, total);
            line.push(Tone::ToolDetail, " · ");
            line.push(Tone::ToolDetail, rest);
        } else {
            line.push(Tone::Tool, &header);
        }
        self.push_group_header(&line, group);
        let (branch_mid, branch_last, cont_mid, cont_last) = match width {
            0 => ("", "", "", ""),
            1 => ("├", "└", "│", " "),
            2..=3 => ("├ ", "└ ", "│ ", "  "),
            _ => ("├─ ", "└─ ", "│  ", "   "),
        };
        for (position, tool) in tools.iter().enumerate() {
            let last = position + 1 == tools.len();
            let branch = if last { branch_last } else { branch_mid };
            let cont = if last { cont_last } else { cont_mid };
            let tone = |preferred: Tone| match tool.step.status {
                ToolStatus::Done => preferred,
                ToolStatus::Running => Tone::ToolPending,
                ToolStatus::Failed | ToolStatus::Stopped => Tone::ToolError,
            };
            let fill = tone(Tone::ToolResult);
            let name = if matches!(tool.step.agent, Some(AgentStep::Delegate)) {
                "delegate"
            } else {
                &tool.step.name
            };
            let available = width.saturating_sub(branch.width());
            let (heading, split) = tool.details.heading(name, tool.step.status, available);
            let split = split.min(heading.len());
            let mut title = Line::default();
            title.push(tone(Tone::ToolDetail), branch);
            if split > 0 {
                title.push(tone(Tone::Tool), &heading[..split]);
                title.push(tone(Tone::ToolDetail), &heading[split..]);
            } else {
                title.push(tone(Tone::ToolDetail), &heading);
            }
            self.push_group_item(&title, tool.step.index, fill);
            if tool.open {
                if let Some(input) = tool.details.input {
                    let input = format!("Input   {}", input.trim_end_matches('\n'));
                    self.group_wrap(
                        cont,
                        &input,
                        tone(Tone::ToolDetail),
                        tone(Tone::ToolDetail),
                        tool.step.index,
                        fill,
                        width,
                    );
                }
                if let Some(result) = tool.details.result {
                    self.group_line(
                        cont,
                        "Result",
                        tone(Tone::ToolDetail),
                        tone(Tone::ToolDetail),
                        tool.step.index,
                        fill,
                        width,
                    );
                    self.group_wrap(
                        cont,
                        result.text.trim_end_matches('\n'),
                        tone(Tone::ToolDetail),
                        tone(Tone::ToolResult),
                        tool.step.index,
                        fill,
                        width,
                    );
                } else if tool.details.input.is_none() && tool.step.status != ToolStatus::Running {
                    self.group_line(
                        cont,
                        "Details unavailable",
                        tone(Tone::ToolDetail),
                        tone(Tone::ToolResult),
                        tool.step.index,
                        fill,
                        width,
                    );
                }
            } else {
                for row in tool.details.summary(name, tool.step.status) {
                    self.group_line(
                        cont,
                        &row,
                        tone(Tone::ToolDetail),
                        tone(Tone::ToolResult),
                        tool.step.index,
                        fill,
                        width,
                    );
                }
            }
        }
        self.push_group_pad(Tone::ToolResult);
    }
    fn add_runs(&mut self, line: &Line) -> (u32, u32) {
        let start = self.runs.len() as u32;
        self.runs
            .extend(line.runs().iter().map(|&(end, tone)| (end as u32, tone)));
        (start, self.runs.len() as u32)
    }
    fn push_group_header(&mut self, line: &Line, group: usize) {
        let runs = self.add_runs(line);
        self.push(&line.text, Row::GroupHeader { group, runs });
    }
    fn push_group_item(&mut self, line: &Line, index: usize, fill: Tone) {
        let runs = self.add_runs(line);
        self.push(&line.text, Row::Group { index, runs, fill });
    }
    fn push_group_pad(&mut self, fill: Tone) {
        self.push("", Row::GroupPad { fill });
    }
    #[allow(clippy::too_many_arguments)]
    fn group_line(
        &mut self,
        prefix: &str,
        body: &str,
        prefix_tone: Tone,
        body_tone: Tone,
        index: usize,
        fill: Tone,
        width: usize,
    ) {
        let available = width.saturating_sub(prefix.width());
        let mut line = Line::default();
        line.push(prefix_tone, prefix);
        line.push(body_tone, &truncate_line(body, available));
        self.push_group_item(&line, index, fill);
    }
    #[allow(clippy::too_many_arguments)]
    fn group_wrap(
        &mut self,
        prefix: &str,
        text: &str,
        prefix_tone: Tone,
        body_tone: Tone,
        index: usize,
        fill: Tone,
        width: usize,
    ) {
        let available = width.saturating_sub(prefix.width());
        let rows = if available == 0 {
            vec![String::new()]
        } else {
            wrap_plain(&safe_text(text), available)
        };
        for row in rows {
            let mut line = Line::default();
            line.push(prefix_tone, prefix);
            line.push(body_tone, &truncate_line(&row, available));
            self.push_group_item(&line, index, fill);
        }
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
        if matches!(
            self.rows.last(),
            Some((
                _,
                Row::Prompt | Row::Tool { .. } | Row::Group { .. } | Row::GroupPad { .. }
            ))
        ) {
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
            Row::GroupHeader { runs, .. } => {
                self.apply_group_runs(&mut line, text, runs, Tone::ToolResult);
                line.fill(Tone::ToolResult, width);
            }
            Row::Group { runs, fill, .. } => {
                self.apply_group_runs(&mut line, text, runs, fill);
                line.fill(fill, width);
            }
            Row::GroupPad { fill } => line.fill(fill, width),
            Row::Space => (),
        }
        line
    }
    fn apply_group_runs(&self, line: &mut Line, text: &str, runs: (u32, u32), rest: Tone) {
        let mut previous = 0;
        for &(end, tone) in &self.runs[runs.0 as usize..runs.1 as usize] {
            let end = (end as usize).min(text.len());
            if end > previous {
                line.push(tone, &text[previous..end]);
            }
            previous = end;
        }
        line.push(rest, &text[previous..]);
    }
}

fn group_summary(tools: &[GroupTool<'_>]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for tool in tools {
        let name = if matches!(tool.step.agent, Some(AgentStep::Delegate)) {
            "delegate"
        } else {
            &tool.step.name
        };
        let category = tool.details.category(name);
        if let Some((_, count)) = counts.iter_mut().find(|(label, _)| *label == category) {
            *count += 1;
        } else {
            counts.push((category, 1));
        }
    }
    counts.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    let mut summary = format!("{} tools", tools.len());
    if counts.len() == 1 {
        summary.push_str(" · ");
        summary.push_str(counts[0].0);
    } else {
        for (label, count) in counts {
            summary.push_str(&format!(" · {count} {label}"));
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Guidance;
    use crate::provider::ThinkingDisplay;

    fn step(index: usize, name: &str, offset: usize, seq: u64, status: ToolStatus) -> ToolStep {
        ToolStep {
            agent: None,
            at: Anchor { offset, seq },
            index,
            name: name.into(),
            status,
        }
    }

    fn call(index: usize, path: &str) -> Detail {
        Detail {
            at: Anchor {
                offset: 0,
                seq: index as u64,
            },
            turn: "t".into(),
            kind: Kind::Call(index),
            preview: None,
            text: format!(r#"{{"path":"{path}"}}"#),
        }
    }

    fn snapshot(output: &str, tools: Vec<ToolStep>, guidance: Vec<Guidance>) -> Snapshot {
        Snapshot {
            choice: None,
            id: "s".into(),
            title: "t".into(),
            seq: 1,
            turns: vec![Turn {
                guidance,
                context_tokens: None,
                boundary: None,
                choice: None,
                id: "t".into(),
                prompt: "inspect".into(),
                output: output.into(),
                status: Status::Completed,
                tools,
                error: None,
            }],
        }
    }

    fn screen(view: &mut Transcript, snapshot: &Snapshot, width: usize) -> Vec<String> {
        let height = view.layout(snapshot, width);
        view.visible(0, height)
            .into_iter()
            .map(|line| line.text)
            .collect()
    }

    #[test]
    fn guidance_and_thinking_break_tool_groups() {
        let mut guided = Transcript::new(ThinkingDisplay::Collapsed);
        let details = vec![
            call(0, "a.txt"),
            call(1, "b.txt"),
            call(2, "c.txt"),
            call(3, "d.txt"),
        ];
        guided.update(false, details.clone());
        let snap = snapshot(
            "",
            vec![
                step(0, "read", 0, 1, ToolStatus::Done),
                step(1, "read", 0, 2, ToolStatus::Done),
                step(2, "read", 0, 3, ToolStatus::Done),
                step(3, "read", 0, 4, ToolStatus::Done),
            ],
            vec![Guidance {
                id: "g".into(),
                prompt: "steer".into(),
                at: Anchor { offset: 0, seq: 3 },
            }],
        );
        let lines = screen(&mut guided, &snap, 60);
        let text = lines.join("\n");
        assert_eq!(text.matches("2 tools · read").count(), 2, "{text}");
        let first = text.find("a.txt").unwrap();
        let steer = text.find("steer").unwrap();
        let second = text.find("c.txt").unwrap();
        assert!(first < steer && steer < second, "{text}");

        let mut thought = Transcript::new(ThinkingDisplay::Collapsed);
        thought.update(
            false,
            details
                .into_iter()
                .chain([Detail {
                    at: Anchor { offset: 0, seq: 3 },
                    turn: "t".into(),
                    kind: Kind::Thinking,
                    preview: None,
                    text: "pause".into(),
                }])
                .collect(),
        );
        let lines = screen(&mut thought, &snap, 60);
        let text = lines.join("\n");
        assert_eq!(text.matches("2 tools · read").count(), 2, "{text}");
        let first = text.find("b.txt").unwrap();
        let pause = text.find("Thinking…").unwrap();
        let second = text.find("c.txt").unwrap();
        assert!(first < pause && pause < second, "{text}");
    }

    #[test]
    fn text_and_offsets_break_tool_groups() {
        let mut view = Transcript::new(ThinkingDisplay::Collapsed);
        view.update(
            false,
            vec![
                call(0, "a.txt"),
                call(1, "b.txt"),
                call(2, "c.txt"),
                call(3, "d.txt"),
            ],
        );
        let snap = snapshot(
            "between",
            vec![
                step(0, "read", 0, 1, ToolStatus::Done),
                step(1, "read", 0, 2, ToolStatus::Done),
                step(2, "read", 7, 3, ToolStatus::Done),
                step(3, "read", 7, 4, ToolStatus::Done),
            ],
            vec![],
        );
        let text = screen(&mut view, &snap, 60).join("\n");
        assert_eq!(text.matches("2 tools · read").count(), 2, "{text}");
        let first = text.find("b.txt").unwrap();
        let answer = text.find("between").unwrap();
        let second = text.find("c.txt").unwrap();
        assert!(first < answer && answer < second, "{text}");
    }

    #[test]
    fn grouped_cards_stay_inside_every_width_with_wide_text() {
        let mut view = Transcript::new(ThinkingDisplay::Collapsed);
        view.update(
            false,
            vec![
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Call(0),
                    preview: None,
                    text: r#"{"path":"目录/很长的中文文件名.txt","start_line":2,"end_line":8}"#
                        .into(),
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Result(0),
                    preview: None,
                    text: "第二行：中文内容很长很长\n第三行".into(),
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Call(1),
                    preview: None,
                    text: r#"{"command":"printf 你好世界"}"#.into(),
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Result(1),
                    preview: None,
                    text: "exit code: 1\nstdout:\n\nstderr:\n错误信息".into(),
                },
            ],
        );
        let snap = snapshot(
            "",
            vec![
                step(0, "read", 0, 1, ToolStatus::Failed),
                step(1, "shell", 0, 2, ToolStatus::Done),
            ],
            vec![],
        );
        for expanded in [false, true] {
            if expanded {
                view.toggle(false);
            }
            for width in 1..=48 {
                let lines = screen(&mut view, &snap, width);
                for line in lines {
                    assert!(line.width() <= width, "{width}: {line:?}");
                    assert!(!line.chars().any(char::is_control), "{width}: {line:?}");
                }
            }
        }
        assert!(screen(&mut view, &snap, 48).join("\n").contains("中文"));
    }
}
