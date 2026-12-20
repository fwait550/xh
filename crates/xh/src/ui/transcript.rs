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
        self.dirty |= reset && (self.thinking || self.expanded);
        for row in rows {
            if (row.kind == Kind::Thinking && self.thinking)
                || (row.kind != Kind::Thinking && self.expanded)
            {
                self.changed.insert(row.turn.clone());
            }
            let discarded = self.details.push(row);
            self.dirty |= discarded && (self.thinking || self.expanded);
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

#[derive(Debug)]
struct Block {
    id: String,
    status: Status,
    bytes: usize,
    tools: Vec<ToolStep>,
    activity: Vec<Line>,
    text: String,
    ends: Vec<u32>,
    prompt_rows: usize,
    markdown: Vec<Markdown>,
    label: Option<(Tone, String)>,
}

impl Block {
    fn new(turn: &Turn, inner: usize, details: &Details, thinking: bool, expanded: bool) -> Self {
        let mut activity = Vec::new();
        let mut sections = std::collections::BTreeMap::<usize, Vec<&Detail>>::new();
        if thinking || expanded {
            let mut thought = String::new();
            for d in details.rows.iter().filter(|d| d.turn == turn.id) {
                match d.kind {
                    Kind::Thinking if thinking => thought.push_str(&d.text),
                    Kind::Call(i) | Kind::Result(i) if expanded => {
                        sections.entry(i).or_default().push(d)
                    }
                    _ => (),
                }
            }
            if !thought.is_empty() {
                activity.push(Line::new(Tone::Violet, "Thinking"));
                append_preview(&mut activity, &thought, inner);
            }
        }
        for step in &turn.tools {
            let tone = match step.status {
                ToolStatus::Running => Tone::Accent,
                ToolStatus::Done => Tone::Success,
                _ => Tone::Warning,
            };
            let mut label = Line::new(tone, "╰─ ");
            label.push(Tone::Muted, &step.to_string());
            activity.push(label);
            if let Some(rows) = sections.get(&step.index) {
                for row in rows {
                    let tag = match row.kind {
                        Kind::Call(_) => "Input",
                        Kind::Result(_) => "Result",
                        _ => continue,
                    };
                    activity.push(Line::new(Tone::Code, format!("  {tag}")));
                    append_preview(&mut activity, &row.text, inner);
                }
            }
        }
        let output = turn.output.trim_end_matches('\n');
        let mut text = String::new();
        let mut ends = Vec::new();
        let mut markdown = Vec::new();
        let mut state = Markdown::default();
        let mut append = |source: &str, assistant: bool| {
            for row in wrap_plain(&safe_text(source), inner) {
                if assistant {
                    markdown.push(state);
                    state.advance(&row);
                }
                text.push_str(&row);
                // Even a maximally expanded turn fits in the bounded socket frame.
                ends.push(text.len() as u32);
            }
            ends.len()
        };
        let prompt_rows = append(turn.prompt.trim_end_matches('\n'), false);
        if !output.is_empty() {
            append(output, true);
        }
        let label = match turn.status {
            Status::Queued => Some((Tone::Muted, " ○ Queued")),
            Status::Cancelled => Some((Tone::Muted, " × Cancelled")),
            Status::Interrupted => Some((Tone::Warning, " ! Interrupted")),
            Status::Running if output.is_empty() => Some((Tone::Muted, " ● Working…")),
            Status::Running | Status::Completed => None,
        }
        .map(|(tone, name)| {
            let message = match &turn.error {
                Some(reason) => format!("{name} · {}", sanitize_inline(reason)),
                None => name.to_owned(),
            };
            (tone, message)
        });
        Self {
            id: turn.id.clone(),
            status: turn.status,
            bytes: turn.output.len(),
            tools: turn.tools.clone(),
            activity,
            text,
            ends,
            prompt_rows,
            markdown,
            label,
        }
    }

    fn len(&self) -> usize {
        self.ends.len() + self.activity.len() + usize::from(self.label.is_some())
    }

    fn row(&self, i: usize, width: usize) -> Line {
        let i = if i < self.prompt_rows {
            i
        } else if let Some(detail) = self.activity.get(i - self.prompt_rows) {
            let mut line = Line::new(Tone::Text, if width >= 8 { "   " } else { "" });
            if line.width() + detail.width() <= width {
                line.append(detail);
            } else {
                line.push(
                    Tone::Muted,
                    &truncate_line(&detail.text, width - line.width()),
                );
            }
            return line;
        } else {
            i - self.activity.len()
        };
        if i == self.ends.len()
            && let Some((tone, label)) = &self.label
        {
            return Line::new(*tone, truncate_line(label, width));
        }
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        let part = &self.text[start..self.ends[i] as usize];
        if i < self.prompt_rows {
            let mut line = Line::new(Tone::Rail, if width >= 8 { " ┃ " } else { "" });
            line.push(Tone::Prompt, part);
            line.fill(Tone::Prompt, width);
            line
        } else {
            let prefix = if width < 8 {
                ""
            } else if i == self.prompt_rows {
                " ● "
            } else {
                "   "
            };
            let mut line = Line::new(Tone::Violet, prefix);
            let md = self.markdown[i - self.prompt_rows];
            md.push(&mut line, part, width);
            line
        }
    }
}

fn append_preview(lines: &mut Vec<Line>, text: &str, width: usize) {
    let prefix = if width >= 5 { "  │ " } else { "" };
    for row in wrap_plain(
        &safe_text(text.trim_end_matches('\n')),
        width - prefix.chars().count(),
    ) {
        let mut line = Line::new(Tone::Rule, prefix);
        line.push(Tone::Muted, &row);
        lines.push(line);
    }
}
