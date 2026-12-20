//! Select from the session list without changing the server's ordering.
use super::{Editor, Frame, Line, Screen, Tone, sanitize_inline, terminal_size, truncate_line};
use crate::protocol::Summary;
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use unicode_width::UnicodeWidthStr;

pub(crate) async fn pick(sessions: &[Summary]) -> Result<Option<String>> {
    let mut screen = Screen::enter()?;
    let mut picker = Picker::new(sessions);
    loop {
        let (width, height) = terminal_size();
        screen.draw(picker.frame(width, height))?;
        loop {
            let Some(event) = screen.next_event().await? else {
                return Ok(None);
            };
            match picker.handle(event) {
                Action::Ignore => continue,
                Action::Redraw => break,
                Action::Cancel => return Ok(None),
                Action::Open(id) => return Ok(Some(id)),
            }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    Ignore,
    Redraw,
    Cancel,
    Open(String),
}

struct Picker<'a> {
    all: &'a [Summary],
    matches: Vec<&'a Summary>,
    selected: usize,
    query: Editor,
}

impl<'a> Picker<'a> {
    fn new(sessions: &'a [Summary]) -> Self {
        Self {
            all: sessions,
            matches: sessions.iter().collect(),
            selected: 0,
            query: Editor::default(),
        }
    }

    fn handle(&mut self, event: Event) -> Action {
        let changed = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let plain = !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => return Action::Cancel,
                    KeyCode::Char('c' | 'd' | 'C' | 'D') if ctrl => return Action::Cancel,
                    KeyCode::Enter => {
                        return self
                            .matches
                            .get(self.selected)
                            .map_or(Action::Ignore, |session| Action::Open(session.id.clone()));
                    }
                    KeyCode::Up if plain => return self.step(false),
                    KeyCode::Down if plain => return self.step(true),
                    KeyCode::Char('u' | 'U') if ctrl => {
                        self.query.clear();
                        true
                    }
                    KeyCode::Backspace => self.query.backspace(),
                    KeyCode::Char(ch) if plain => self.query.insert_char(ch),
                    _ => false,
                }
            }
            Event::Paste(text) => self.query.insert_text(&sanitize_inline(&text)),
            Event::Mouse(mouse) => {
                return match mouse.kind {
                    MouseEventKind::ScrollUp => self.step(false),
                    MouseEventKind::ScrollDown => self.step(true),
                    _ => Action::Ignore,
                };
            }
            Event::Resize(..) => return Action::Redraw,
            _ => false,
        };
        if !changed {
            return Action::Ignore;
        }
        let term = self.query.text.to_lowercase();
        self.matches = self
            .all
            .iter()
            .filter(|s| {
                term.is_empty()
                    || s.title.to_lowercase().contains(&term)
                    || s.id.to_lowercase().contains(&term)
            })
            .collect();
        self.selected = 0;
        Action::Redraw
    }

    fn step(&mut self, forward: bool) -> Action {
        let len = self.matches.len();
        if len <= 1 {
            return Action::Ignore;
        }
        self.selected = (self.selected + if forward { 1 } else { len - 1 }) % len;
        Action::Redraw
    }

    fn frame(&self, width: usize, height: usize) -> Frame {
        let (width, height) = (width.max(1), height.max(1));
        let mut lines = Vec::with_capacity(height);
        let count = self.matches.len();
        if height >= 2 {
            let mut header = Line::new(Tone::Accent, truncate_line(" xh  ", width));
            header.push(
                Tone::Bold,
                &truncate_line("Resume session", width.saturating_sub(header.width())),
            );
            let counter = format!(
                "  {} / {count}",
                if count == 0 { 0 } else { self.selected + 1 }
            );
            header.right(Tone::Muted, &counter, width.saturating_sub(1));
            lines.push(header);
        }
        if height >= 4 {
            let (tone, text) = if self.query.text.is_empty() {
                (Tone::Muted, "Filter by title or ID…")
            } else {
                (Tone::Text, self.query.text.as_str())
            };
            let mut line = Line::new(Tone::Violet, truncate_line(" / ", width));
            line.push(
                tone,
                &truncate_line(text, width.saturating_sub(line.width())),
            );
            lines.push(line);
        }
        let rules = height >= 7;
        if rules {
            lines.push(Line::new(Tone::Rule, "─".repeat(width)));
        }
        let page = height - lines.len() - usize::from(height >= 3) - usize::from(rules);
        let start = self
            .selected
            .saturating_sub(page / 2)
            .min(count.saturating_sub(page));
        for (idx, session) in self.matches.iter().enumerate().skip(start).take(page) {
            lines.push(session_row(session, idx == self.selected, width));
        }
        if count == 0 {
            let label = if self.all.is_empty() {
                "  No sessions yet"
            } else {
                "  No matches. Ctrl+U clears the filter."
            };
            lines.push(Line::new(Tone::Muted, truncate_line(label, width)));
        }
        if rules {
            lines.push(Line::new(Tone::Rule, "─".repeat(width)));
        }
        if height >= 3 {
            let hint = if width >= 60 {
                "  ↑↓ move   Enter open   Ctrl+U clear   Esc close"
            } else if width >= 35 {
                "  ↑↓ move   Enter open   Esc close"
            } else {
                " ↑↓  Enter  Esc"
            };
            lines.push(Line::new(Tone::Muted, truncate_line(hint, width)));
        }
        debug_assert!(lines.len() <= height);
        lines.resize_with(height, Line::default);
        Frame {
            lines,
            cursor: None,
        }
    }
}

fn session_row(s: &Summary, selected: bool, width: usize) -> Line {
    let marker = if width >= 6 {
        if selected { " › " } else { "   " }
    } else if selected {
        "›"
    } else {
        " "
    };
    let mut line = Line::new(Tone::Accent, marker);
    let remaining = width.saturating_sub(line.width());
    let id: String = sanitize_inline(&s.id).chars().take(8).collect();
    let running = s.running.is_some();
    let mut details = Vec::new();
    if running {
        details.push("Running".into());
    }
    if s.queued > 0 {
        details.push(format!("{} queued", s.queued));
    }
    if s.connected > 0 {
        details.push(format!("{} connected", s.connected));
    }
    if details.is_empty() {
        details.push("Idle".into());
    }
    let mut status = details.join(" · ");
    if status.width() + 15 > remaining {
        status = details.remove(0);
    }
    let status_space = if status.width() + 10 <= remaining {
        status.width() + 3
    } else {
        0
    };
    let id_space = if remaining >= status_space + id.width() + 24 {
        id.width() + 3
    } else {
        0
    };
    let title = truncate_line(
        &sanitize_inline(&s.title),
        remaining - id_space - status_space,
    );
    line.push(if selected { Tone::Accent } else { Tone::Text }, &title);
    if status_space != 0 {
        let tone = if running || s.queued > 0 {
            Tone::Violet
        } else if s.connected > 0 {
            Tone::Accent
        } else {
            Tone::Muted
        };
        line.right(tone, &status, width - id_space - 1);
    }
    if id_space != 0 {
        line.right(Tone::Muted, &id, width - 1);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn fixture() -> [Summary; 2] {
        [
            Summary {
                id: "0123456789abcdef".into(),
                title: "Design session".into(),
                seq: 3,
                running: None,
                queued: 0,
                connected: 1,
            },
            Summary {
                id: "9876543210abcdef".into(),
                title: "第二个\x1b[31m".into(),
                seq: 4,
                running: Some("private_turn_id".into()),
                queued: 2,
                connected: 0,
            },
        ]
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    #[test]
    fn navigate_filter_and_open_the_original_id() {
        let sessions = fixture();
        let mut picker = Picker::new(&sessions);
        for (code, selected) in [(KeyCode::Down, 1), (KeyCode::Down, 0), (KeyCode::Up, 1)] {
            assert_eq!(picker.handle(key(code)), Action::Redraw);
            assert_eq!(picker.selected, selected);
        }
        assert_eq!(
            picker.handle(key(KeyCode::Enter)),
            Action::Open(sessions[1].id.clone())
        );
        for event in [key(KeyCode::Esc), ctrl('c'), ctrl('d')] {
            assert_eq!(picker.handle(event), Action::Cancel);
        }
        assert_eq!(picker.handle(Event::Resize(10, 3)), Action::Redraw);
        for (query, idx) in [("DESIGN", 0), ("第二", 1), ("987654", 1)] {
            picker.handle(Event::Paste(query.into()));
            assert_eq!(picker.matches.len(), 1);
            assert_eq!(
                picker.handle(key(KeyCode::Enter)),
                Action::Open(sessions[idx].id.clone())
            );
            picker.handle(ctrl('u'));
        }
        picker.handle(key(KeyCode::Char('!')));
        assert!(picker.frame(60, 8).text().contains("No matches"));
        assert_eq!(picker.handle(key(KeyCode::Enter)), Action::Ignore);
        assert_eq!(picker.handle(key(KeyCode::Down)), Action::Ignore);
        picker.handle(key(KeyCode::Backspace));
        assert_eq!(picker.matches.len(), 2);
    }

    #[test]
    fn selection_and_live_status_fit_even_in_a_short_window() {
        let sessions = fixture();
        let mut picker = Picker::new(&sessions);
        picker.step(true);
        let frame = picker.frame(80, 8);
        let text = frame.text();
        for label in [
            "Resume session",
            "2 / 2",
            "Design session",
            "› 第二个[31m",
            "1 connected",
            "Running · 2 queued",
            "98765432",
            "Enter open",
        ] {
            assert!(text.contains(label), "{label}: {text}");
        }
        for noise in [
            "private_turn_id",
            "9876543210abcdef",
            "0 connected",
            "0 queued",
        ] {
            assert!(!text.contains(noise));
        }
        assert!(frame.cursor.is_none());
        for height in 1..=10 {
            for width in 1..=100 {
                let frame = picker.frame(width, height);
                assert_eq!(frame.lines.len(), height);
                assert!(frame.text().contains('›'));
                for line in &frame.lines {
                    assert!(line.width() <= width && !line.text.chars().any(char::is_control));
                }
            }
        }
        let mut empty = Picker::new(&[]);
        assert_eq!(empty.handle(key(KeyCode::Enter)), Action::Ignore);
        assert_eq!(empty.handle(key(KeyCode::Down)), Action::Ignore);
        assert!(empty.frame(20, 5).text().contains("No sessions yet"));
    }
}
