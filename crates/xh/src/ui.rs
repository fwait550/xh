use futures_core::Stream;
use std::future::poll_fn;
use std::io::{self, IsTerminal, Write};
use tokio::signal::unix::{Signal, SignalKind, signal};

use anyhow::{Context, Result};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::terminal::{
    self, BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use unicode_width::UnicodeWidthChar;

use crate::protocol::{MAX_PROMPT_BYTES, Summary};

const MAX_INLINE_CHARS: usize = 256;
const SCROLL_STEP: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Submit(String),
    Cancel,
    Detach,
    Redraw,
}

#[derive(Debug)]
pub struct State {
    editor: Editor,
    scroll_back: usize,
    max_scroll: usize,
    page: usize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            editor: Editor::default(),
            scroll_back: 0,
            max_scroll: 0,
            page: 1,
        }
    }
}

impl State {
    pub fn handle_event(&mut self, event: Event) -> Option<Action> {
        match event {
            Event::Key(key) => self.handle_key(key),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll_up(SCROLL_STEP),
                MouseEventKind::ScrollDown => self.scroll_down(SCROLL_STEP),
                _ => None,
            },
            Event::Paste(text) => self.editor.insert_text(&text).then_some(Action::Redraw),
            Event::Resize(_, _) => Some(Action::Redraw),
            _ => None,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && !alt {
            match key.code {
                KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c') => return Some(Action::Cancel),
                KeyCode::Char(c) if c.eq_ignore_ascii_case(&'d') => return Some(Action::Detach),
                KeyCode::Char(c) if c.eq_ignore_ascii_case(&'u') => {
                    self.editor.clear();
                    return Some(Action::Redraw);
                }
                KeyCode::Char(c) if c.eq_ignore_ascii_case(&'a') => {
                    return self.editor.move_home().then_some(Action::Redraw);
                }
                KeyCode::Char(c) if c.eq_ignore_ascii_case(&'e') => {
                    return self.editor.move_end().then_some(Action::Redraw);
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Enter => self.editor.submit(),
            KeyCode::Char('\r' | '\n') if !ctrl && !alt => self.editor.submit(),
            KeyCode::Backspace => self.editor.backspace().then_some(Action::Redraw),
            KeyCode::Delete => self.editor.delete().then_some(Action::Redraw),
            KeyCode::Left => self.editor.move_left().then_some(Action::Redraw),
            KeyCode::Right => self.editor.move_right().then_some(Action::Redraw),
            KeyCode::Home => self.editor.move_home().then_some(Action::Redraw),
            KeyCode::End => self.editor.move_end().then_some(Action::Redraw),
            KeyCode::Up => self.scroll_up(1),
            KeyCode::Down => self.scroll_down(1),
            KeyCode::PageUp => {
                let page = self.page.max(1);
                self.scroll_up(page)
            }
            KeyCode::PageDown => {
                let page = self.page.max(1);
                self.scroll_down(page)
            }
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                self.editor.insert_char(c).then_some(Action::Redraw)
            }
            _ => None,
        }
    }

    fn scroll_up(&mut self, amount: usize) -> Option<Action> {
        if self.max_scroll == 0 {
            return None;
        }
        let next = self.scroll_back.saturating_add(amount).min(self.max_scroll);
        if next == self.scroll_back {
            None
        } else {
            self.scroll_back = next;
            Some(Action::Redraw)
        }
    }

    fn scroll_down(&mut self, amount: usize) -> Option<Action> {
        let next = self.scroll_back.saturating_sub(amount);
        if next == self.scroll_back {
            None
        } else {
            self.scroll_back = next;
            Some(Action::Redraw)
        }
    }
}

#[derive(Debug, Default)]
struct Editor {
    text: String,
    cursor: usize,
    limit_hit: bool,
}

impl Editor {
    fn insert_char(&mut self, c: char) -> bool {
        if c.is_control() {
            return false;
        }
        if self.text.len() + c.len_utf8() > MAX_PROMPT_BYTES {
            if self.limit_hit {
                return false;
            }
            self.limit_hit = true;
            return true;
        }
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.limit_hit = false;
        true
    }

    fn insert_text(&mut self, raw: &str) -> bool {
        let clean = sanitize_input(raw);
        if clean.is_empty() {
            return false;
        }
        let end = clean.floor_char_boundary(MAX_PROMPT_BYTES.saturating_sub(self.text.len()));
        let was_limited = self.limit_hit;
        self.limit_hit = end < clean.len();
        self.text.insert_str(self.cursor, &clean[..end]);
        self.cursor += end;
        end > 0 || self.limit_hit != was_limited
    }

    fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = prev_boundary(&self.text, self.cursor);
        self.text.remove(prev);
        self.cursor = prev;
        self.limit_hit = false;
        true
    }

    fn delete(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        self.text.remove(self.cursor);
        self.limit_hit = false;
        true
    }

    fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = prev_boundary(&self.text, self.cursor);
        true
    }

    fn move_right(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        self.cursor = next_boundary(&self.text, self.cursor);
        true
    }

    fn move_home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        true
    }

    fn move_end(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        self.cursor = self.text.len();
        true
    }

    fn submit(&mut self) -> Option<Action> {
        let trimmed = self.text.trim();
        if self.limit_hit || trimmed.is_empty() {
            return None;
        }
        if trimmed == "/detach" {
            self.clear();
            return Some(Action::Detach);
        }
        if trimmed == "/cancel" {
            self.clear();
            return Some(Action::Cancel);
        }
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.limit_hit = false;
        Some(Action::Submit(text))
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.limit_hit = false;
    }

    #[cfg(test)]
    fn restore(&mut self, text: String) {
        self.text = sanitize_input(&text);
        self.cursor = self.text.len();
        self.limit_hit = false;
    }
}

fn prev_boundary(text: &str, index: usize) -> usize {
    text.floor_char_boundary(index.saturating_sub(1))
}

fn next_boundary(text: &str, index: usize) -> usize {
    text.ceil_char_boundary(index + 1)
}

fn sanitize_input(raw: &str) -> String {
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
        .chars()
        .filter(|&c| c == '\n' || !c.is_control())
        .collect()
}

struct Screen {
    stdout: io::Stdout,
    events: EventStream,
    previous: Vec<String>,
    terminate: Signal,
    hangup: Signal,
}

impl Screen {
    fn enter() -> Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            anyhow::bail!("xh requires an interactive terminal");
        }
        let terminate = signal(SignalKind::terminate())?;
        let hangup = signal(SignalKind::hangup())?;
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        let mut screen = Self {
            stdout: io::stdout(),
            events: EventStream::new(),
            previous: Vec::new(),
            terminate,
            hangup,
        };
        crossterm::execute!(
            screen.stdout,
            EnterAlternateScreen,
            DisableLineWrap,
            EnableMouseCapture,
            EnableBracketedPaste,
            Hide
        )
        .context("enter terminal screen")?;
        Ok(screen)
    }

    async fn next_event(&mut self) -> Result<Option<Event>> {
        let event = tokio::select! {
            _ = self.terminate.recv() => None,
            _ = self.hangup.recv() => None,
            _ = tokio::signal::ctrl_c() => None,
            event = poll_fn(|cx| std::pin::Pin::new(&mut self.events).poll_next(cx)) => event.transpose().context("read terminal input")?,
        };
        if matches!(event, Some(Event::Resize(..))) {
            self.previous.clear();
        }
        Ok(event)
    }

    fn draw(&mut self, frame: Frame) -> Result<()> {
        let mut out: Vec<u8> = Vec::new();
        crossterm::queue!(out, BeginSynchronizedUpdate)?;
        for (row, line) in frame.lines.iter().enumerate() {
            if self.previous.get(row) == Some(line) {
                continue;
            }
            crossterm::queue!(out, MoveTo(0, row as u16), Clear(ClearType::UntilNewLine))?;
            out.extend_from_slice(line.as_bytes());
        }
        match frame.cursor {
            Some((col, row)) => crossterm::queue!(out, MoveTo(col, row), Show)?,
            None => crossterm::queue!(out, Hide)?,
        }
        crossterm::queue!(out, EndSynchronizedUpdate)?;
        self.stdout.write_all(&out).context("write frame")?;
        self.stdout.flush().context("flush frame")?;
        self.previous = frame.lines;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = crossterm::execute!(
            self.stdout,
            Show,
            DisableBracketedPaste,
            DisableMouseCapture,
            EnableLineWrap,
            LeaveAlternateScreen
        );
        let _ = self.stdout.flush();
        let _ = terminal::disable_raw_mode();
    }
}

fn terminal_size() -> (usize, usize) {
    match terminal::size() {
        Ok((width, height)) => (usize::from(width.max(1)), usize::from(height.max(1))),
        Err(_) => (80, 24),
    }
}

struct Frame {
    lines: Vec<String>,
    cursor: Option<(u16, u16)>,
}

fn sanitize_inline(raw: &str) -> String {
    let text: String = raw
        .chars()
        .take(MAX_INLINE_CHARS + 1)
        .filter_map(|c| match c {
            '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    take_head_chars(&text, MAX_INLINE_CHARS)
}

fn take_head_chars(raw: &str, max: usize) -> String {
    match raw.char_indices().nth(max) {
        None => raw.to_owned(),
        Some((index, _)) => format!("{}…", &raw[..index]),
    }
}

fn truncate_plain(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > width {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out
}

fn truncate_line(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut plain =
        String::with_capacity(text.len().min(width.saturating_mul(4).saturating_add(8)));
    let mut used = 0usize;
    let mut overflow = false;
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > width {
            overflow = true;
            break;
        }
        plain.push(ch);
        used += cw;
    }
    if overflow {
        let mut out = truncate_plain(text, width - 1);
        out.push('…');
        out
    } else {
        plain
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PickOutcome {
    None,
    Redraw,
    Cancel,
    Select(usize),
}

pub(crate) async fn pick(sessions: &[Summary]) -> Result<Option<String>> {
    let mut screen = Screen::enter()?;
    let mut selected = 0;
    let mut dirty = true;
    loop {
        if dirty {
            let (width, height) = terminal_size();
            screen.draw(render_pick(sessions, selected, width, height))?;
        }
        let Some(event) = screen.next_event().await? else {
            return Ok(None);
        };
        dirty = match pick_event(event, &mut selected, sessions.len()) {
            PickOutcome::None => false,
            PickOutcome::Redraw => true,
            PickOutcome::Cancel => return Ok(None),
            PickOutcome::Select(index) => return Ok(Some(sessions[index].id.clone())),
        };
    }
}

fn pick_event(event: Event, selected: &mut usize, count: usize) -> PickOutcome {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            if key.code == KeyCode::Esc
                || (ctrl
                    && matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c') || c.eq_ignore_ascii_case(&'d')))
            {
                return PickOutcome::Cancel;
            }
            match key.code {
                KeyCode::Up if !ctrl && !alt => move_pick(selected, count, -1),
                KeyCode::Down if !ctrl && !alt => move_pick(selected, count, 1),
                KeyCode::Enter => {
                    if count == 0 {
                        PickOutcome::None
                    } else {
                        PickOutcome::Select((*selected).min(count - 1))
                    }
                }
                _ => PickOutcome::None,
            }
        }
        Event::Resize(_, _) => PickOutcome::Redraw,
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollUp => move_pick(selected, count, -1),
            MouseEventKind::ScrollDown => move_pick(selected, count, 1),
            _ => PickOutcome::None,
        },
        _ => PickOutcome::None,
    }
}

fn move_pick(selected: &mut usize, count: usize, delta: isize) -> PickOutcome {
    if count == 0 {
        return PickOutcome::None;
    }
    let current = (*selected).min(count - 1);
    let next = if delta < 0 {
        (current + count - 1) % count
    } else {
        (current + 1) % count
    };
    let changed = next != *selected;
    *selected = next;
    if changed {
        PickOutcome::Redraw
    } else {
        PickOutcome::None
    }
}

fn render_pick(sessions: &[Summary], selected: usize, width: usize, height: usize) -> Frame {
    let width = width.max(1);
    let height = height.max(1);
    let header_h = usize::from(height >= 2);
    let footer_h = usize::from(height >= 3);
    let body_h = height - header_h - footer_h;
    let mut rows: Vec<String> = Vec::with_capacity(height);

    if header_h > 0 {
        rows.push(truncate_line(
            &format!("xh sessions ({})", sessions.len()),
            width,
        ));
    }

    let selected = if sessions.is_empty() {
        0
    } else {
        selected.min(sessions.len() - 1)
    };
    let start = if sessions.len() <= body_h {
        0
    } else {
        (selected + 1)
            .saturating_sub(body_h)
            .min(sessions.len() - body_h)
    };
    if sessions.is_empty() {
        if body_h > 0 {
            rows.push(truncate_line("(no sessions)", width));
        }
    } else {
        let end = (start + body_h).min(sessions.len());
        for (index, session) in sessions.iter().enumerate().take(end).skip(start) {
            rows.push(pick_line(session, index == selected, width));
        }
    }

    while rows.len() < height - footer_h {
        rows.push(String::new());
    }
    if footer_h > 0 {
        rows.push(truncate_line(
            "Up/Down select | Enter open | Esc cancel",
            width,
        ));
    }
    while rows.len() < height {
        rows.push(String::new());
    }
    rows.truncate(height);
    Frame {
        lines: rows,
        cursor: None,
    }
}

fn pick_line(session: &Summary, selected: bool, width: usize) -> String {
    let marker = if selected { "> " } else { "  " };
    let title = sanitize_inline(&session.title);
    let running = session.running.as_ref().map_or_else(
        || "idle".into(),
        |id| format!("running {}", truncate_line(&sanitize_inline(id), 10)),
    );
    let title = truncate_line(&title, (width / 3).max(1));
    truncate_line(
        &format!(
            "{marker}{title} | {running} | queued {} | connected {} | {}",
            session.queued,
            session.connected,
            sanitize_inline(&session.id)
        ),
        width,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use unicode_width::UnicodeWidthStr;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn assert_frame_safe(frame: &Frame, width: usize, height: usize) {
        assert_eq!(frame.lines.len(), height);
        for line in &frame.lines {
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= width,
                "line {line:?} exceeds width {width}"
            );
            assert!(!line.chars().any(|c| c.is_control()), "line {line:?}");
        }
        if let Some((col, row)) = frame.cursor {
            assert!((col as usize) < width);
            assert!((row as usize) < height);
        }
    }

    #[test]
    fn editor_editing_and_unicode_cursor() {
        let mut editor = Editor::default();
        assert!(editor.insert_char('a'));
        assert!(editor.insert_char('你'));
        assert!(editor.insert_char('b'));
        assert_eq!(editor.text, "a你b");
        assert_eq!(editor.cursor, "a你b".len());
        assert!(editor.move_left());
        assert_eq!(editor.cursor, "a你".len());
        assert!(editor.insert_char('X'));
        assert_eq!(editor.text, "a你Xb");
        assert_eq!(editor.cursor, "a你X".len());
        assert!(editor.backspace());
        assert_eq!(editor.text, "a你b");
        assert_eq!(editor.cursor, "a你".len());
        assert!(editor.move_home());
        assert!(!editor.move_left());
        assert!(editor.delete());
        assert_eq!(editor.text, "你b");
        assert!(editor.move_end());
        assert!(!editor.move_right());
        assert!(!editor.delete());
        assert!(editor.move_left());
        assert!(editor.backspace());
        assert_eq!(editor.text, "b");
        assert_eq!(editor.cursor, 0);
        assert!(!editor.backspace());
    }

    #[test]
    fn paste_sanitizes_controls_and_normalizes_newlines() {
        let mut editor = Editor::default();
        assert!(editor.insert_text("hi\r\nthere\x1b[31m!\x07\tend"));
        assert_eq!(editor.text, "hi\nthere[31m!    end");
        assert!(!editor.text.chars().any(|c| c.is_control() && c != '\n'));
        assert_eq!(editor.cursor, editor.text.len());
        assert!(!editor.insert_text("\x1b\x07"));
        assert_eq!(editor.text, "hi\nthere[31m!    end");
    }

    #[test]
    fn paste_at_cursor_and_restore_round_trip() {
        let mut editor = Editor::default();
        editor.insert_text("hello");
        editor.move_home();
        assert!(editor.insert_text("你"));
        assert_eq!(editor.text, "你hello");
        assert_eq!(editor.cursor, "你".len());
        assert!(editor.insert_char('!'));
        assert_eq!(editor.text, "你!hello");

        let mut state = State::default();
        state.editor.restore("hi 你".to_string());
        assert_eq!(state.editor.text, "hi 你");
        assert_eq!(state.editor.cursor, "hi 你".len());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit("hi 你".to_string()))
        );
        assert!(state.editor.text.is_empty());
    }

    #[test]
    fn submit_empty_keeps_draft_and_commands_dispatch() {
        let mut state = State::default();
        assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
        state.editor.restore("   ".to_string());
        assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
        assert_eq!(state.editor.text, "   ");

        for ch in "hello".chars() {
            assert_eq!(
                state.handle_event(key(KeyCode::Char(ch))),
                Some(Action::Redraw)
            );
        }
        state.editor.clear();
        state.editor.restore("hello".to_string());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Submit("hello".to_string()))
        );
        assert!(state.editor.text.is_empty());

        state.editor.restore(" /cancel ".to_string());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Cancel)
        );
        assert!(state.editor.text.is_empty());

        state.editor.restore("/detach".to_string());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Detach)
        );
        assert!(state.editor.text.is_empty());
    }

    #[test]
    fn ctrl_c_cancels_without_losing_draft_and_ctrl_d_detaches() {
        let mut state = State::default();
        state.editor.restore("draft".to_string());
        assert_eq!(state.handle_event(ctrl('c')), Some(Action::Cancel));
        assert_eq!(state.editor.text, "draft");
        assert_eq!(state.handle_event(ctrl('d')), Some(Action::Detach));
        assert_eq!(state.editor.text, "draft");

        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(state.handle_event(release), None);
        assert_eq!(state.editor.text, "draft");

        state.editor.restore("abc".to_string());
        assert_eq!(state.handle_event(ctrl('a')), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, 0);
        assert_eq!(state.handle_event(ctrl('e')), Some(Action::Redraw));
        assert_eq!(state.editor.cursor, 3);
        assert_eq!(
            state.handle_event(Event::Resize(30, 10)),
            Some(Action::Redraw)
        );
    }

    #[test]
    fn input_limit_counts_bytes_and_clears_after_backspace() {
        let mut editor = Editor::default();
        let long = "a".repeat(MAX_PROMPT_BYTES + 5);
        assert!(editor.insert_text(&long));
        assert_eq!(editor.text.len(), MAX_PROMPT_BYTES);
        assert!(editor.limit_hit);
        assert_eq!(editor.submit(), None);
        assert!(!editor.insert_char('b'));
        assert!(!editor.insert_text("b"));
        assert!(editor.backspace());
        assert!(!editor.limit_hit);
        assert!(editor.insert_char('b'));
        assert!(!editor.limit_hit);
        assert_eq!(editor.text.len(), MAX_PROMPT_BYTES);

        if MAX_PROMPT_BYTES >= 3 {
            let mut cjk = Editor::default();
            let long_cjk = "你".repeat(MAX_PROMPT_BYTES / 3 + 2);
            assert!(cjk.insert_text(&long_cjk));
            assert!(cjk.limit_hit);
            assert_eq!(cjk.text.len(), (MAX_PROMPT_BYTES / 3) * 3);
            assert_eq!(cjk.text.chars().count(), MAX_PROMPT_BYTES / 3);
            assert_eq!(cjk.cursor, cjk.text.len());
        }
    }

    #[test]
    fn truncation_handles_wide_characters_and_controls() {
        assert_eq!(truncate_line("abc", 3), "abc");
        assert_eq!(truncate_line("abcd", 3), "ab…");
        assert_eq!(truncate_line("你好世界", 5), "你好…");
        assert_eq!(truncate_line("\x1b[31mred", 10), "[31mred");
        assert_eq!(truncate_line("abc", 0), "");
    }

    #[test]
    fn pick_event_selection_and_cancel() {
        let down = || key(KeyCode::Down);
        let up = || key(KeyCode::Up);
        let enter = || key(KeyCode::Enter);
        let mut selected = 0;
        assert_eq!(pick_event(down(), &mut selected, 2), PickOutcome::Redraw);
        assert_eq!(selected, 1);
        assert_eq!(pick_event(down(), &mut selected, 2), PickOutcome::Redraw);
        assert_eq!(selected, 0);
        assert_eq!(pick_event(up(), &mut selected, 2), PickOutcome::Redraw);
        assert_eq!(selected, 1);
        assert_eq!(
            pick_event(enter(), &mut selected, 2),
            PickOutcome::Select(1)
        );
        assert_eq!(
            pick_event(key(KeyCode::Esc), &mut selected, 2),
            PickOutcome::Cancel
        );
        assert_eq!(pick_event(ctrl('c'), &mut selected, 2), PickOutcome::Cancel);
        assert_eq!(pick_event(ctrl('d'), &mut selected, 2), PickOutcome::Cancel);

        let mut empty = 0;
        assert_eq!(pick_event(down(), &mut empty, 0), PickOutcome::None);
        assert_eq!(pick_event(enter(), &mut empty, 0), PickOutcome::None);
        assert_eq!(
            pick_event(Event::Resize(10, 3), &mut selected, 2),
            PickOutcome::Redraw
        );
    }

    #[test]
    fn pick_render_lists_sessions_and_sanitizes() {
        let sessions = vec![
            Summary {
                id: "a".to_string(),
                title: "first".to_string(),
                seq: 1,
                running: None,
                queued: 0,
                connected: 1,
            },
            Summary {
                id: "b".to_string(),
                title: "second\x1b[31m".to_string(),
                seq: 2,
                running: Some("task 1".to_string()),
                queued: 2,
                connected: 0,
            },
        ];
        let frame = render_pick(&sessions, 1, 80, 8);
        assert_frame_safe(&frame, 80, 8);
        assert!(frame.cursor.is_none());
        let joined = frame.lines.join("\n");
        assert!(joined.contains("xh sessions (2)"));
        assert!(joined.contains("first"));
        assert!(joined.contains("second[31m"));
        assert!(joined.contains("> second"));
        assert!(joined.contains("running task 1"));
        assert!(joined.contains("queued 2"));
        assert!(joined.contains("connected 0"));
        assert!(joined.contains("Up/Down select"));

        for width in 1..=8usize {
            for height in 1..=4usize {
                let frame = render_pick(&sessions, 1, width, height);
                assert_frame_safe(&frame, width, height);
            }
        }
        let empty = render_pick(&[], 0, 20, 5);
        assert_frame_safe(&empty, 20, 5);
        assert!(empty.lines.join("\n").contains("(no sessions)"));
    }
}
