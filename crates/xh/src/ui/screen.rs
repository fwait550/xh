//! Alternate-screen rendering, OS signals, selection painting, and key predicates.
#[cfg(windows)]
use super::windows;
use super::{ACTIVITY_DOT, Line, Tone, input, kitty, selection, transcript::Transcript};
use crate::theme::{DetectedTerminal, Palette, Theme};
use anyhow::{Context, Result};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
};
#[cfg(unix)]
use crossterm::event::{
    EnableBracketedPaste, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    self, BeginSynchronizedUpdate, Clear, ClearType, DisableLineWrap, EnableLineWrap,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use std::io::{self, IsTerminal, Write};
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};

const BLINK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

struct Signals {
    #[cfg(unix)]
    terminate: Signal,
    #[cfg(unix)]
    hangup: Signal,
    #[cfg(windows)]
    windows: windows::Signals,
}

impl Signals {
    fn new() -> Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            terminate: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            hangup: signal(SignalKind::hangup())?,
            #[cfg(windows)]
            windows: windows::Signals::new()?,
        })
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.terminate.recv() => {}
                _ = self.hangup.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        #[cfg(windows)]
        {
            self.windows.recv().await;
        }
    }
}

pub(super) struct Screen {
    stdout: io::Stdout,
    pub(super) input: input::Input,
    previous: Frame,
    pub(super) selection: selection::Selection,
    deferred: Option<Frame>,
    copies: tokio::task::JoinSet<Option<String>>,
    primary_copies: tokio::task::JoinSet<Option<String>>,
    paste: Option<futures_core::future::BoxFuture<'static, Result<Option<String>>>>,
    animation: tokio::time::Interval,
    dot_visible: bool,
    theme: Theme,
    detected: DetectedTerminal,
    #[cfg(unix)]
    mode_2031: bool,
    palette: Palette,
    kitty: Option<kitty::Kitty>,
    signals: Signals,
}

pub(crate) fn ensure_interactive() -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        anyhow::bail!("xh requires an interactive terminal");
    }
    Ok(())
}

struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = terminal::disable_raw_mode();
        }
    }
}

#[cfg(unix)]
fn probe_terminal(input: &mut input::Input, support: &mut kitty::Support) -> DetectedTerminal {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::{Mode, OFlags, open};
    use std::fs::File;
    use std::io::Read;
    use std::time::{Duration, Instant};

    // Put the graphics query before the existing theme/DA1 fence. Never wait
    // separately for it, even when the theme probe is skipped or times out.
    if *support == kitty::Support::Probe {
        let mut stdout = io::stdout().lock();
        if stdout
            .write_all(kitty::QUERY)
            .and_then(|_| stdout.flush())
            .is_ok()
        {
            input.expect_kitty_reply();
        }
    }
    if !Palette::should_probe() {
        return DetectedTerminal::default();
    }
    let Ok(fd) = open(
        "/dev/tty",
        OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return DetectedTerminal::default();
    };
    let mut tty = File::from(fd);
    let query = b"\x1b]11;?\x1b\\\x1b[?996n\x1b[c";
    let deadline = Instant::now() + Duration::from_millis(80);
    let mut written = 0;
    while written < query.len() {
        match tty.write(&query[written..]) {
            Ok(0) => return DetectedTerminal::default(),
            Ok(n) => written += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return DetectedTerminal::default();
                };
                let ts = Timespec {
                    tv_sec: remaining.as_secs() as _,
                    tv_nsec: remaining.subsec_nanos() as _,
                };
                match poll(&mut [PollFd::new(&tty, PollFlags::OUT)], Some(&ts)) {
                    Ok(0) => return DetectedTerminal::default(),
                    Ok(_) => continue,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return DetectedTerminal::default(),
                }
            }
            Err(_) => return DetectedTerminal::default(),
        }
    }
    let mut buf = Vec::with_capacity(128);
    let mut chunk = [0u8; 512];
    while buf.len() < 4096 {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let ts = Timespec {
            tv_sec: remaining.as_secs() as _,
            tv_nsec: remaining.subsec_nanos() as _,
        };
        match poll(&mut [PollFd::new(&tty, PollFlags::IN)], Some(&ts)) {
            Ok(0) => break,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => break,
        }
        match tty.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if crate::theme::parse_terminal_probe(&buf).1 {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }
    // Retain keys, paste and partial packets read alongside terminal replies.
    if input.consume_probe(&buf) {
        *support = kitty::Support::Enabled;
    }
    crate::theme::parse_terminal_probe(&buf).0
}

#[cfg(not(unix))]
fn probe_terminal(_: &mut input::Input, _: &mut kitty::Support) -> DetectedTerminal {
    DetectedTerminal::default()
}

impl Screen {
    pub(super) fn kitty_enabled(&self) -> bool {
        self.kitty.is_some()
    }

    pub(super) fn cell_pixels(&self) -> Option<(u16, u16)> {
        // Read TIOCGWINSZ on demand so font and window changes take effect.
        let size = terminal::window_size().ok()?;
        let width = size.width.checked_div(size.columns)?;
        let height = size.height.checked_div(size.rows)?;
        (width != 0 && height != 0).then_some((width, height))
    }

    pub(super) fn enter(theme: Theme) -> Result<Self> {
        ensure_interactive()?;
        let signals = Signals::new()?;
        let mut animation = tokio::time::interval(BLINK_INTERVAL);
        animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        let mut raw_guard = RawModeGuard { active: true };
        let mut input = input::Input::open().context("open terminal input")?;
        let mut support = kitty::detect(input.is_remote());
        let detected = probe_terminal(&mut input, &mut support);
        let palette = Palette::detect_with(&theme, detected);
        let kitty = (support == kitty::Support::Enabled).then(kitty::Kitty::new);
        let mut stdout = io::stdout();
        #[cfg(unix)]
        let mut mode_2031 = false;
        #[cfg(unix)]
        {
            crossterm::execute!(
                stdout,
                EnterAlternateScreen,
                DisableLineWrap,
                EnableMouseCapture,
                EnableBracketedPaste,
                crossterm::style::Print(if std::env::var_os("TMUX").is_none() {
                    "\x1b[?5522h"
                } else {
                    ""
                }),
                // Holding Ctrl+C must not count as two presses on capable terminals.
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                ),
                Hide
            )
            .context("enter terminal screen")?;
            if Palette::should_probe() {
                stdout
                    .write_all(b"\x1b[?2031h")
                    .context("enable terminal color scheme updates")?;
                stdout
                    .flush()
                    .context("flush terminal color scheme updates")?;
                mode_2031 = true;
            }
        }
        #[cfg(windows)]
        {
            crossterm::execute!(
                stdout,
                EnterAlternateScreen,
                DisableLineWrap,
                EnableMouseCapture,
                Hide
            )
            .context("enter terminal screen")?;
            windows::enable_bracketed_paste(&mut stdout)?;
        }
        let screen = Self {
            stdout,
            input,
            previous: Frame::default(),
            selection: selection::Selection::default(),
            deferred: None,
            copies: Default::default(),
            primary_copies: Default::default(),
            paste: None,
            animation,
            dot_visible: true,
            theme,
            detected,
            #[cfg(unix)]
            mode_2031,
            palette,
            kitty,
            signals,
        };
        raw_guard.disarm();
        Ok(screen)
    }

    fn apply_detected_theme(&mut self) -> bool {
        let next = Palette::detect_with(&self.theme, self.detected);
        if next == self.palette {
            return false;
        }
        self.palette = next;
        self.previous = Frame::default();
        self.deferred = None;
        self.selection.clear();
        true
    }

    pub(super) fn reload(&mut self, theme: Theme) {
        self.theme = theme;
        if !self.apply_detected_theme() {
            self.previous = Frame::default();
            self.deferred = None;
        }
    }

    pub(super) async fn next_event(
        &mut self,
        allow_paste: bool,
        transcript: Option<&Transcript>,
    ) -> Result<Option<input::InputEvent>> {
        loop {
            let event = tokio::select! {
                _ = self.animation.tick(), if self.previous.dot.is_some() && !self.selection.pressed() => {
                    self.blink_dot()?;
                    continue;
                }
                _ = input::wait_until(self.selection.scroll_at) => {
                    let Some(event) = self.selection.auto_scroll(&self.previous) else { continue };
                    Some(input::InputEvent::Event(event))
                }
                _ = self.signals.recv() => return Ok(None),
                result = self.copies.join_next(), if !self.copies.is_empty() => {
                    if let Some(Ok(Some(text))) = result {
                        self.copy_osc52(&text, false)?;
                    }
                    continue;
                }
                result = self.primary_copies.join_next(), if !self.primary_copies.is_empty() => {
                    if let Some(Ok(Some(text))) = result {
                        self.copy_osc52(&text, true)?;
                    }
                    continue;
                }
                // Finish any copy before starting a queued paste. Keep that read
                // across redraws so subsequent keystrokes cannot overtake it.
                event = async {
                    if let Some(paste) = &mut self.paste {
                        let result = paste.await;
                        self.paste = None;
                        Ok(Some(input::InputEvent::Clipboard(result)))
                    } else {
                        self.input.next().await
                    }
                }, if self.paste.is_none() || self.copies.is_empty() => event?,
            };
            let mut event = match event {
                Some(input::InputEvent::KittySupported) => {
                    self.kitty = Some(kitty::Kitty::new());
                    // Half-block rows must be repainted even if native image
                    // layout happens to choose the very same cell dimensions.
                    let mut redraw = false;
                    for line in &mut self.previous.lines {
                        if !line.pictures.is_empty() {
                            line.pictures.clear();
                            redraw = true;
                        }
                    }
                    if redraw {
                        return Ok(Some(input::InputEvent::KittySupported));
                    }
                    continue;
                }
                Some(input::InputEvent::ColorScheme { light }) => {
                    self.detected.light = Some(light);
                    if self.detected.bg.is_some_and(|bg| bg.is_light() != light) {
                        self.detected.bg = None;
                    }
                    if Palette::should_probe() && self.input.can_query_terminal() {
                        let _ = self.stdout.write_all(b"\x1b]11;?\x1b\\");
                        let _ = self.stdout.flush();
                    }
                    if self.apply_detected_theme() {
                        return Ok(Some(input::InputEvent::ThemeChanged));
                    }
                    continue;
                }
                Some(input::InputEvent::TerminalBg(rgb)) => {
                    self.detected.bg = Some(rgb);
                    if self.detected.light.is_none() {
                        self.detected.light = Some(rgb.is_light());
                    }
                    if self.apply_detected_theme() {
                        return Ok(Some(input::InputEvent::ThemeChanged));
                    }
                    continue;
                }
                Some(input::InputEvent::Event(event)) => event,
                other => return Ok(other),
            };
            if matches!(event, Event::Resize(..)) {
                self.previous = Frame::default();
                self.deferred = None;
                self.selection.clear();
                return Ok(Some(input::InputEvent::Event(event)));
            }
            let before = self.selection.visible(&self.previous);
            let action = self.selection.input(&mut event, &self.previous, transcript);
            if before != self.selection.visible(&self.previous) {
                self.paint_selection(before)?;
            }
            if !self.selection.pressed()
                && let Some(frame) = self.deferred.take()
            {
                self.draw(frame)?;
            }
            match action {
                selection::Outcome::Pass if matches!(event, Event::Key(key) if shifted_ctrl(key, 'c')) =>
                {
                    return Ok(Some(input::InputEvent::Selection));
                }
                selection::Outcome::Pass
                    if allow_paste
                        && !self.input.is_remote()
                        && matches!(event, Event::Key(key) if key.kind == KeyEventKind::Press && shifted_ctrl(key, 'v')) =>
                {
                    self.paste = Some(Box::pin(crate::clipboard::read_text()));
                }
                selection::Outcome::Pass => return Ok(Some(input::InputEvent::Event(event))),
                selection::Outcome::Handled => (),
                selection::Outcome::Picture(image) => {
                    return Ok(Some(input::InputEvent::Picture(image)));
                }
                selection::Outcome::Copy { text, primary } => {
                    if self.input.is_remote() {
                        self.copy_osc52(&text, primary)?;
                    } else {
                        // A new selection only supersedes writes to the same destination.
                        let queue = if primary {
                            &mut self.primary_copies
                        } else {
                            &mut self.copies
                        };
                        *queue = tokio::task::JoinSet::new();
                        queue.spawn(async move {
                            (!crate::clipboard::copy_text(&text, primary).await).then_some(text)
                        });
                    }
                    return Ok(Some(input::InputEvent::Selection));
                }
            }
        }
    }

    fn copy_osc52(&mut self, text: &str, primary: bool) -> Result<()> {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        write!(
            self.stdout,
            "\x1b]52;{};{}\x07",
            if primary { 'p' } else { 'c' },
            BASE64_STANDARD.encode(text)
        )?;
        self.stdout.flush()?;
        Ok(())
    }

    // Highlight the same byte ranges used for copying. Repaint only changed
    // rows, without rebuilding the transcript or modifying the backing text.
    fn paint_selection(&mut self, before: Option<selection::Span>) -> Result<()> {
        let mut out = Vec::new();
        crossterm::queue!(out, BeginSynchronizedUpdate)?;
        let kitty = self.kitty_enabled();
        let after = self.selection.visible(&self.previous);
        for (row, line) in self.previous.lines.iter().enumerate() {
            let old = before.and_then(|span| span.range(row, line));
            let new = after.and_then(|span| span.range(row, line));
            if new == old {
                continue;
            }
            crossterm::queue!(out, MoveTo(0, row as u16))?;
            self.write_line(&mut out, line, new, kitty);
        }
        if let Some((x, y)) = self.previous.cursor {
            crossterm::queue!(out, MoveTo(x, y))?;
        }
        crossterm::queue!(out, EndSynchronizedUpdate)?;
        self.stdout.write_all(&out)?;
        self.stdout.flush()?;
        Ok(())
    }

    fn write_line(
        &self,
        out: &mut Vec<u8>,
        line: &Line,
        selection: Option<std::ops::Range<usize>>,
        kitty: bool,
    ) {
        let write = |out: &mut Vec<u8>, part: &Line| {
            if kitty {
                part.write_kitty(out, &self.palette);
            } else {
                part.write(out, &self.palette);
            }
        };
        let Some(range) = selection else {
            return write(out, line);
        };
        let mut prefix = Line::default();
        prefix.append_range(line, 0..range.start);
        write(out, &prefix);
        out.extend_from_slice(b"\x1b[7m");
        out.extend_from_slice(&line.selection_bytes(range.clone(), kitty));
        out.extend_from_slice(b"\x1b[0m");
        let mut suffix = Line::default();
        suffix.append_range(line, range.end..line.text.len());
        write(out, &suffix);
    }

    pub(super) fn begin_paste(
        &mut self,
        offer: Option<super::terminal_image::Offer>,
        allow_image: bool,
    ) -> Result<bool> {
        if let Some(request) = self.input.begin_paste(offer, allow_image) {
            self.stdout
                .write_all(&request)
                .context("write clipboard request")?;
            self.stdout.flush().context("flush clipboard request")?;
            return Ok(true);
        }
        Ok(false)
    }

    // Silent model calls still animate. Leave the transcript, input and their
    // cached layout untouched, and restore the editor cursor in the same update.
    fn blink_dot(&mut self) -> Result<()> {
        let Some((col, row)) = self.previous.dot else {
            return Ok(());
        };
        if self
            .selection
            .visible(&self.previous)
            .is_some_and(|span| span.includes(row, col))
        {
            return Ok(());
        }
        self.dot_visible = !self.dot_visible;
        let mut out = Vec::with_capacity(64);
        crossterm::queue!(out, BeginSynchronizedUpdate, MoveTo(col, row))?;
        let cell = if self.dot_visible { ACTIVITY_DOT } else { " " };
        Line::new(Tone::Working, cell).write(&mut out, &self.palette);
        if let Some((x, y)) = self.previous.cursor {
            crossterm::queue!(out, MoveTo(x, y))?;
        }
        crossterm::queue!(out, EndSynchronizedUpdate)?;
        self.stdout.write_all(&out)?;
        self.stdout.flush()?;
        Ok(())
    }

    pub(super) fn draw(&mut self, frame: Frame) -> Result<()> {
        self.draw_with_draft(frame, &[], &[])
    }

    pub(super) fn draw_with_draft(
        &mut self,
        frame: Frame,
        thumbnails: &[Option<crate::raster::Raster>],
        images: &[crate::protocol::ImageData],
    ) -> Result<()> {
        // Freeze background output during a drag, but let the user move the page.
        if self.selection.freeze(&frame) {
            self.deferred = Some(frame);
            return Ok(());
        }
        self.deferred = None;
        let before = self.selection.visible(&self.previous);
        self.selection.update(&self.previous, &frame);
        let after = self.selection.visible(&frame);
        // Queue counts, phase changes and edits can repaint the rule. Only
        // the start of a new activity should restart the blink cycle.
        if frame.dot.is_some() && self.previous.dot.is_none() {
            self.dot_visible = true;
            self.animation.reset();
        }
        let mut out: Vec<u8> = Vec::new();
        crossterm::queue!(out, BeginSynchronizedUpdate)?;
        let kitty = self.kitty_enabled();
        let mut pictures_changed = self.previous.lines.len() != frame.lines.len();
        for (row, line) in frame.lines.iter().enumerate() {
            let previous = self.previous.lines.get(row);
            let selected = after.and_then(|span| span.range(row, line));
            if previous == Some(line)
                && (before == after || before.and_then(|span| span.range(row, line)) == selected)
            {
                continue;
            }
            if kitty && !pictures_changed {
                pictures_changed = previous.is_none_or(|old| old.pictures != line.pictures);
            }
            crossterm::queue!(out, MoveTo(0, row as u16), Clear(ClearType::UntilNewLine))?;
            self.write_line(&mut out, line, selected, kitty);
            if !self.dot_visible
                && let Some((x, y)) = frame.dot
                && row == usize::from(y)
            {
                crossterm::queue!(out, MoveTo(x, y))?;
                out.push(b' ');
            }
        }
        if pictures_changed && let Some(kitty) = &mut self.kitty {
            kitty.render_with_draft(&mut out, &frame.lines, thumbnails, images);
        }
        match frame.cursor {
            Some((col, row)) => crossterm::queue!(out, MoveTo(col, row), Show)?,
            None => crossterm::queue!(out, Hide)?,
        }
        crossterm::queue!(out, EndSynchronizedUpdate)?;
        self.stdout.write_all(&out).context("write frame")?;
        self.stdout.flush().context("flush frame")?;
        self.previous = frame;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(kitty) = &mut self.kitty {
            let mut out = Vec::new();
            kitty.cleanup(&mut out);
            if !out.is_empty() {
                let _ = self.stdout.write_all(&out);
                let _ = self.stdout.flush();
            }
        }
        #[cfg(unix)]
        {
            if std::env::var_os("TMUX").is_none() {
                let _ = self.stdout.write_all(b"\x1b[?5522l");
            }
            if self.mode_2031 {
                let _ = self.stdout.write_all(b"\x1b[?2031l");
            }
            let _ = crossterm::execute!(self.stdout, PopKeyboardEnhancementFlags);
        }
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

pub(super) fn plain_key(key: KeyEvent) -> bool {
    key.modifiers.is_empty()
}

pub(super) fn text_key(key: KeyEvent) -> bool {
    key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT
}

pub(super) fn ctrl_char(key: KeyEvent, letter: char) -> bool {
    key.code == KeyCode::Char(letter) && key.modifiers == KeyModifiers::CONTROL
}

pub(super) fn plain_ctrl_c(key: KeyEvent) -> bool {
    ctrl_char(key, 'c')
}

pub(super) fn shifted_ctrl(key: KeyEvent, letter: char) -> bool {
    // CSI u with an alternate key code can fold Shift into the uppercase letter.
    matches!(key.code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&letter))
        && (key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
            || key.modifiers == KeyModifiers::CONTROL
                && matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase()))
}

pub(super) fn terminal_size() -> (usize, usize) {
    match terminal::size() {
        Ok((width, height)) => (usize::from(width.max(1)), usize::from(height.max(1))),
        Err(_) => (80, 24),
    }
}

#[derive(Default)]
pub(super) struct Frame {
    pub(super) lines: Vec<Line>,
    pub(super) viewport: Option<selection::Viewport>,
    pub(super) dot: Option<(u16, u16)>,
    pub(super) cursor: Option<(u16, u16)>,
}
