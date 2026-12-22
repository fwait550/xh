//! Keep selection by turn ID. An arriving or disappearing turn must never
//! make Enter operate on a different message from the one the user chose.
use super::{
    Action, KeyCode, KeyEvent, Line, State, Tone, plain_key, sanitize_inline, truncate_line,
};
use crate::protocol::{Snapshot, Status};

#[derive(Default, Debug)]
pub(super) struct Queue {
    rows: Vec<(String, String)>,
    selected: Option<String>,
}
impl Queue {
    pub fn is_open(&self) -> bool {
        self.selected.is_some()
    }
    pub fn latest(&self) -> Option<String> {
        self.rows.last().map(|(id, _)| id.clone())
    }
    pub fn refresh(&mut self, session: &Snapshot) {
        let queued = session
            .turns
            .iter()
            .filter(|turn| turn.status == Status::Queued);
        if !queued
            .clone()
            .map(|t| &t.id)
            .eq(self.rows.iter().map(|(id, _)| id))
        {
            self.rows = queued
                .map(|t| (t.id.clone(), sanitize_inline(&t.prompt)))
                .collect();
        }
    }
    fn index(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.rows.iter().position(|(key, _)| key == id)
    }
    pub fn key(&mut self, key: KeyEvent) -> Action {
        if !plain_key(key) {
            return Action::Redraw;
        }
        let index = self.index();
        match key.code {
            KeyCode::Esc => self.selected = None,
            KeyCode::Enter => return Action::Recall(self.selected.take().unwrap()),
            KeyCode::Up | KeyCode::Down if !self.rows.is_empty() => {
                let last = self.rows.len() - 1;
                let next = match (key.code, index) {
                    (KeyCode::Up, Some(i)) => i.saturating_sub(1),
                    (_, Some(i)) => (i + 1).min(last),
                    _ => last,
                };
                self.selected = Some(self.rows[next].0.clone());
            }
            _ => (),
        }
        Action::Redraw
    }
    pub fn lines(&self, width: usize, max: usize) -> Vec<Line> {
        let mut lines = vec![];
        if max == 0 {
            return lines;
        }
        let selected = self.index();
        if selected.is_none() {
            return vec![Line::new(
                Tone::Warning,
                truncate_line("Message is no longer queued · ↑↓ choose · Esc back", width),
            )];
        }
        let page = max.saturating_sub(1).clamp(1, 6);
        let start = selected
            .unwrap()
            .saturating_sub(page / 2)
            .min(self.rows.len().saturating_sub(page));
        for (i, (_, prompt)) in self.rows.iter().enumerate().skip(start).take(page) {
            let active = Some(i) == selected;
            let text = format!("{} {:>2}  {prompt}", if active { "›" } else { " " }, i + 1);
            let mut line = Line::new(
                if active {
                    Tone::SelectedText
                } else {
                    Tone::Text
                },
                truncate_line(&text, width),
            );
            if active {
                line.fill(Tone::Selected, width);
            }
            lines.push(line);
        }
        if max >= 2 {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line("↑↓ select   Enter recall   Esc back", width),
            ));
        }
        lines
    }
}
impl State {
    pub(super) fn open_queue(&mut self) -> Action {
        if self.focus.is_some() {
            return self.hint("Select main to recall queued prompts");
        }
        self.queue.selected = self.queue.latest();
        if self.queue.is_open() {
            Action::Redraw
        } else {
            self.hint("No queued messages")
        }
    }
}
