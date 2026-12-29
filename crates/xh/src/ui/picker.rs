//! Shared picker for `xh resume` and `/resume`. A refresh can reorder rows,
//! so both selection and deletion follow the session identity, never a row number.
use super::{
    Editor, Frame, Line, Terminal, Tone, ctrl_char, plain_key, sanitize_inline, terminal_size,
    text_key, truncate_line,
};
use crate::protocol::Summary;
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use std::path::{Path, PathBuf};
use unicode_width::UnicodeWidthStr;

impl Terminal {
    pub(crate) fn draw_picker(&mut self, picker: &Picker) -> Result<()> {
        let (width, height) = terminal_size();
        self.screen.draw(picker.frame(width, height))
    }
    pub(crate) async fn picker_event(&mut self, picker: &mut Picker) -> Result<Pick> {
        loop {
            let Some(next) = self
                .screen
                .next_event(
                    !matches!(picker.delete, Some(DeletePrompt::Confirm(_))),
                    None,
                )
                .await?
            else {
                return Ok(Pick::Exit);
            };
            let event = match next {
                super::input::InputEvent::Event(event) => event,
                super::input::InputEvent::Offer(offer) => {
                    if !matches!(picker.delete, Some(DeletePrompt::Confirm(_))) {
                        self.screen.begin_paste(Some(offer), false)?;
                    }
                    continue;
                }
                super::input::InputEvent::Clipboard(Ok(Some(text))) => Event::Paste(text),
                super::input::InputEvent::Clipboard(_) => {
                    picker.delete = None;
                    picker.notice = "Clipboard text unavailable".into();
                    return Ok(Pick::Redraw);
                }
                super::input::InputEvent::ThemeChanged
                | super::input::InputEvent::KittySupported => return Ok(Pick::Redraw),
                super::input::InputEvent::Picture(_) => continue,
                super::input::InputEvent::Selection
                | super::input::InputEvent::ImageTooLarge
                | super::input::InputEvent::PasteFailed
                | super::input::InputEvent::Image(_)
                | super::input::InputEvent::ColorScheme { .. }
                | super::input::InputEvent::TerminalBg(_) => {
                    continue;
                }
            };
            let action = picker.handle(event);
            if action != Pick::Ignore {
                return Ok(action);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    Ignore,
    Redraw,
    Cancel,
    Exit,
    Open(String),
    Delete(String, u64),
}

enum DeletePrompt {
    Confirm(Summary),
    Blocked(String),
}

pub(crate) struct Picker {
    all: Vec<Summary>,
    matches: Vec<usize>,
    selected: usize,
    current: Option<String>,
    folder: Option<PathBuf>,
    global: bool,
    query: Editor,
    delete: Option<DeletePrompt>,
    pub notice: String,
}

impl Picker {
    pub fn new(sessions: Vec<Summary>, current: Option<&str>, cwd: Option<PathBuf>) -> Self {
        let folder = sessions
            .iter()
            .find(|s| Some(s.id.as_str()) == current)
            .and_then(|s| s.directory.clone())
            .or(cwd);
        let mut picker = Self {
            current: current.map(str::to_owned),
            global: folder.is_none(),
            folder,
            all: sessions,
            matches: vec![],
            selected: 0,
            query: Editor::default(),
            delete: None,
            notice: String::new(),
        };
        picker.filter(None);
        picker
    }
    fn focused(&self) -> Option<&Summary> {
        self.matches.get(self.selected).map(|&i| &self.all[i])
    }
    pub fn refresh(&mut self, sessions: Vec<Summary>) {
        let id = self.focused().map(|s| s.id.clone());
        self.all = sessions;
        self.filter(id.as_deref());
        match &self.delete {
            Some(DeletePrompt::Confirm(target)) if self.focused() != Some(target) => {
                self.delete = Some(DeletePrompt::Blocked(
                    "Session changed. Deletion cancelled.".into(),
                ));
                self.notice.clear();
            }
            Some(DeletePrompt::Blocked(_))
                if self.focused().map(|s| s.id.as_str()) != id.as_deref() =>
            {
                self.delete = None;
            }
            _ => {}
        }
    }
    pub fn removed(&mut self, id: &str) {
        let pos = self.selected;
        self.all.retain(|row| row.id != id);
        self.filter(None);
        self.selected = pos.min(self.matches.len().saturating_sub(1));
        self.delete = None;
        self.notice = "Session deleted".into();
    }
    pub fn fail_delete(&mut self, message: impl Into<String>) {
        self.notice.clear();
        self.delete = Some(DeletePrompt::Blocked(message.into()));
    }
    fn filter(&mut self, keep: Option<&str>) {
        let query = self.query.text.trim().to_lowercase();
        self.matches.clear();
        for (index, s) in self.all.iter().enumerate() {
            if !self.global && s.directory != self.folder {
                continue;
            }
            if query.is_empty()
                || s.title.to_lowercase().contains(&query)
                || s.id.to_lowercase().contains(&query)
                || self.global
                    && s.directory
                        .as_ref()
                        .is_some_and(|p| p.to_string_lossy().to_lowercase().contains(&query))
            {
                self.matches.push(index);
            }
        }
        self.selected = if let Some(id) = keep {
            self.matches
                .iter()
                .position(|&i| self.all[i].id == id)
                .unwrap_or_else(|| self.selected.min(self.matches.len().saturating_sub(1)))
        } else {
            0
        };
    }
    fn ask_delete(&mut self) -> Pick {
        let Some(row) = self.focused() else {
            return Pick::Ignore;
        };
        let prompt = if Some(&row.id) == self.current.as_ref() {
            DeletePrompt::Blocked("Cannot delete the current session".into())
        } else if row.running.is_some() || row.queued != 0 {
            DeletePrompt::Blocked("Session has running or queued work".into())
        } else if row.connected != 0 {
            DeletePrompt::Blocked("Session has connected clients".into())
        } else {
            DeletePrompt::Confirm(row.clone())
        };
        self.notice.clear();
        self.delete = Some(prompt);
        Pick::Redraw
    }
    fn handle(&mut self, event: Event) -> Pick {
        if let Some(DeletePrompt::Confirm(target)) = &self.delete {
            return match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                    KeyCode::Esc if plain_key(key) => {
                        self.delete = None;
                        Pick::Redraw
                    }
                    KeyCode::Char(_) if ctrl_char(key, 'c') => {
                        self.delete = None;
                        Pick::Redraw
                    }
                    KeyCode::Enter if plain_key(key) => {
                        let action = Pick::Delete(target.id.clone(), target.seq);
                        self.delete = None;
                        action
                    }
                    _ => Pick::Ignore,
                },
                Event::Resize(..) => Pick::Redraw,
                _ => Pick::Ignore,
            };
        }
        if matches!(event, Event::Resize(..)) {
            return Pick::Redraw;
        }
        if matches!(self.delete, Some(DeletePrompt::Blocked(_)))
            && let Event::Key(key) = event
        {
            if key.kind == KeyEventKind::Release {
                return Pick::Ignore;
            }
            if (key.code == KeyCode::Esc && plain_key(key))
                || matches!(key.code, KeyCode::Char(_) if ctrl_char(key, 'c'))
            {
                if key.kind == KeyEventKind::Press {
                    self.delete = None;
                    return Pick::Redraw;
                }
                return Pick::Ignore;
            }
            if matches!(key.code, KeyCode::Char(_) if ctrl_char(key, 'd')) {
                return Pick::Ignore;
            }
        }
        let blocked = self.delete.take();
        let action = self.handle_browse(event);
        if action == Pick::Ignore {
            self.delete = blocked;
        }
        action
    }
    fn handle_browse(&mut self, event: Event) -> Pick {
        let changed = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let plain = plain_key(key);
                match key.code {
                    KeyCode::Esc if plain => {
                        if key.kind != KeyEventKind::Press {
                            return Pick::Ignore;
                        }
                        if !self.query.text.is_empty() {
                            let keep = self.focused().map(|s| s.id.clone());
                            self.query.clear();
                            self.notice.clear();
                            self.filter(keep.as_deref());
                            return Pick::Redraw;
                        }
                        return Pick::Cancel;
                    }
                    KeyCode::Char(_) if ctrl_char(key, 'c') || ctrl_char(key, 'd') => {
                        if key.kind != KeyEventKind::Press {
                            return Pick::Ignore;
                        }
                        return Pick::Cancel;
                    }
                    KeyCode::Enter if plain && key.kind == KeyEventKind::Press => {
                        return self
                            .focused()
                            .map_or(Pick::Ignore, |s| Pick::Open(s.id.clone()));
                    }
                    KeyCode::Tab if plain && self.folder.is_some() => {
                        self.global = !self.global;
                        true
                    }
                    KeyCode::BackTab
                        if key.modifiers == KeyModifiers::SHIFT && self.folder.is_some() =>
                    {
                        self.global = !self.global;
                        true
                    }
                    KeyCode::Up | KeyCode::Down if plain => {
                        return self.step(key.code == KeyCode::Down);
                    }
                    KeyCode::Char(_) if ctrl_char(key, 'u') => {
                        self.query.clear();
                        true
                    }
                    KeyCode::Backspace if plain && !self.query.text.is_empty() => {
                        self.query.backspace()
                    }
                    KeyCode::Backspace | KeyCode::Delete
                        if plain && key.kind == KeyEventKind::Press =>
                    {
                        return self.ask_delete();
                    }
                    KeyCode::Char(ch) if text_key(key) && !ch.is_control() => {
                        self.query.insert_char(ch)
                    }
                    _ => false,
                }
            }
            Event::Paste(text) => self.query.insert_text(&sanitize_inline(&text)),
            Event::Mouse(mouse) => {
                return match mouse.kind {
                    MouseEventKind::ScrollUp => self.step(false),
                    MouseEventKind::ScrollDown => self.step(true),
                    _ => Pick::Ignore,
                };
            }
            _ => false,
        };
        if !changed {
            return Pick::Ignore;
        }
        self.notice.clear();
        self.filter(None);
        Pick::Redraw
    }
    fn step(&mut self, forward: bool) -> Pick {
        let len = self.matches.len();
        if len <= 1 {
            return Pick::Ignore;
        }
        self.notice.clear();
        self.selected = (self.selected + if forward { 1 } else { len - 1 }) % len;
        Pick::Redraw
    }
    fn frame(&self, width: usize, height: usize) -> Frame {
        let (width, height) = (width.max(1), height.max(1));
        let count = self.matches.len();
        let mut lines = Vec::with_capacity(height);
        if height >= 2 {
            let mut header = Line::new(Tone::Bold, truncate_line("  Resume session", width));
            let scope = if self.global {
                "All projects"
            } else {
                "Current folder"
            };
            let count = format!("  {} / {count}", (self.selected + 1).min(count));
            let room = width.saturating_sub(header.width() + count.width() + 1);
            header.push(Tone::Accent, &truncate_line(&format!("   {scope}"), room));
            if !self.global
                && let Some(folder) = &self.folder
            {
                let space = width.saturating_sub(header.width() + count.width() + 3);
                if space >= 10 {
                    header.push(
                        Tone::Muted,
                        &format!("  {}", short_path(Some(folder), space)),
                    );
                }
            }
            header.right(Tone::Muted, &count, width.saturating_sub(1));
            lines.push(header);
        }
        if height >= 4 {
            let mut line = Line::new(Tone::Accent, truncate_line("  / ", width));
            let (tone, text) = if self.query.text.is_empty() {
                (Tone::Muted, "Search sessions…")
            } else {
                (Tone::Text, self.query.text.as_str())
            };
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
        let footer = height >= 3;
        let page = height - lines.len() - usize::from(footer) - usize::from(rules);
        let start = self
            .selected
            .saturating_sub(page / 2)
            .min(count.saturating_sub(page));
        for (pos, &i) in self.matches.iter().enumerate().skip(start).take(page) {
            let s = &self.all[i];
            lines.push(session_row(
                s,
                pos == self.selected,
                Some(&s.id) == self.current.as_ref(),
                self.global,
                width,
            ));
        }
        if count == 0 {
            let label = if !self.query.text.is_empty() {
                "  No matches. Ctrl+U clears the filter."
            } else if self.global {
                "  No sessions yet"
            } else {
                "  No sessions in current folder. Press Tab to view all."
            };
            lines.push(Line::new(Tone::Muted, truncate_line(label, width)));
        }
        if rules {
            lines.push(Line::new(Tone::Rule, "─".repeat(width)));
        }
        let (tone, hint) = match &self.delete {
            Some(DeletePrompt::Confirm(target)) => (
                Tone::Warning,
                format!(
                    "  Delete session?  Enter confirm   Esc cancel   {}  {}",
                    short_id(target),
                    sanitize_inline(&target.title)
                ),
            ),
            Some(DeletePrompt::Blocked(reason)) => (
                Tone::Warning,
                format!("  {}   Esc cancel", sanitize_inline(reason)),
            ),
            None if !self.notice.is_empty() => (
                Tone::Warning,
                format!("  {}", sanitize_inline(&self.notice)),
            ),
            None if width >= 72 => (
                Tone::Muted,
                if self.query.text.is_empty() {
                    "  ↑↓ move   Enter open   Tab scope   Backspace delete   Esc close".into()
                } else {
                    "  ↑↓ move   Enter open   Tab scope   Backspace delete   Esc clear".into()
                },
            ),
            None => (
                Tone::Muted,
                if self.query.text.is_empty() {
                    "  Enter open   Tab scope   ⌫ delete   Esc close".into()
                } else {
                    "  Enter open   Tab scope   ⌫ delete   Esc clear".into()
                },
            ),
        };
        if footer || self.delete.is_some() || !self.notice.is_empty() {
            lines.truncate(height - 1);
            lines.push(Line::new(tone, truncate_line(&hint, width)));
        }
        lines.resize_with(height, Line::default);
        Frame {
            lines,
            ..Frame::default()
        }
    }
}

fn short_id(row: &Summary) -> String {
    sanitize_inline(&row.id).chars().take(8).collect()
}
fn short_path(path: Option<&Path>, width: usize) -> String {
    let Some(path) = path else {
        return truncate_line("Unknown folder", width);
    };
    let path = if let Some(home) = std::env::home_dir()
        && let Ok(relative) = path.strip_prefix(home)
    {
        Path::new("~").join(relative).to_string_lossy().into_owned()
    } else {
        path.to_string_lossy().into_owned()
    };
    super::text::path_tail(&path, width)
}
fn session_row(s: &Summary, selected: bool, current: bool, global: bool, width: usize) -> Line {
    let marker = match (selected, width >= 6) {
        (true, true) => " › ",
        (false, true) => "   ",
        (true, false) => "›",
        (false, false) => " ",
    };
    let mut line = Line::new(if selected { Tone::Selected } else { Tone::Text }, marker);
    let tone = |color| if selected { Tone::SelectedText } else { color };
    // Keep column starts stable as a job runs, queues work and becomes idle.
    let remaining = width.saturating_sub(marker.width() + 1);
    let id_width = if remaining >= 62 { 11 } else { 0 };
    let clients_width = if remaining >= 32 {
        16
    } else if remaining >= 23 {
        10
    } else {
        0
    };
    let state_width = if remaining >= 47 {
        22
    } else if remaining >= 16 {
        10
    } else {
        0
    };
    let left = remaining.saturating_sub(id_width + clients_width + state_width);
    let folder_width = if global && left >= 26 {
        (left / 2).min(42)
    } else {
        0
    };
    let title = if current {
        format!("[current] {}", sanitize_inline(&s.title))
    } else {
        sanitize_inline(&s.title)
    };
    line.push(
        tone(if current { Tone::Accent } else { Tone::Text }),
        &truncate_line(&title, left - folder_width),
    );
    let mut edge = marker.width() + left - folder_width;
    let mut column = |size: usize, text: &str, color: Tone| {
        if size == 0 {
            return;
        }
        line.fill(tone(Tone::Text), edge + 2);
        line.push(tone(color), &truncate_line(text, size - 2));
        edge += size;
    };
    if folder_width > 0 {
        column(
            folder_width,
            &short_path(s.directory.as_deref(), folder_width - 2),
            Tone::Muted,
        );
    }
    let running = s.running.is_some();
    let status = match (running, s.queued, state_width) {
        (true, 0, _) => "Running".into(),
        (false, 0, _) => "Idle".into(),
        (true, n, 22) => format!("Running · {n} queued"),
        (false, n, 22) => format!("{n} queued"),
        (_, n, _) => format!("{} +{n}", if running { "Run" } else { "Wait" }),
    };
    column(
        state_width,
        &status,
        if running || s.queued > 0 {
            Tone::Success
        } else {
            Tone::Muted
        },
    );
    let clients = if clients_width == 16 {
        format!("{} connected", s.connected)
    } else {
        format!("{} live", s.connected)
    };
    column(clients_width, &clients, Tone::Muted);
    column(id_width, &short_id(s), Tone::Rule);
    if selected {
        line.fill(Tone::Selected, width);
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
                directory: None,
                id: "0123456789abcdef".into(),
                title: "Design session".into(),
                seq: 3,
                running: None,
                queued: 0,
                connected: 1,
            },
            Summary {
                directory: None,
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
    fn key_kind(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
    }
    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    #[test]
    fn navigate_filter_and_open_the_original_id() {
        let sessions = fixture();
        let mut picker = Picker::new(sessions.to_vec(), None, None);
        for (code, selected) in [(KeyCode::Down, 1), (KeyCode::Down, 0), (KeyCode::Up, 1)] {
            assert_eq!(picker.handle(key(code)), Pick::Redraw);
            assert_eq!(picker.selected, selected);
        }
        assert_eq!(
            picker.handle(key(KeyCode::Enter)),
            Pick::Open(sessions[1].id.clone())
        );
        for event in [key(KeyCode::Esc), ctrl('c'), ctrl('d')] {
            assert_eq!(picker.handle(event), Pick::Cancel);
        }
        assert_eq!(picker.handle(Event::Resize(10, 3)), Pick::Redraw);
        for (query, idx) in [("DESIGN", 0), ("第二", 1), ("987654", 1)] {
            picker.handle(Event::Paste(query.into()));
            assert_eq!(picker.matches.len(), 1);
            assert_eq!(
                picker.handle(key(KeyCode::Enter)),
                Pick::Open(sessions[idx].id.clone())
            );
            picker.handle(ctrl('u'));
        }
        picker.handle(key(KeyCode::Char('!')));
        assert!(picker.frame(60, 8).text().contains("No matches"));
        assert_eq!(picker.handle(key(KeyCode::Enter)), Pick::Ignore);
        assert_eq!(picker.handle(key(KeyCode::Down)), Pick::Ignore);
        picker.handle(key(KeyCode::Backspace));
        assert_eq!(picker.matches.len(), 2);
    }

    #[test]
    fn modifier_chords_do_not_cancel_clear_or_open() {
        let sessions = fixture();
        let mut picker = Picker::new(sessions.to_vec(), None, None);
        let chord = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        let both = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        picker.handle(key(KeyCode::Char('d')));
        for event in [
            chord(KeyCode::Char('c'), both),
            chord(KeyCode::Char('C'), KeyModifiers::CONTROL),
            chord(KeyCode::Char('d'), both),
            chord(KeyCode::Char('D'), KeyModifiers::CONTROL),
            chord(KeyCode::Char('u'), both),
            chord(KeyCode::Char('U'), KeyModifiers::CONTROL),
            chord(KeyCode::Enter, both),
            chord(KeyCode::Down, both),
        ] {
            assert_eq!(picker.handle(event), Pick::Ignore);
        }
        assert_eq!(picker.query.text, "d");
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.handle(ctrl('c')), Pick::Cancel);
        let mut picker = Picker::new(sessions.to_vec(), None, None);
        picker.handle(key(KeyCode::Char('d')));
        assert_eq!(picker.handle(ctrl('u')), Pick::Redraw);
        assert!(picker.query.text.is_empty());
        assert_eq!(
            picker.handle(key(KeyCode::Enter)),
            Pick::Open(sessions[0].id.clone())
        );
    }

    #[test]
    fn selection_and_live_status_fit_even_in_a_short_window() {
        let sessions = fixture();
        let mut picker = Picker::new(sessions.to_vec(), None, None);
        picker.step(true);
        let frame = picker.frame(80, 8);
        let text = frame.text();
        for label in [
            "Resume session",
            "2 / 2",
            "Design session",
            "› 第二个[31m",
            "Idle",
            "Running · 2 queued",
            "98765432",
            "Enter open",
            "1 connected",
            "0 connected",
        ] {
            assert!(text.contains(label), "{label}: {text}");
        }
        for noise in ["private_turn_id", "9876543210abcdef", "0 queued"] {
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
        let mut empty = Picker::new(vec![], None, None);
        assert_eq!(empty.handle(key(KeyCode::Enter)), Pick::Ignore);
        assert_eq!(empty.handle(key(KeyCode::Down)), Pick::Ignore);
        assert!(empty.frame(20, 5).text().contains("No sessions yet"));
    }

    #[test]
    fn only_confirm_the_same_unchanged_session() {
        let mut all = fixture();
        all[0].connected = 0;
        let mut picker = Picker::new(all.to_vec(), None, None);
        picker.handle(key(KeyCode::Backspace));
        assert!(picker.frame(96, 10).text().contains("Delete session?"));
        assert_eq!(picker.handle(key(KeyCode::Tab)), Pick::Ignore);
        assert_eq!(picker.handle(key(KeyCode::Down)), Pick::Ignore);
        all.reverse();
        picker.refresh(all.to_vec());
        assert_eq!(
            picker.handle(key(KeyCode::Enter)),
            Pick::Delete(all[1].id.clone(), 3)
        );
        picker.handle(key(KeyCode::Backspace));
        all[1].seq += 1;
        picker.refresh(all.to_vec());
        assert!(matches!(
            picker.delete,
            Some(DeletePrompt::Blocked(ref msg)) if msg == "Session changed. Deletion cancelled."
        ));
        let text = picker.frame(96, 10).text();
        assert!(text.contains("Session changed. Deletion cancelled."));
        assert!(text.contains("Esc cancel"));
        assert!(!text.contains("Delete session?"));
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Redraw);
        assert!(picker.delete.is_none());
        assert_eq!(picker.focused().unwrap().id, all[1].id);
        picker.handle(key(KeyCode::Backspace));
        picker.handle(key(KeyCode::Esc));
        assert_eq!(
            picker.handle(key(KeyCode::Enter)),
            Pick::Open(all[1].id.clone())
        );
    }

    #[test]
    fn esc_dismisses_blocked_delete_on_first_row_without_exiting() {
        for (current, connected, running, reason) in [
            (
                Some("0123456789abcdef"),
                0,
                None,
                "Cannot delete the current session",
            ),
            (None, 1, None, "Session has connected clients"),
            (
                None,
                0,
                Some("turn".to_string()),
                "Session has running or queued work",
            ),
        ] {
            for delete_key in [KeyCode::Backspace, KeyCode::Delete] {
                let mut sessions = fixture();
                sessions[0].connected = connected;
                sessions[0].running = running.clone();
                let mut picker = Picker::new(sessions.to_vec(), current, None);
                assert_eq!(picker.selected, 0);
                assert_eq!(picker.handle(key(delete_key)), Pick::Redraw);
                let text = picker.frame(96, 10).text();
                assert!(text.contains(reason), "{reason}: {text}");
                assert!(text.contains("Esc cancel"), "{text}");
                assert!(!text.contains("Delete session?"), "{text}");
                // Release and unhandled chords do not clear the warning.
                assert_eq!(
                    picker.handle(key_kind(
                        KeyCode::Esc,
                        KeyModifiers::NONE,
                        KeyEventKind::Release
                    )),
                    Pick::Ignore
                );
                assert!(picker.delete.is_some());
                assert_eq!(
                    picker.handle(key_kind(
                        KeyCode::Char('c'),
                        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                        KeyEventKind::Press
                    )),
                    Pick::Ignore
                );
                assert!(picker.delete.is_some());
                assert_eq!(picker.handle(ctrl('d')), Pick::Ignore);
                assert!(picker.delete.is_some());
                // First Esc dismisses the blocked warning and stays in resume.
                assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Redraw);
                assert!(picker.delete.is_none());
                assert!(!picker.frame(96, 10).text().contains(reason));
                // Second Esc exits resume.
                assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Cancel);
            }
        }
        // Failed RPC deletion also enters dismissible Blocked state.
        let mut sessions = fixture();
        sessions[0].connected = 0;
        let mut picker = Picker::new(sessions.to_vec(), None, None);
        picker.fail_delete("backend refused deletion");
        let text = picker.frame(96, 10).text();
        assert!(text.contains("backend refused deletion"));
        assert!(text.contains("Esc cancel"));
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Redraw);
        assert!(picker.delete.is_none());
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Cancel);
        // Active typing clears Blocked while filtering.
        picker.fail_delete("temporary error");
        assert_eq!(picker.handle(key(KeyCode::Char('d'))), Pick::Redraw);
        assert!(picker.delete.is_none());
        assert_eq!(picker.query.text, "d");
        // Refresh keeping the focused session preserves Blocked; losing focus clears it.
        picker.handle(ctrl('u'));
        picker.fail_delete("still blocked");
        picker.refresh(sessions.to_vec());
        assert!(picker.delete.is_some());
        picker.refresh(vec![sessions[1].clone()]);
        assert!(picker.delete.is_none());
    }

    #[test]
    fn repeated_esc_or_ctrl_keys_never_close_picker() {
        let mut sessions = fixture();
        sessions[0].connected = 0;
        let mut picker = Picker::new(sessions.to_vec(), None, None);
        // Cancel Confirm with Press, then immediately receive Repeat: must not exit.
        assert_eq!(picker.handle(key(KeyCode::Backspace)), Pick::Redraw);
        assert_eq!(
            picker.handle(key_kind(
                KeyCode::Esc,
                KeyModifiers::NONE,
                KeyEventKind::Repeat
            )),
            Pick::Ignore
        );
        assert!(matches!(picker.delete, Some(DeletePrompt::Confirm(_))));
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Redraw);
        assert!(picker.delete.is_none());
        assert_eq!(
            picker.handle(key_kind(
                KeyCode::Esc,
                KeyModifiers::NONE,
                KeyEventKind::Repeat
            )),
            Pick::Ignore
        );
        // Cancel Blocked with Press, then immediately receive Repeat: must not exit.
        picker.fail_delete("Cannot delete the current session");
        assert_eq!(
            picker.handle(key_kind(
                KeyCode::Esc,
                KeyModifiers::NONE,
                KeyEventKind::Repeat
            )),
            Pick::Ignore
        );
        assert!(matches!(picker.delete, Some(DeletePrompt::Blocked(_))));
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Redraw);
        assert!(picker.delete.is_none());
        for repeat in [
            key_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Repeat),
            key_kind(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                KeyEventKind::Repeat,
            ),
            key_kind(
                KeyCode::Char('d'),
                KeyModifiers::CONTROL,
                KeyEventKind::Repeat,
            ),
        ] {
            assert_eq!(picker.handle(repeat), Pick::Ignore);
        }
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Cancel);
    }

    #[test]
    fn esc_clears_search_query_before_closing_and_allows_exit_after_delete() {
        let mut sessions = fixture();
        sessions[0].connected = 0;
        let mut picker = Picker::new(sessions.to_vec(), None, None);
        picker.handle(Event::Paste("第二".into()));
        assert_eq!(picker.focused().unwrap().id, sessions[1].id);
        assert!(picker.frame(96, 10).text().contains("Esc clear"));
        assert!(picker.frame(60, 10).text().contains("Esc clear"));
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Redraw);
        assert!(picker.query.text.is_empty());
        assert_eq!(picker.focused().unwrap().id, sessions[1].id);
        assert!(picker.frame(96, 10).text().contains("Esc close"));
        assert_eq!(
            picker.handle(key_kind(
                KeyCode::Esc,
                KeyModifiers::NONE,
                KeyEventKind::Repeat
            )),
            Pick::Ignore
        );
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Cancel);
        // Completed deletion leaves notice "Session deleted", where a single Esc closes resume.
        picker.removed(&sessions[0].id);
        assert!(picker.frame(96, 10).text().contains("Session deleted"));
        assert_eq!(picker.handle(key(KeyCode::Esc)), Pick::Cancel);
    }
}
