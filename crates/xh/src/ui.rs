use futures_core::Stream;
use std::future::poll_fn;
use std::io::{self, IsTerminal, Write};
use tokio::signal::unix::{Signal, SignalKind, signal};

use anyhow::{Context, Result};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::terminal::{
    self, BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use unicode_width::UnicodeWidthChar;

use crate::protocol::Summary;

const MAX_INLINE_CHARS: usize = 256;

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
