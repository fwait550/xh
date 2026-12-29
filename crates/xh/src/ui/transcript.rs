//! Reflow changed turns only. Store byte offsets for off-screen rows so a
//! long answer does not allocate padding and styles for the entire history.
mod activity;
mod summary;
use super::markdown::Markdown;
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use super::{ThinkingDisplay, tool_card::ToolDetails};
use crate::detail::{Detail, Details, Kind, Preview};
use crate::protocol::{Anchor, Snapshot, Status, ToolStatus, ToolStep, Turn, safe_text};
use activity::{Clock, Footer, Item, Target};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Default)]
pub(super) struct Transcript {
    session: String,
    seq: u64,
    width: usize,
    turns: Vec<Block>,
    height: usize,
    details: Details,
    summaries: summary::Summaries,
    picture_layout: super::pictures::Layout,
    pub(super) thinking: bool,
    hide_label: bool,
    pub(super) expanded: bool,
    dirty: bool,
    changed: std::collections::HashSet<String>,
    overrides: BTreeMap<String, BTreeSet<Anchor>>,
    tool_overrides: BTreeMap<String, BTreeSet<usize>>,
    folded: BTreeMap<String, BTreeSet<usize>>,
    viewport: Viewport,
    pub(super) clicked_start: Option<usize>,
    pub(super) prepended: usize,
    focus_requests: Vec<(String, Kind)>,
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
            self.focus_requests.clear();
        }
        self.dirty |= reset;
        for row in rows {
            // A folded label does not change for every streamed token. Tool
            // fields, including a late result on an otherwise unchanged turn,
            // can affect the collapsed preview as well as the expanded one.
            let visible = row.kind != Kind::Thinking
                || row.elapsed_ms.is_some()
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

    // A focus reply replaces the preview rows for the requested kind so a
    // refetched truncated group does not leave stale copies behind.
    pub(super) fn update_replace(&mut self, rows: Vec<Detail>) {
        if rows.is_empty() {
            return;
        }
        let mut previous = std::mem::take(&mut self.details);
        self.changed.extend(rows.iter().map(|row| row.turn.clone()));
        previous.rows.retain(|old| {
            !rows
                .iter()
                .any(|row| old.turn == row.turn && old.kind == row.kind)
        });
        for row in previous.rows.into_iter().chain(rows) {
            self.dirty |= self.details.push(row);
        }
    }

    pub(super) fn merge_history(&mut self, turns: &[Turn], rows: Vec<Detail>) {
        if rows.is_empty() {
            return;
        }
        let turn_rank: HashMap<&str, usize> = turns
            .iter()
            .enumerate()
            .map(|(idx, turn)| (turn.id.as_str(), idx))
            .collect();
        let previous = std::mem::take(&mut self.details);
        let existing: Vec<Detail> = previous.rows.into_iter().collect();
        let mut combined: Vec<(usize, usize, Detail)> =
            Vec::with_capacity(existing.len() + rows.len());
        for (seq, row) in rows.into_iter().enumerate() {
            let duplicate = existing.iter().any(|old| {
                old.turn == row.turn
                    && old.kind == row.kind
                    && (!matches!(row.kind, Kind::Thinking) || old.at == row.at)
            });
            if !duplicate {
                self.changed.insert(row.turn.clone());
                let rank = turn_rank
                    .get(row.turn.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                combined.push((rank, seq, row));
            }
        }
        let offset = combined.len();
        for (seq, row) in existing.into_iter().enumerate() {
            let rank = turn_rank
                .get(row.turn.as_str())
                .copied()
                .unwrap_or(usize::MAX);
            combined.push((rank, offset + seq, row));
        }
        combined.sort_by(|(ra, sa, a), (rb, sb, b)| {
            ra.cmp(rb)
                .then_with(|| a.at.cmp(&b.at))
                .then_with(|| kind_order(&a.kind).cmp(&kind_order(&b.kind)))
                .then_with(|| sa.cmp(sb))
        });
        for (_, _, row) in combined {
            self.dirty |= self.details.push(row);
        }
    }

    #[cfg(test)]
    pub(super) fn has_details(&self, turn: &str) -> bool {
        self.details.rows.iter().any(|row| row.turn == turn)
    }

    pub(super) fn turn_needs_details(&self, turn: &Turn) -> bool {
        let mut has_any = false;
        let mut calls = BTreeSet::new();
        let mut results = BTreeSet::new();
        for row in &self.details.rows {
            if row.turn != turn.id {
                continue;
            }
            has_any = true;
            match row.kind {
                Kind::Call(index) => {
                    calls.insert(index);
                }
                Kind::Result(index) => {
                    results.insert(index);
                }
                Kind::Thinking => (),
            }
        }
        let mut has_tools = false;
        for step in turn.visible_tools() {
            has_tools = true;
            if !calls.contains(&step.index) {
                return true;
            }
            if matches!(step.status, ToolStatus::Done | ToolStatus::Failed)
                && !results.contains(&step.index)
            {
                return true;
            }
        }
        !has_tools && !has_any
    }

    pub(super) fn drop_focus_requests(&mut self) {
        self.focus_requests.clear();
    }

    pub(super) fn take_focus_request(
        &mut self,
        valid: impl Fn(&str) -> bool,
    ) -> Option<(String, Kind)> {
        while !self.focus_requests.is_empty() {
            let (turn, kind) = self.focus_requests.remove(0);
            if valid(&turn) {
                return Some((turn, kind));
            }
        }
        None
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
        if *visible {
            self.folded.clear();
        }
        *visible
    }
    pub(super) fn set_thinking_display(&mut self, mode: ThinkingDisplay) {
        let thinking = mode == ThinkingDisplay::Expanded;
        let hide_label = mode == ThinkingDisplay::Hidden;
        if self.thinking == thinking && self.hide_label == hide_label {
            return;
        }
        self.thinking = thinking;
        self.hide_label = hide_label;
        self.dirty = true;
    }

    /// Compare the latest activity with the actual output boundary. A prior
    /// thought or a partial answer before steering must not label a new request.
    pub(super) fn activity_label(&self, turn: &Turn) -> &'static str {
        let input = turn.guidance.last().map(|g| g.at);
        let tool = turn
            .tools
            .iter()
            .rev()
            .find(|s| !s.is_worker())
            .map(|s| s.at);
        let boundary = input.max(tool);
        if self.details.rows.back().is_some_and(|row| {
            row.turn == turn.id
                && row.kind == Kind::Thinking
                && row.elapsed_ms.is_none()
                && row.at.offset == turn.output.len()
                && boundary.is_none_or(|at| row.at > at)
        }) {
            return "Thinking";
        }
        // Keep Running between consecutive calls until the model produces
        // something new, including while waiting for a background report.
        if turn
            .visible_tools()
            .any(|s| s.status == ToolStatus::Running)
        {
            return "Running";
        }
        if turn.output.len() > boundary.map_or(0, |at| at.offset) {
            "Generating"
        } else if tool > input {
            "Running"
        } else {
            "Working"
        }
    }

    pub(super) fn ticking(&self) -> bool {
        self.turns.iter().any(|b| {
            b.status == Status::Running && b.footers.values().any(|footer| footer.running())
        })
    }

    pub(super) fn set_picture_layout(&mut self, layout: super::pictures::Layout) {
        if self.picture_layout == layout {
            return;
        }
        self.picture_layout = layout;
        // The composer can change height on each keystroke. Only turns with a
        // decoded image need new rows when the space below them changes.
        for row in &self.details.rows {
            if matches!(
                row.preview,
                Some(Preview::Image {
                    raster: Some(_),
                    ..
                })
            ) {
                self.changed.insert(row.turn.clone());
            }
        }
    }

    pub(super) fn layout(&mut self, session: &Snapshot, width: usize) -> usize {
        if self.width != width || self.session != session.id {
            self.width = width;
            if self.session != session.id {
                self.overrides.clear();
                self.tool_overrides.clear();
                self.folded.clear();
                self.focus_requests.clear();
            }
            self.session.clone_from(&session.id);
            self.turns.clear();
        } else if !self.dirty
            && self.changed.is_empty()
            && self.seq == session.seq
            && self.turns.len() == session.turns.len()
        {
            return self.height;
        }
        let dirty = std::mem::take(&mut self.dirty);
        self.seq = session.seq;
        let prepend = self
            .turns
            .first()
            .and_then(|first| session.turns.iter().position(|turn| turn.id == first.id))
            .unwrap_or(0);
        // The actor appends text and advances statuses. Existing prompts and
        // completed turns cannot change. A full session window drops its head.
        if let Some(first) = session.turns.first() {
            let dropped = self
                .turns
                .iter()
                .take_while(|t| {
                    t.id != first.id && !session.turns.iter().any(|turn| turn.id == t.id)
                })
                .count();
            self.turns.drain(..dropped);
        }
        self.turns.truncate(session.turns.len() - prepend);
        // History paging does not advance the live sequence. Put the new blocks
        // ahead of the cached suffix without reflowing existing answers.
        if prepend != 0 {
            for turn in &session.turns[..prepend] {
                let block = Block::new(turn, width, self);
                self.prepended = self.prepended.saturating_add(block.len() + 1);
                self.turns.push(block);
            }
            self.turns.rotate_right(prepend);
        }
        self.overrides
            .retain(|id, _| session.turns.iter().any(|turn| &turn.id == id));
        self.tool_overrides
            .retain(|id, _| session.turns.iter().any(|turn| &turn.id == id));
        self.folded
            .retain(|id, _| session.turns.iter().any(|turn| &turn.id == id));
        self.height = 2; // The version and one blank line scroll with the turns.
        for (index, turn) in session.turns.iter().enumerate() {
            if let Some(cached) = self.turns.get(index) {
                if index >= prepend
                    && (dirty || self.changed.contains(&turn.id) || !cached.matches(turn))
                {
                    self.turns[index] = Block::new(turn, width, self);
                }
            } else {
                self.turns.push(Block::new(turn, width, self));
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

    // Map only laid-out content. On a short page the gap inserted after the
    // two header rows has no corresponding transcript rows.
    pub(super) fn selection_view(
        &self,
        max_scroll: usize,
        prepended: usize,
    ) -> Option<super::selection::Viewport> {
        let Viewport {
            start,
            height,
            padding,
            leading,
        } = self.viewport;
        let header = if leading == 0 { 0 } else { 2 };
        let top = header + leading;
        if self.turns.is_empty() || top >= height {
            return None;
        }
        Some(super::selection::Viewport {
            start: start + header,
            top,
            bottom: height - 1,
            padding,
            can_scroll_up: start > 0,
            can_scroll_down: start < max_scroll,
            prepended,
        })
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
                if let Row::Summary(index) = *role {
                    let Some(previous) = self.summaries.toggle(index, &block.id) else {
                        return false;
                    };
                    self.changed.insert(previous);
                    self.changed.insert(block.id.clone());
                    self.clicked_start = Some(start + row - leading);
                    return true;
                }
                let Row::Activity { target, .. } = *role else {
                    return false;
                };
                let request = match target {
                    Target::Thought(at) => {
                        let open = self.thinking
                            ^ self
                                .overrides
                                .get(&block.id)
                                .is_some_and(|set| set.contains(&at));
                        let missing = !self
                            .details
                            .rows
                            .iter()
                            .any(|row| row.turn == block.id && row.kind == Kind::Thinking);
                        (!open && missing).then_some(Kind::Thinking)
                    }
                    Target::Tool(index) | Target::Group(index) => {
                        let open = match target {
                            Target::Tool(_) => {
                                self.expanded
                                    ^ self
                                        .tool_overrides
                                        .get(&block.id)
                                        .is_some_and(|set| set.contains(&index))
                            }
                            Target::Group(_) => !self
                                .folded
                                .get(&block.id)
                                .is_some_and(|set| set.contains(&index)),
                            Target::Thought(_) => unreachable!(),
                        };
                        let status = block
                            .tools
                            .iter()
                            .find(|step| step.index == index)
                            .map_or(ToolStatus::Done, |step| step.status);
                        (!open && self.tool_needs_details(&block.id, status, index))
                            .then_some(Kind::Call(index))
                    }
                };
                match target {
                    Target::Thought(at) => toggle_one(&mut self.overrides, &block.id, at),
                    Target::Tool(index) => toggle_one(&mut self.tool_overrides, &block.id, index),
                    Target::Group(index) => toggle_one(&mut self.folded, &block.id, index),
                }
                if let Some(kind) = request
                    && !self
                        .focus_requests
                        .iter()
                        .any(|(turn, wanted)| turn == &block.id && wanted == &kind)
                {
                    self.focus_requests.push((block.id.clone(), kind));
                }
                let preceding = block.rows[..offset].iter().rev().take_while(|(_,prior)|matches!(*prior,Row::Activity{target:previous,..} if previous==target)).count();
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

    fn tool_needs_details(&self, turn: &str, status: ToolStatus, index: usize) -> bool {
        let mut call = false;
        let mut result = false;
        let mut truncated = false;
        for row in &self.details.rows {
            if row.turn != turn {
                continue;
            }
            match row.kind {
                Kind::Call(at) if at == index => {
                    call = true;
                    truncated |= row_truncated(row);
                }
                Kind::Result(at) if at == index => {
                    result = true;
                    truncated |= row_truncated(row);
                }
                _ => (),
            }
        }
        !(call && (result || status == ToolStatus::Running)) || truncated
    }

    #[cfg(test)]
    pub(super) fn first_buffer(&self) -> *const u8 {
        self.turns[0].text.as_ptr()
    }
}

fn kind_order(kind: &Kind) -> (usize, u8) {
    match *kind {
        Kind::Thinking => (0, 0),
        Kind::Call(index) => (index, 1),
        Kind::Result(index) => (index, 2),
    }
}

fn row_truncated(row: &Detail) -> bool {
    row.preview.as_ref().is_some_and(preview_truncated)
}

fn preview_truncated(preview: &Preview) -> bool {
    match preview {
        Preview::Search { truncated, .. } => *truncated,
        Preview::Batch { files } => files.iter().any(preview_truncated),
        Preview::Write {
            diff: Some(diff), ..
        } => diff.truncated,
        _ => false,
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
    Prompt(Option<u32>),
    Styled {
        runs: (u32, u32),
        continuation: Option<u32>,
    },
    Space,
    Summary(usize),
    Activity {
        target: Target,
        runs: (u32, u32),
        fill: Option<Tone>,
    },
    Status(Tone),
}

#[derive(Debug)]
struct Block {
    id: String,
    status: Status,
    steering: bool,
    bytes: usize,
    tools: Vec<ToolStep>,
    guidance: usize,
    text: String,
    rows: Vec<(u32, Row)>,
    runs: Vec<(u32, Tone)>,
    footers: BTreeMap<usize, Footer>,
    pictures: BTreeMap<usize, Vec<super::pictures::Picture>>,
}

enum Part<'a> {
    Step(&'a ToolStep),
    Thinking(&'a Detail),
    User(&'a str),
}

impl Block {
    fn matches(&self, turn: &Turn) -> bool {
        self.id == turn.id
            && self.status == turn.status
            && self.steering == turn.steering
            && self.guidance == turn.guidance.len()
            && self.bytes == turn.output.len()
            && self.tools == turn.tools
    }

    fn new(turn: &Turn, inner: usize, view: &Transcript) -> Self {
        let details = &view.details;
        let mut calls: BTreeMap<usize, (Option<&Detail>, Option<&Detail>)> = BTreeMap::new();
        let mut block = Self {
            id: turn.id.clone(),
            status: turn.status,
            steering: turn.steering,
            bytes: turn.output.len(),
            tools: turn.tools.clone(),
            guidance: turn.guidance.len(),
            text: String::new(),
            rows: Vec::new(),
            runs: Vec::new(),
            footers: BTreeMap::new(),
            pictures: BTreeMap::new(),
        };
        block.push("", Row::Prompt(None));
        if let Some(agent) = &turn.agent {
            block.prompt(&format!("@{agent} · {}", turn.prompt), inner);
        } else {
            block.prompt(&turn.prompt, inner);
        }
        block.push("", Row::Prompt(None));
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
                Kind::Call(index) => calls.entry(index).or_default().0 = Some(detail),
                Kind::Result(index) => calls.entry(index).or_default().1 = Some(detail),
                Kind::Thinking if view.thinking || !view.hide_label => {
                    parts.push((detail.at, 0, Part::Thinking(detail)))
                }
                Kind::Thinking => (),
            }
        }
        parts.sort_by_key(|(at, rank, _)| (*at, *rank));
        let mut start = 0;
        let mut pending = Vec::new();
        for (at, _, part) in parts {
            if at.offset > turn.output.len() || !turn.output.is_char_boundary(at.offset) {
                continue;
            }
            if at.offset > start {
                block.flush_activity(&mut pending, inner, view);
                block.answer(&turn.output[start..at.offset], inner);
                start = at.offset;
            }
            match part {
                Part::User(text) => {
                    block.flush_activity(&mut pending, inner, view);
                    block.spacer();
                    block.push("", Row::Prompt(None));
                    block.prompt(text, inner);
                    block.push("", Row::Prompt(None));
                }
                Part::Step(step) => {
                    let (call, result) = calls.remove(&step.index).unwrap_or_default();
                    let live = step.status == ToolStatus::Running;
                    let clock = result
                        .filter(|r| !matches!(r.preview, Some(crate::detail::Preview::Background)))
                        .or(call)
                        .and_then(|detail| Clock::of(detail, live));
                    pending.push(Item::Tool {
                        step,
                        details: ToolDetails {
                            input: call.map(|d| d.text.as_str()),
                            result,
                        },
                        clock,
                    });
                }
                Part::Thinking(detail) => {
                    let clock = Clock::of(
                        detail,
                        turn.status == Status::Running && detail.elapsed_ms.is_none(),
                    );
                    if let Some(Item::Thought {
                        text, clock: prior, ..
                    }) = pending.last_mut()
                    {
                        text.to_mut().push_str(&detail.text);
                        if let Some(next) = clock {
                            *prior = Some(prior.map_or(next, |prev| prev.combine(next)));
                        }
                    } else if !detail.text.trim().is_empty() {
                        pending.push(Item::Thought {
                            at,
                            text: std::borrow::Cow::Borrowed(&detail.text),
                            clock,
                        });
                    }
                }
            }
        }
        block.flush_activity(&mut pending, inner, view);
        block.answer(&turn.output[start..], inner);
        // The viewport and turn separator already provide the final blank row.
        if matches!(block.rows.last(), Some((_, Row::Space))) {
            block.rows.pop();
        }
        let label = match turn.status {
            Status::Queued if turn.steering => Some((Tone::Working, " ↳ Steering")),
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
        view.summaries.append(&mut block, inner);
        block
    }
    fn add_runs(&mut self, line: &Line) -> (u32, u32) {
        let start = self.runs.len() as u32;
        self.runs
            .extend(line.runs().iter().map(|&(end, tone)| (end as u32, tone)));
        (start, self.runs.len() as u32)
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
    fn prompt(&mut self, s: &str, width: usize) {
        let text = safe_text(s.trim_end_matches('\n')).replace('\t', "    ");
        for row in super::text::wrap_line(&Line::new(Tone::Prompt, text), width) {
            self.push(&row.text, Row::Prompt(row.continuation));
        }
    }
    fn answer(&mut self, s: &str, width: usize) {
        let s = s.trim_end_matches('\n');
        if s.is_empty() {
            return;
        }
        if matches!(
            self.rows.last(),
            Some((_, Row::Prompt(_) | Row::Activity { .. }))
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
                continuation: line.continuation,
            },
        );
        self.remember_pictures(line);
    }
    fn remember_pictures(&mut self, line: &Line) {
        if !line.pictures.is_empty() {
            self.pictures
                .insert(self.rows.len() - 1, line.pictures.clone());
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
            Row::Prompt(continuation) => {
                line.continuation = continuation;
                line.push(Tone::Prompt, text);
                line.fill(Tone::Prompt, width);
            }
            Row::Status(tone) => line.push(tone, &truncate_line(text, width)),
            Row::Summary(_) => line.push(Tone::Accent, text),
            Row::Styled { runs, continuation } => {
                line.continuation = continuation;
                let mut previous = 0;
                for &(end, tone) in &self.runs[runs.0 as usize..runs.1 as usize] {
                    let end = end as usize;
                    line.push(tone, &text[previous..end]);
                    previous = end;
                }
                line.push(Tone::Text, &text[previous..]);
            }
            Row::Activity { runs, fill, .. } => {
                self.apply_group_runs(&mut line, text, runs, fill.unwrap_or(Tone::Text));
                if let Some(tone) = fill {
                    line.fill(tone, width);
                }
                if let Some(footer) = self.footers.get(&i).copied()
                    && let Some((tone, label)) = footer.label()
                {
                    line.right_priority(tone, &label, width);
                }
            }
            Row::Space => (),
        }
        if let Some(pictures) = self.pictures.get(&i) {
            line.pictures.clone_from(pictures);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Guidance;
    use crate::provider::ThinkingDisplay;
    use unicode_width::UnicodeWidthStr;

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
            started_ms: None,
            elapsed_ms: None,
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
                max_requests: None,
                stats: None,
                id: "t".into(),
                agent: None,
                prompt: "inspect".into(),
                output: output.into(),
                status: Status::Completed,
                steering: false,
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
    fn summary_rows_load_lazily_reflow_and_ignore_late_replies() {
        use crate::protocol::{CompactionKind, CompactionMarker};
        let mut view = Transcript::new(ThinkingDisplay::Collapsed);
        let snap = snapshot("retained answer", vec![], vec![]);
        let marker = |id: &str| CompactionMarker {
            id: id.to_owned(),
            turn: snap.turns[0].id.clone(),
            kind: CompactionKind::Rolling,
            covered_steps: Some(2),
            covered_turns: None,
            before_tokens: Some(32_000),
            after_tokens: Some(9_000),
        };
        view.summaries(vec![marker("one"), marker("two")]);
        let click = |view: &mut Transcript, n| {
            let height = view.layout(&snap, 90);
            let page = view.page(0, height + 4, 1);
            let row = page
                .iter()
                .enumerate()
                .filter(|(_, line)| line.text.contains("Context compacted"))
                .nth(n)
                .unwrap();
            assert!(row.1.text.contains("2 steps") && row.1.text.contains("tokens (−72%)"));
            assert!(view.click(7, row.0));
        };
        assert_eq!(view.take_summary(), None);
        click(&mut view, 0);
        assert_eq!(view.take_summary().as_deref(), Some("one"));
        assert_eq!(view.take_summary(), None);
        click(&mut view, 1);
        assert_eq!(view.take_summary().as_deref(), Some("two"));
        view.finish_summary("one", Some("stale".into()));
        view.finish_summary("two", None);
        assert!(screen(&mut view, &snap, 90).join("\n").contains("retry"));
        click(&mut view, 1);
        assert_eq!(view.take_summary().as_deref(), Some("two"));
        view.finish_summary("two", Some("摘要内容\nsecond line\n\x1b[31mplain".into()));
        let text = screen(&mut view, &snap, 28).join("\n");
        assert!(
            text.contains("摘要内容\nsecond line") && text.contains("retained answer"),
            "{text}"
        );
        assert!(!text.contains("stale") && !text.contains('\x1b'));
        click(&mut view, 1);
        assert!(!screen(&mut view, &snap, 90).join("\n").contains("摘要内容"));
        click(&mut view, 1);
        assert!(view.take_summary().is_none());
        assert!(screen(&mut view, &snap, 90).join("\n").contains("摘要内容"));
        view.summaries(vec![]);
        assert!(!screen(&mut view, &snap, 90).join("\n").contains("摘要内容"));
    }

    #[test]
    fn paging_and_focused_details_preserve_unaffected_blocks() {
        let mut view = Transcript::new(ThinkingDisplay::Collapsed);
        let mut snap = snapshot(&"a long answer\n".repeat(64), vec![], vec![]);
        let initial = view.layout(&snap, 32);
        let original = view.first_buffer();
        let mut older = snapshot("old", vec![step(0, "read", 0, 1, ToolStatus::Done)], vec![])
            .turns
            .remove(0);
        older.id = "older".into();
        snap.turns.insert(0, older);
        let height = view.layout(&snap, 32);
        assert_eq!(height - initial, view.prepended);
        assert_eq!(view.turns[1].text.as_ptr(), original);
        let mut detail = call(0, "old.txt");
        detail.turn = "older".into();
        view.merge_history(&snap.turns, vec![detail.clone()]);
        let first = screen(&mut view, &snap, 32);
        assert!(first.iter().any(|line| line.contains("old.txt")));
        assert_eq!(view.turns[1].text.as_ptr(), original);
        detail.text = r#"{"path":"new.txt"}"#.into();
        view.update_replace(vec![detail]);
        let updated = screen(&mut view, &snap, 32);
        assert!(updated.iter().any(|line| line.contains("new.txt")));
        assert!(!updated.iter().any(|line| line.contains("old.txt")));
        assert_eq!(view.turns[1].text.as_ptr(), original);
        snap.turns.remove(0);
        assert_eq!(view.layout(&snap, 32), initial);
        assert_eq!(view.first_buffer(), original);
    }

    #[test]
    fn guidance_breaks_a_run_and_thinking_keeps_its_place() {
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
        assert_eq!(text.matches("Read 2 files").count(), 2, "{text}");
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
                    started_ms: None,
                    elapsed_ms: None,
                }])
                .collect(),
        );
        let lines = screen(&mut thought, &snap, 60);
        let text = lines.join("\n");
        assert_eq!(text.matches("Read 2 files").count(), 2, "{text}");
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
        assert_eq!(text.matches("Read 2 files").count(), 2, "{text}");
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
                    started_ms: None,
                    elapsed_ms: None,
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Result(0),
                    preview: None,
                    text: "第二行：中文内容很长很长\n第三行".into(),
                    started_ms: None,
                    elapsed_ms: None,
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Call(1),
                    preview: None,
                    text: r#"{"command":"printf 你好世界"}"#.into(),
                    started_ms: None,
                    elapsed_ms: None,
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Result(1),
                    preview: None,
                    text: "exit code: 1\nstdout:\n\nstderr:\n错误信息".into(),
                    started_ms: None,
                    elapsed_ms: None,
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

    #[test]
    fn long_chinese_tool_title_keeps_clock_on_narrow_screens() {
        let mut view = Transcript::new(ThinkingDisplay::Collapsed);
        view.update(
            false,
            vec![
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Call(0),
                    preview: None,
                    text: r#"{"path":"这是一个非常非常长的中文文件名用来测试耗时不会被挤掉.txt"}"#
                        .into(),
                    started_ms: Some(100),
                    elapsed_ms: Some(1234),
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Result(0),
                    preview: None,
                    text: "第二行：中文内容很长很长".into(),
                    started_ms: Some(100),
                    elapsed_ms: Some(1234),
                },
            ],
        );
        let snap = snapshot("", vec![step(0, "read", 0, 1, ToolStatus::Done)], vec![]);
        for width in [24, 30, 40] {
            let lines = screen(&mut view, &snap, width);
            for line in &lines {
                assert!(line.width() <= width, "{width}: {line:?}");
            }
            let title = lines.iter().find(|line| line.contains("read")).unwrap();
            assert!(title.contains('…'), "{width}: {title:?}");
            assert!(title.trim_end().ends_with("1.2s"), "{width}: {title:?}");
        }
    }

    #[test]
    fn failed_tool_defaults_to_one_line_right_clock_and_click_toggles() {
        let mut view = Transcript::new(ThinkingDisplay::Collapsed);
        view.update(
            false,
            vec![
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Call(0),
                    preview: None,
                    text: r#"{"command":"printf 失败内容 >&2; exit 7"}"#.into(),
                    started_ms: Some(100),
                    elapsed_ms: Some(0),
                },
                Detail {
                    at: Anchor::default(),
                    turn: "t".into(),
                    kind: Kind::Result(0),
                    preview: None,
                    text: "exit code: 7\nstdout:\n\nstderr:\n失败详情".into(),
                    started_ms: Some(100),
                    elapsed_ms: Some(0),
                },
            ],
        );
        let snap = snapshot("", vec![step(0, "shell", 0, 1, ToolStatus::Failed)], vec![]);
        let width = 60;
        let height = view.layout(&snap, width);
        let lines = view.page(0, height, 0);
        let text: Vec<_> = lines.iter().map(|line| line.text.clone()).collect();
        let row = text
            .iter()
            .position(|line| line.contains("shell printf"))
            .unwrap();
        assert!(text[row].contains("failed"), "{text:?}");
        assert!(text[row].trim_end().ends_with("failed 0ms"), "{text:?}");
        assert!(!text[row].contains('<'), "{text:?}");
        assert_eq!(
            text.iter()
                .filter(|line| line.contains("shell printf"))
                .count(),
            1,
            "{text:?}"
        );
        assert!(!text.join("\n").contains("失败详情"), "{text:?}");
        assert!(!text.join("\n").contains("exit code: 7"), "{text:?}");

        assert!(view.click(4, row));
        let height = view.layout(&snap, width);
        let expanded: Vec<_> = view
            .page(0, height, 0)
            .into_iter()
            .map(|line| line.text)
            .collect();
        assert!(expanded.join("\n").contains("失败详情"), "{expanded:?}");
        assert!(expanded.join("\n").contains("exit code: 7"), "{expanded:?}");
        let row = expanded
            .iter()
            .position(|line| line.contains("shell printf"))
            .unwrap();
        assert!(view.click(4, row));
        let collapsed = screen(&mut view, &snap, width);
        assert!(!collapsed.join("\n").contains("失败详情"), "{collapsed:?}");
        assert_eq!(
            collapsed
                .iter()
                .filter(|line| line.contains("shell printf"))
                .count(),
            1,
            "{collapsed:?}"
        );
    }
}
