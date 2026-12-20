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
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::protocol::{MAX_PROMPT_BYTES, Snapshot, Status, Summary, safe_text};

const MAX_PROMPT_CHARS: usize = 600;
const MAX_OUTPUT_CHARS: usize = 3000;
const MAX_PROMPT_LINES: usize = 3;
const MAX_OUTPUT_LINES: usize = 12;
const MAX_INLINE_CHARS: usize = 256;
const MAX_COMPOSER_LINES: usize = 5;
const MIN_PREFIX_CONTENT: usize = 8;
const SCROLL_STEP: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Submit(String),
    Cancel,
    Detach,
    Redraw,
}

pub(crate) struct Terminal {
    screen: Screen,
    state: State,
}

impl Terminal {
    pub(crate) fn enter() -> Result<Self> {
        let screen = Screen::enter()?;
        Ok(Self {
            screen,
            state: State::default(),
        })
    }

    pub(crate) fn draw(
        &mut self,
        snapshot: &Snapshot,
        connected: usize,
        notice: &str,
    ) -> Result<()> {
        let (width, height) = terminal_size();
        let frame = self.state.frame(snapshot, connected, notice, width, height);
        self.screen.draw(frame)
    }

    pub(crate) async fn next_action(&mut self) -> Result<Action> {
        loop {
            let Some(event) = self.screen.next_event().await? else {
                return Ok(Action::Detach);
            };
            if let Some(action) = self.state.handle_event(event) {
                return Ok(action);
            }
        }
    }

    pub(crate) fn restore_draft(&mut self, text: String) {
        self.state.editor.restore(text);
    }
}

#[derive(Debug)]
struct State {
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
    fn handle_event(&mut self, event: Event) -> Option<Action> {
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

    fn frame(
        &mut self,
        snapshot: &Snapshot,
        connected: usize,
        notice: &str,
        width: usize,
        height: usize,
    ) -> Frame {
        let editor = &self.editor;
        let width = width.max(1);
        let height = height.max(1);

        let header_h = usize::from(height >= 2);
        let footer_h = usize::from(height >= 4);
        let status_h = usize::from(height >= 5);
        let notice_h = usize::from(height >= 6);
        let fixed = header_h + footer_h + status_h + notice_h;
        let remaining = height - fixed;

        let composer_prefix = if width >= 4 { "> " } else { "" };
        let composer_cont = if width >= 4 { "  " } else { "" };
        let prefix_width = UnicodeWidthStr::width(composer_prefix);
        let content_width = width.saturating_sub(prefix_width).max(1);
        let draft = layout_draft(&editor.text, editor.cursor, content_width);
        let desired_composer = draft.lines.len().clamp(1, MAX_COMPOSER_LINES);
        let composer_h = desired_composer
            .min(remaining.saturating_sub(1).max(1))
            .min(remaining);
        let body_h = remaining - composer_h;

        let transcript = transcript_lines(snapshot, width);
        let total = transcript.len();
        let max_scroll = if body_h == 0 {
            0
        } else {
            total.saturating_sub(body_h)
        };
        // A reader browsing older rows stays anchored at the top of their
        // viewport. A reader at the bottom continues to follow new output.
        let scroll_back = if self.scroll_back == 0 {
            0
        } else {
            max_scroll.saturating_sub(self.max_scroll.saturating_sub(self.scroll_back))
        };

        let mut rows: Vec<String> = Vec::with_capacity(height);

        if header_h > 0 {
            rows.push(header_line(snapshot, connected, width));
        }

        if body_h > 0 {
            let visible = total.min(body_h);
            let start = total.saturating_sub(visible + scroll_back);
            for _ in 0..(body_h - visible) {
                rows.push(String::new());
            }
            for line in transcript.iter().skip(start).take(visible) {
                rows.push(truncate_line(line, width));
            }
        }

        if status_h > 0 {
            rows.push(status_line(snapshot, width, scroll_back, max_scroll));
        }

        if notice_h > 0 {
            let text = if editor.limit_hit {
                format!(
                    "Input clipped at {MAX_PROMPT_BYTES} bytes. Edit before sending or Ctrl+U to clear."
                )
            } else {
                sanitize_inline(notice)
            };
            rows.push(truncate_line(&text, width));
        }

        let window_start = if draft.lines.len() <= composer_h {
            0
        } else {
            draft
                .cursor_line
                .saturating_sub(composer_h.saturating_sub(1))
                .min(draft.lines.len() - composer_h)
        };
        let composer_row = rows.len();
        let mut cursor = None;
        for i in 0..composer_h {
            let index = window_start + i;
            let prefix = if i == 0 {
                composer_prefix
            } else {
                composer_cont
            };
            let line = draft.lines.get(index).map(String::as_str).unwrap_or("");
            rows.push(truncate_line(&format!("{prefix}{line}"), width));
            if index == draft.cursor_line {
                let col = (UnicodeWidthStr::width(prefix) + draft.cursor_col).min(width - 1);
                cursor = Some((col as u16, (composer_row + i) as u16));
            }
        }
        if cursor.is_none() && composer_h > 0 {
            cursor = Some((0, (composer_row + composer_h - 1) as u16));
        }

        if footer_h > 0 {
            rows.push(footer_line(width));
        }

        while rows.len() < height {
            rows.push(String::new());
        }
        rows.truncate(height);

        self.scroll_back = scroll_back;
        self.max_scroll = max_scroll;
        self.page = body_h.max(1);
        Frame {
            lines: rows,
            cursor,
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

fn header_line(snapshot: &Snapshot, connected: usize, width: usize) -> String {
    truncate_line(
        &format!(
            "xh | mode simulated | conn {connected} | session {} | seq {} | title {}",
            sanitize_inline(&snapshot.id),
            snapshot.seq,
            sanitize_inline(&snapshot.title),
        ),
        width,
    )
}

fn status_line(snapshot: &Snapshot, width: usize, scroll_back: usize, max_scroll: usize) -> String {
    let mut queued = 0usize;
    let mut running = 0usize;
    let mut completed = 0usize;
    let mut cancelled = 0usize;
    let mut interrupted = 0usize;
    for turn in &snapshot.turns {
        match turn.status {
            Status::Queued => queued += 1,
            Status::Running => running += 1,
            Status::Completed => completed += 1,
            Status::Cancelled => cancelled += 1,
            Status::Interrupted => interrupted += 1,
        }
    }
    let mut line = format!(
        "tasks {} | queued {queued} running {running} completed {completed} cancelled {cancelled} interrupted {interrupted}",
        snapshot.turns.len()
    );
    if scroll_back > 0 {
        line = format!("scroll {scroll_back}/{max_scroll} | {line}");
    }
    truncate_line(&line, width)
}

fn footer_line(width: usize) -> String {
    truncate_line(
        "Enter send | Ctrl+C cancel | Ctrl+D detach | PgUp/PgDn scroll | /cancel /detach",
        width,
    )
}

fn transcript_lines(snapshot: &Snapshot, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for turn in &snapshot.turns {
        let prompt_raw = take_head_chars(&turn.prompt, MAX_PROMPT_CHARS);
        let prompt = safe_text(&prompt_raw);
        let prompt = prompt.trim_end_matches('\n');
        let prefix = format!("[{}] you: ", turn.status);
        let mut prompt_lines = wrap_with_prefix(prompt, &prefix, "  ", width);
        if prompt_lines.len() > MAX_PROMPT_LINES {
            prompt_lines = cap_head(prompt_lines, MAX_PROMPT_LINES, width);
        }
        lines.extend(prompt_lines);

        let (out_raw, clipped) = take_tail_chars(&turn.output, MAX_OUTPUT_CHARS);
        let out = safe_text(&out_raw);
        let out = out.trim_end_matches('\n');
        if !out.is_empty() {
            let mut output_lines = wrap_with_prefix(out, "  xh: ", "      ", width);
            if output_lines.len() > MAX_OUTPUT_LINES {
                output_lines = cap_tail(output_lines, MAX_OUTPUT_LINES, width);
            }
            if clipped {
                let limit = MAX_OUTPUT_LINES.saturating_sub(1);
                if output_lines.len() > limit {
                    output_lines = cap_tail(output_lines, limit, width);
                }
                output_lines.insert(0, truncate_line("  ...", width));
            }
            lines.extend(output_lines);
        }
    }
    lines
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

fn take_tail_chars(raw: &str, max: usize) -> (String, bool) {
    match raw.char_indices().rev().nth(max) {
        None => (raw.to_owned(), false),
        Some((index, ch)) => (raw[index + ch.len_utf8()..].to_owned(), true),
    }
}

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        let expanded = raw_line.replace('\t', "    ");
        if expanded.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        let mut used = 0usize;
        for ch in expanded.chars() {
            if ch.is_control() {
                continue;
            }
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cw > width {
                continue;
            }
            if used > 0 && used + cw > width {
                out.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push(ch);
            used += cw;
        }
        out.push(line);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn wrap_with_prefix(
    text: &str,
    first_prefix: &str,
    cont_prefix: &str,
    width: usize,
) -> Vec<String> {
    let width = width.max(1);
    let first_width = UnicodeWidthStr::width(first_prefix);
    let use_prefix = first_width + MIN_PREFIX_CONTENT <= width;
    let (first, cont, content_width) = if use_prefix {
        let cont = if UnicodeWidthStr::width(cont_prefix) < width {
            cont_prefix
        } else {
            ""
        };
        (first_prefix, cont, width - first_width)
    } else {
        ("", "", width)
    };
    wrap_plain(text, content_width.max(1))
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let prefix = if i == 0 { first } else { cont };
            truncate_line(&format!("{prefix}{line}"), width)
        })
        .collect()
}

fn cap_head(mut lines: Vec<String>, max_lines: usize, width: usize) -> Vec<String> {
    if lines.len() <= max_lines {
        return lines;
    }
    lines.truncate(max_lines);
    if let Some(last) = lines.last_mut() {
        *last = append_ellipsis(last, width);
    }
    lines
}

fn cap_tail(lines: Vec<String>, max_lines: usize, width: usize) -> Vec<String> {
    if lines.len() <= max_lines {
        return lines;
    }
    if max_lines == 0 {
        return Vec::new();
    }
    if max_lines == 1 {
        return vec![append_ellipsis(
            lines.last().map(String::as_str).unwrap_or(""),
            width,
        )];
    }
    let mut out = Vec::with_capacity(max_lines);
    out.push(truncate_line("…", width));
    let keep = max_lines - 1;
    out.extend(lines[lines.len() - keep..].iter().cloned());
    out
}

fn append_ellipsis(line: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = truncate_plain(line, width - 1);
    out.push('…');
    out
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

struct DraftLayout {
    lines: Vec<String>,
    cursor_line: usize,
    cursor_col: usize,
}

fn layout_draft(text: &str, cursor: usize, width: usize) -> DraftLayout {
    let width = width.max(1);
    let mut cursor = cursor.min(text.len());
    while cursor > 0 && !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_width = 0usize;
    let mut cursor_pos: Option<(usize, usize)> = None;

    for (index, ch) in text.char_indices() {
        if cursor_pos.is_none() && index == cursor {
            cursor_pos = Some((lines.len(), line_width));
        }
        if ch == '\n' {
            lines.push(std::mem::take(&mut line));
            line_width = 0;
            continue;
        }
        let cw = if ch == '\t' {
            4
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        };
        if ch.is_control() || cw > width {
            continue;
        }
        if line_width > 0 && line_width + cw > width {
            let old_line = lines.len();
            lines.push(std::mem::take(&mut line));
            if let Some((cl, cc)) = cursor_pos
                && cl == old_line
                && cc == line_width
            {
                cursor_pos = Some((old_line + 1, 0));
            }
            line_width = 0;
        }
        if ch == '\t' {
            line.push_str("    ");
        } else {
            line.push(ch);
        }
        line_width += cw;
    }
    if cursor_pos.is_none() {
        cursor_pos = Some((lines.len(), line_width));
    }
    lines.push(line);
    let (cursor_line, cursor_col) = cursor_pos.unwrap_or((0, 0));
    let cursor_line = cursor_line.min(lines.len() - 1);
    DraftLayout {
        lines,
        cursor_line,
        cursor_col,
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
    use crate::protocol::Turn;
    use crossterm::event::{KeyEvent, MouseEvent};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn turn(id: &str, prompt: &str, output: &str, status: Status) -> Turn {
        Turn {
            id: id.to_string(),
            prompt: prompt.to_string(),
            output: output.to_string(),
            status,
        }
    }

    fn snapshot(turns: Vec<Turn>) -> Snapshot {
        Snapshot {
            id: "sess-1".to_string(),
            title: "demo".to_string(),
            seq: 7,
            turns,
        }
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
    fn paste_event_and_scroll_events() {
        let mut state = State::default();
        assert_eq!(
            state.handle_event(Event::Paste("hi\x1b[31m".to_string())),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "hi[31m");
        assert_eq!(state.handle_event(Event::Paste(String::new())), None);
        assert_eq!(
            state.handle_event(Event::Resize(20, 5)),
            Some(Action::Redraw)
        );

        let snap = snapshot(vec![turn(
            "t1",
            "question",
            &"line\n".repeat(40),
            Status::Completed,
        )]);
        state.frame(&snap, 2, "", 40, 10);
        assert!(state.max_scroll > 0);

        let scroll_up = || {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        let scroll_down = || {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        assert_eq!(state.handle_event(scroll_up()), Some(Action::Redraw));
        assert_eq!(state.scroll_back, SCROLL_STEP.min(state.max_scroll));
        assert_eq!(state.handle_event(scroll_down()), Some(Action::Redraw));
        assert_eq!(state.scroll_back, 0);
        assert_eq!(state.handle_event(scroll_down()), None);

        for _ in 0..100 {
            state.handle_event(key(KeyCode::PageUp));
        }
        assert_eq!(state.scroll_back, state.max_scroll);
        assert_eq!(state.handle_event(key(KeyCode::PageUp)), None);

        let small = snapshot(vec![turn("t1", "q", "short", Status::Completed)]);
        state.frame(&small, 2, "", 40, 10);
        assert_eq!(state.scroll_back, 0);
    }

    #[test]
    fn frame_shows_conversation_status_counts_and_cursor() {
        let snap = Snapshot {
            id: "sess-42".to_string(),
            title: "demo".to_string(),
            seq: 9,
            turns: vec![
                turn("t1", "first prompt", "first output", Status::Completed),
                turn("t2", "second prompt", "working...", Status::Running),
                turn("t3", "third prompt", "", Status::Queued),
            ],
        };
        let mut state = State::default();
        state.editor.restore("abc".to_string());
        let frame = state.frame(&snap, 3, "notice here", 80, 12);
        assert_frame_safe(&frame, 80, 12);
        let joined = frame.lines.join("\n");
        assert!(joined.contains("session sess-42"));
        assert!(joined.contains("conn 3"));
        assert!(joined.contains("mode simulated"));
        assert!(joined.contains("title demo"));
        assert!(joined.contains("seq 9"));
        assert!(joined.contains("tasks 3"));
        assert!(joined.contains("queued 1"));
        assert!(joined.contains("running 1"));
        assert!(joined.contains("completed 1"));
        assert!(joined.contains("cancelled 0"));
        assert!(joined.contains("interrupted 0"));
        assert!(joined.contains("[completed] you: first prompt"));
        assert!(joined.contains("  xh: first output"));
        assert!(joined.contains("[running] you: second prompt"));
        assert!(joined.contains("  xh: working..."));
        assert!(joined.contains("[queued] you: third prompt"));
        assert!(joined.contains("notice here"));
        assert!(joined.contains("> abc"));
        assert!(joined.contains("Enter send"));
        assert_eq!(frame.cursor, Some((5, 10)));
    }

    #[test]
    fn simulated_mode_is_independent_of_title() {
        let sim = Snapshot {
            id: "sim-1".to_string(),
            title: "模拟模式".to_string(),
            seq: 0,
            turns: Vec::new(),
        };
        let mut state = State::default();
        let frame = state.frame(&sim, 0, "", 80, 6);
        let joined = frame.lines.join("\n");
        assert!(joined.contains("mode simulated"));
        assert!(joined.contains("session sim-1"));

        let live = Snapshot {
            id: "abc".to_string(),
            title: "real".to_string(),
            seq: 0,
            turns: Vec::new(),
        };
        let frame = state.frame(&live, 0, "", 80, 6);
        assert!(frame.lines.join("\n").contains("mode simulated"));
    }

    #[test]
    fn ansi_control_characters_never_reach_frame_lines() {
        let evil = "\x1b[2J\x1b[31mRED\x07\r\nline2\tend";
        let snap = Snapshot {
            id: "id\x1b[31m".to_string(),
            title: "title\x1b[2J".to_string(),
            seq: 1,
            turns: vec![turn(
                "t",
                &format!("prompt {evil}"),
                &format!("output {evil}"),
                Status::Completed,
            )],
        };
        let mut state = State::default();
        state.editor.restore("draft\x1b[2J".to_string());
        let frame = state.frame(&snap, 1, &format!("notice {evil}"), 40, 12);
        assert_frame_safe(&frame, 40, 12);
        let joined = frame.lines.join("\n");
        assert!(joined.contains("RED"));
        assert!(!joined.contains('\x1b'));
        assert!(!joined.contains('\x07'));
        assert!(!joined.contains('\r'));
    }

    #[test]
    fn long_output_is_truncated_with_ellipsis() {
        let long_output = "x".repeat(MAX_OUTPUT_CHARS + 500);
        let snap = snapshot(vec![turn("t", "p", &long_output, Status::Completed)]);
        let mut state = State::default();
        let frame = state.frame(&snap, 0, "", 20, 20);
        assert_frame_safe(&frame, 20, 20);
        assert!(frame.lines.join("\n").contains("..."));
    }

    #[test]
    fn narrow_unicode_sizes_never_overflow_or_panic() {
        let snap = Snapshot {
            id: "s".to_string(),
            title: "标题".to_string(),
            seq: 1,
            turns: vec![turn(
                "t",
                "你好世界",
                "输出很长的内容\n第二行",
                Status::Running,
            )],
        };
        for width in 1..=14usize {
            for height in 1..=8usize {
                let mut state = State::default();
                state.editor.restore("草稿abc".to_string());
                let frame = state.frame(&snap, 1, "提示", width, height);
                assert_frame_safe(&frame, width, height);
                assert!(frame.cursor.is_some());
            }
        }
    }

    #[test]
    fn scrolling_reveals_older_lines_and_clamps() {
        let turns = (0..5)
            .map(|i| {
                turn(
                    &format!("t{i}"),
                    &format!("prompt {i}"),
                    &format!("output {i}"),
                    Status::Completed,
                )
            })
            .collect();
        let snap = snapshot(turns);
        let mut state = State::default();
        let bottom = state.frame(&snap, 0, "", 50, 10);
        let bottom_text = bottom.lines.join("\n");
        assert!(bottom_text.contains("prompt 4"));
        assert!(!bottom_text.contains("prompt 0"));
        assert_eq!(state.max_scroll, 5);

        state.scroll_back = state.max_scroll;
        let top = state.frame(&snap, 0, "", 50, 10);
        let top_text = top.lines.join("\n");
        assert!(top_text.contains("prompt 0"));
        assert!(top_text.contains("scroll 5/5"));

        let mut newer = snap.clone();
        newer
            .turns
            .push(turn("5", "new task", "new reply", Status::Completed));
        let unchanged = state.frame(&newer, 2, "", 50, 10);
        assert_eq!(top.lines[1..6], unchanged.lines[1..6]);
        let mut other = State::default();
        let bottom = other.frame(&newer, 2, "", 50, 10);
        assert!(bottom.lines.join("\n").contains("new reply"));
    }

    #[test]
    fn composer_wraps_and_keeps_cursor_visible() {
        let snap = snapshot(Vec::new());
        let mut state = State::default();
        state.editor.restore("a".repeat(200));
        let frame = state.frame(&snap, 0, "", 20, 20);
        assert_frame_safe(&frame, 20, 20);
        assert_eq!(frame.cursor, Some((4, 18)));

        state.editor.restore("ab\ncd".to_string());
        let frame = state.frame(&snap, 0, "", 20, 10);
        assert_frame_safe(&frame, 20, 10);
        assert_eq!(frame.cursor, Some((4, 8)));
    }

    #[test]
    fn draft_layout_maps_wrap_boundary_cursor() {
        let layout = layout_draft("abcd", 2, 2);
        assert_eq!(layout.lines, vec!["ab".to_string(), "cd".to_string()]);
        assert_eq!(layout.cursor_line, 1);
        assert_eq!(layout.cursor_col, 0);

        let layout = layout_draft("ab\ncd", 3, 10);
        assert_eq!(layout.lines, vec!["ab".to_string(), "cd".to_string()]);
        assert_eq!(layout.cursor_line, 1);
        assert_eq!(layout.cursor_col, 0);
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
