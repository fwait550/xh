//! Reflow changed turns only. Store byte offsets for off-screen rows so a
//! long answer does not allocate padding and styles for the entire history.
use super::{Line, Tone, sanitize_inline, truncate_line, wrap_plain};
use crate::protocol::{Snapshot, Status, ToolStatus, ToolStep, Turn, safe_text};

#[derive(Debug, Default)]
pub(super) struct Transcript {
    session: String,
    seq: u64,
    width: usize,
    turns: Vec<Block>,
    height: usize,
}

impl Transcript {
    pub(super) fn layout(&mut self, session: &Snapshot, width: usize) -> usize {
        if self.width != width || self.session != session.id {
            self.width = width;
            self.session.clone_from(&session.id);
            self.turns.clear();
        } else if self.seq == session.seq {
            return self.height;
        }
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
                if cached.id != turn.id
                    || cached.status != turn.status
                    || cached.bytes != turn.output.len()
                    || cached.tools != turn.tools
                {
                    *cached = Block::new(turn, inner);
                }
            } else {
                self.turns.push(Block::new(turn, inner));
            }
            self.height += self.turns[index].len() + usize::from(index > 0);
        }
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
    text: String,
    ends: Vec<u32>,
    prompt_rows: usize,
    label: Option<(Tone, String)>,
}

impl Block {
    fn new(turn: &Turn, inner: usize) -> Self {
        let output = turn.output.trim_end_matches('\n');
        let mut text = String::new();
        let mut ends = Vec::new();
        let mut append = |source: &str| {
            for row in wrap_plain(&safe_text(source), inner) {
                text.push_str(&row);
                // Even a maximally expanded turn fits in the bounded socket frame.
                ends.push(text.len() as u32);
            }
            ends.len()
        };
        let prompt_rows = append(turn.prompt.trim_end_matches('\n'));
        if !output.is_empty() {
            append(output);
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
            text,
            ends,
            prompt_rows,
            label,
        }
    }

    fn len(&self) -> usize {
        self.ends.len() + self.tools.len() + usize::from(self.label.is_some())
    }

    fn row(&self, i: usize, width: usize) -> Line {
        let i = if i < self.prompt_rows {
            i
        } else if let Some(step) = self.tools.get(i - self.prompt_rows) {
            let tone = match step.status {
                ToolStatus::Running => Tone::Accent,
                ToolStatus::Done => Tone::Success,
                ToolStatus::Failed | ToolStatus::Stopped => Tone::Warning,
            };
            return Line::new(tone, truncate_line(&format!("   ↳ {step}"), width));
        } else {
            i - self.tools.len()
        };
        if i == self.ends.len()
            && let Some((tone, label)) = &self.label
        {
            return Line::new(*tone, truncate_line(label, width));
        }
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        let part = &self.text[start..self.ends[i] as usize];
        if i < self.prompt_rows {
            let mut line = Line::new(Tone::Accent, if width >= 8 { " ┃ " } else { "" });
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
            line.push(Tone::Text, part);
            line
        }
    }
}
