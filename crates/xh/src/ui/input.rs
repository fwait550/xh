//! Terminal input owner for the SSH raw-input path.
//!
//! It owns a nonblocking terminal descriptor (never the inherited stdin flags),
//! decodes the keys, SGR mouse, bracketed paste and resize signals used by xh,
//! and routes every raw byte through the OSC 5522 image reader before decoding.
//! Non-SSH sessions keep crossterm's `EventStream` unchanged.

use super::terminal_image::{Config, Outcome, PasteReader};
use anyhow::{Context, Result};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures_core::Stream;
use rustix::fs::{Mode, OFlags, open};
use std::collections::VecDeque;
use std::fs::File;
use std::future::poll_fn;
use std::io::{self, Read};
use std::pin::Pin;
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::protocol::MAX_IMAGE_BYTES;
const ESCAPE_TIMEOUT: Duration = Duration::from_millis(50);
const PASTE_END: &[u8] = b"\x1b[201~";
const MAX_PASTE_BYTES: usize = 2 * MAX_IMAGE_BYTES;
const MAX_CSI_BYTES: usize = 64;

pub(super) enum InputEvent {
    Event(Event),
    Image(Vec<u8>),
    ImagePasteFailed,
}

pub(super) enum Input {
    Crossterm(EventStream),
    Raw(Box<RawInput>),
}

impl Input {
    pub(super) fn open() -> Result<Self> {
        if std::env::vars_os().any(|(key, value)| {
            matches!(
                key.to_str(),
                Some("SSH_CONNECTION" | "SSH_CLIENT" | "SSH_TTY")
            ) && !value.is_empty()
        }) {
            Ok(Self::Raw(Box::new(RawInput::open()?)))
        } else {
            Ok(Self::Crossterm(EventStream::new()))
        }
    }

    pub(super) fn can_paste_image(&self) -> bool {
        matches!(self, Self::Raw(_))
    }

    pub(super) fn begin_image_paste(&mut self) -> Option<&'static [u8]> {
        match self {
            Self::Raw(raw) => raw.begin_image(),
            Self::Crossterm(_) => None,
        }
    }

    pub(super) async fn next(&mut self) -> Result<Option<InputEvent>> {
        match self {
            Self::Crossterm(events) => poll_fn(|cx| Pin::new(&mut *events).poll_next(cx))
                .await
                .transpose()
                .context("read terminal input")
                .map(|event| event.map(InputEvent::Event)),
            Self::Raw(raw) => raw.next().await,
        }
    }
}

pub(super) struct RawInput {
    fd: AsyncFd<File>,
    winch: Signal,
    started: Instant,
    decoder: Decoder,
    paste: PasteReader,
    queue: VecDeque<InputEvent>,
    decoder_deadline: Option<Instant>,
}

impl RawInput {
    fn open() -> Result<Self> {
        let file = open_terminal().context("open terminal input")?;
        // Tokio 1.54 deprecated its safe constructor in favor of an unsafe
        // registration API; this workspace forbids unsafe code.
        #[allow(deprecated)]
        let fd = AsyncFd::new(file).context("register terminal input")?;
        let winch = signal(SignalKind::window_change()).context("watch terminal size")?;
        Ok(Self {
            fd,
            winch,
            started: Instant::now(),
            decoder: Decoder::default(),
            paste: PasteReader::new(Config {
                max_image_bytes: MAX_IMAGE_BYTES,
                ..Config::default()
            }),
            queue: VecDeque::new(),
            decoder_deadline: None,
        })
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn begin_image(&mut self) -> Option<&'static [u8]> {
        let now = self.now_ms();
        self.paste.begin(now).ok()
    }

    async fn next(&mut self) -> Result<Option<InputEvent>> {
        loop {
            self.poll_image();
            if let Some(event) = self.queue.pop_front() {
                return Ok(Some(event));
            }
            let mut buffer = [0_u8; 4096];
            let wake = {
                let decoder_deadline = self.decoder_deadline;
                let paste_deadline = self
                    .paste
                    .next_deadline_ms()
                    .map(|deadline| self.started + Duration::from_millis(deadline));
                tokio::select! {
                    ready = self.fd.readable() => {
                        let mut guard = ready.context("poll terminal input")?;
                        match guard.try_io(|inner| inner.get_ref().read(&mut buffer)) {
                            Ok(result) => Wake::Read(result),
                            Err(_) => Wake::WouldBlock,
                        }
                    }
                    _ = self.winch.recv() => Wake::Resize,
                    _ = wait_until(decoder_deadline) => Wake::DecoderTimeout,
                    _ = wait_until(paste_deadline) => Wake::PasteDeadline,
                }
            };
            match wake {
                Wake::Read(Ok(0)) => return Ok(None),
                Wake::Read(Ok(count)) => self.consume(&buffer[..count]),
                Wake::Read(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Wake::Read(Err(error)) => return Err(error).context("read terminal input"),
                Wake::WouldBlock => {}
                Wake::Resize => {
                    let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
                    self.queue.push_back(InputEvent::Event(Event::Resize(
                        width.max(1),
                        height.max(1),
                    )));
                }
                Wake::DecoderTimeout => {
                    let mut decoded = Vec::new();
                    self.decoder.flush_timeout(&mut decoded);
                    self.push_events(decoded);
                    self.decoder_deadline = None;
                }
                Wake::PasteDeadline => {}
            }
        }
    }

    fn consume(&mut self, bytes: &[u8]) {
        let now = self.now_ms();
        let mut passthrough = Vec::with_capacity(bytes.len());
        // An Enter that arrives in the same terminal read as DONE must
        // submit the picture. Keep the image event in input order.
        for part in bytes.split_inclusive(|b| matches!(b, 7 | 92)) {
            if let Some(outcome) = self.paste.feed(now, part, &mut passthrough) {
                self.apply(std::mem::take(&mut passthrough), Some(outcome));
            }
        }
        self.apply(passthrough, None);
    }

    fn poll_image(&mut self) {
        let now = self.now_ms();
        let mut passthrough = Vec::new();
        let outcome = self.paste.poll(now, &mut passthrough);
        self.apply(passthrough, outcome);
    }

    fn apply(&mut self, passthrough: Vec<u8>, outcome: Option<Outcome>) {
        if !passthrough.is_empty() {
            let mut decoded = Vec::new();
            self.decoder.feed(&passthrough, &mut decoded);
            self.push_events(decoded);
            self.decoder_deadline = if self.decoder.has_pending() {
                Some(Instant::now() + ESCAPE_TIMEOUT)
            } else {
                None
            };
        }
        if let Some(outcome) = outcome {
            self.queue.push_back(image_event(outcome));
        }
    }

    fn push_events(&mut self, events: Vec<Event>) {
        self.queue.extend(events.into_iter().map(InputEvent::Event));
    }
}

enum Wake {
    Read(io::Result<usize>),
    WouldBlock,
    Resize,
    DecoderTimeout,
    PasteDeadline,
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending::<()>().await,
    }
}

fn open_terminal() -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let mut last = None;
    for path in ["/dev/tty", "/dev/fd/0", "/proc/self/fd/0"] {
        match open(path, flags, Mode::empty()) {
            Ok(fd) => return Ok(File::from(fd)),
            Err(error) => last = Some(error),
        }
    }
    Err(last
        .map(io::Error::from)
        .unwrap_or_else(|| io::Error::other("no terminal input")))
}

fn image_event(outcome: Outcome) -> InputEvent {
    match outcome {
        Outcome::Image(bytes) if bytes.len() <= MAX_IMAGE_BYTES => InputEvent::Image(bytes),
        _ => InputEvent::ImagePasteFailed,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    NeedMore,
    Progress,
}

#[derive(Default)]
struct Decoder {
    buf: VecDeque<u8>,
    paste: Option<Paste>,
}

impl Decoder {
    fn has_pending(&self) -> bool {
        !self.buf.is_empty()
    }

    fn feed(&mut self, bytes: &[u8], out: &mut Vec<Event>) {
        let mut rest = bytes;
        if let Some(paste) = &mut self.paste {
            let (used, done) = paste.consume(rest, out);
            if !done {
                return;
            }
            self.paste = None;
            rest = &rest[used..];
        }
        if !rest.is_empty() {
            self.buf.extend(rest.iter().copied());
        }
        loop {
            if self.paste.is_some() {
                if self.buf.is_empty() {
                    break;
                }
                let (used, done) = {
                    let paste = self.paste.as_mut().expect("paste checked");
                    let slice = self.buf.make_contiguous();
                    paste.consume(slice, out)
                };
                self.buf.drain(..used);
                if done {
                    self.paste = None;
                    continue;
                }
                break;
            }
            match self.parse_one(out) {
                Step::NeedMore => break,
                Step::Progress => {}
            }
        }
    }

    fn flush_timeout(&mut self, out: &mut Vec<Event>) {
        if self.paste.is_some() {
            return;
        }
        while !self.buf.is_empty() {
            if self.parse_one(out) == Step::Progress {
                continue;
            }
            let byte = self.buf.pop_front().expect("non-empty");
            if byte == ESC {
                out.push(key(KeyCode::Esc, KeyModifiers::NONE));
            } else {
                out.push(key(KeyCode::Char('\u{FFFD}'), KeyModifiers::NONE));
            }
        }
    }

    fn parse_one(&mut self, out: &mut Vec<Event>) -> Step {
        let Some(&byte) = self.buf.front() else {
            return Step::NeedMore;
        };
        if byte == ESC {
            return self.parse_escape(out);
        }
        let decoded = {
            let bytes = self.buf.make_contiguous();
            decode_simple(bytes)
        };
        match decoded {
            Simple::NeedMore => Step::NeedMore,
            Simple::Invalid => {
                self.buf.pop_front();
                out.push(key(KeyCode::Char('\u{FFFD}'), KeyModifiers::NONE));
                Step::Progress
            }
            Simple::Key { len, event } => {
                self.buf.drain(..len);
                out.push(Event::Key(event));
                Step::Progress
            }
        }
    }

    fn parse_escape(&mut self, out: &mut Vec<Event>) -> Step {
        if self.buf.len() == 1 {
            return Step::NeedMore;
        }
        match self.buf[1] {
            b'[' => self.parse_csi(out),
            b'O' => {
                if self.buf.len() < 3 {
                    return Step::NeedMore;
                }
                let code = match self.buf[2] {
                    b'A' => KeyCode::Up,
                    b'B' => KeyCode::Down,
                    b'C' => KeyCode::Right,
                    b'D' => KeyCode::Left,
                    b'H' => KeyCode::Home,
                    b'F' => KeyCode::End,
                    b'P' => KeyCode::F(1),
                    b'Q' => KeyCode::F(2),
                    b'R' => KeyCode::F(3),
                    b'S' => KeyCode::F(4),
                    _ => {
                        self.buf.pop_front();
                        out.push(key(KeyCode::Esc, KeyModifiers::NONE));
                        return Step::Progress;
                    }
                };
                self.buf.drain(..3);
                out.push(key(code, KeyModifiers::NONE));
                Step::Progress
            }
            ESC => {
                self.buf.pop_front();
                out.push(key(KeyCode::Esc, KeyModifiers::NONE));
                Step::Progress
            }
            _ => {
                let decoded = {
                    let bytes = self.buf.make_contiguous();
                    decode_simple(&bytes[1..])
                };
                match decoded {
                    Simple::NeedMore => Step::NeedMore,
                    Simple::Invalid => {
                        self.buf.pop_front();
                        out.push(key(KeyCode::Esc, KeyModifiers::NONE));
                        Step::Progress
                    }
                    Simple::Key { len, mut event } => {
                        self.buf.drain(..1 + len);
                        event.modifiers |= KeyModifiers::ALT;
                        out.push(Event::Key(event));
                        Step::Progress
                    }
                }
            }
        }
    }

    fn parse_csi(&mut self, out: &mut Vec<Event>) -> Step {
        let (end, malformed) = {
            let bytes = self.buf.make_contiguous();
            let mut end = None;
            let mut malformed = false;
            for (index, &byte) in bytes.iter().enumerate().skip(2) {
                if (0x40..=0x7e).contains(&byte) {
                    end = Some(index);
                    break;
                }
                if !(0x20..=0x3f).contains(&byte) || index - 2 >= MAX_CSI_BYTES {
                    malformed = true;
                    break;
                }
            }
            (end, malformed)
        };
        if malformed {
            self.buf.pop_front();
            out.push(key(KeyCode::Esc, KeyModifiers::NONE));
            return Step::Progress;
        }
        let Some(end) = end else {
            return Step::NeedMore;
        };
        let sequence = self.buf.make_contiguous()[..=end].to_vec();
        self.buf.drain(..=end);
        let final_byte = sequence[sequence.len() - 1];
        let params = &sequence[2..sequence.len() - 1];
        if final_byte == b'~' && params == b"200" {
            self.paste = Some(Paste::default());
            return Step::Progress;
        }
        if final_byte == b'~' && params == b"201" {
            return Step::Progress;
        }
        if let Some(event) = parse_csi_event(params, final_byte) {
            out.push(event);
        }
        Step::Progress
    }
}

enum Simple {
    NeedMore,
    Invalid,
    Key { len: usize, event: KeyEvent },
}

fn decode_simple(bytes: &[u8]) -> Simple {
    let Some(&byte) = bytes.first() else {
        return Simple::NeedMore;
    };
    let (code, modifiers) = match byte {
        b'\t' => (KeyCode::Tab, KeyModifiers::NONE),
        b'\r' => (KeyCode::Enter, KeyModifiers::NONE),
        0x7f => (KeyCode::Backspace, KeyModifiers::NONE),
        0 => (KeyCode::Char(' '), KeyModifiers::CONTROL),
        1..=0x1a => (
            KeyCode::Char((byte - 1 + b'a') as char),
            KeyModifiers::CONTROL,
        ),
        0x1c..=0x1f => (
            KeyCode::Char((byte - 0x1c + b'4') as char),
            KeyModifiers::CONTROL,
        ),
        ESC => return Simple::Invalid,
        _ => {
            let text = match std::str::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) if error.valid_up_to() > 0 => {
                    std::str::from_utf8(&bytes[..error.valid_up_to()]).expect("valid prefix")
                }
                Err(error) if error.error_len().is_some() => return Simple::Invalid,
                Err(_) => return Simple::NeedMore,
            };
            let Some(ch) = text.chars().next() else {
                return Simple::NeedMore;
            };
            let modifiers = if ch.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            return Simple::Key {
                len: ch.len_utf8(),
                event: KeyEvent::new(KeyCode::Char(ch), modifiers),
            };
        }
    };
    Simple::Key {
        len: 1,
        event: KeyEvent::new(code, modifiers),
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

fn parse_csi_event(params: &[u8], final_byte: u8) -> Option<Event> {
    if params.starts_with(b"<") && matches!(final_byte, b'M' | b'm') {
        return parse_sgr_mouse(params, final_byte);
    }
    if matches!(params.first(), Some(b'?' | b'>' | b'=')) {
        return None;
    }
    let text = std::str::from_utf8(params).ok()?;
    let (modifiers, kind) = parse_modifier_param(text.split(';').nth(1));
    let code = match final_byte {
        b'u' => return parse_csi_u(text),
        b'~' => return parse_csi_tilde(text),
        b'Z' => {
            return Some(key_with(
                KeyCode::BackTab,
                modifiers | KeyModifiers::SHIFT,
                kind,
            ));
        }
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return None,
    };
    Some(key_with(code, modifiers, kind))
}

fn key_with(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
    Event::Key(KeyEvent::new_with_kind(code, modifiers, kind))
}

fn parse_csi_tilde(text: &str) -> Option<Event> {
    let mut parts = text.split(';');
    let number = parts.next()?.parse::<u16>().ok()?;
    let (modifiers, kind) = parse_modifier_param(parts.next());
    let code = match number {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        11..=15 => KeyCode::F((number - 10) as u8),
        17..=21 => KeyCode::F((number - 11) as u8),
        23..=26 => KeyCode::F((number - 12) as u8),
        28 | 29 => KeyCode::F((number - 15) as u8),
        31..=34 => KeyCode::F((number - 17) as u8),
        _ => return None,
    };
    Some(key_with(code, modifiers, kind))
}

fn parse_csi_u(text: &str) -> Option<Event> {
    let mut parts = text.split(';');
    let code_part = parts.next()?;
    let mut codes = code_part.split(':');
    let code = codes.next()?.parse::<u32>().ok()?;
    let shifted = codes
        .next()
        .and_then(|value| value.parse().ok())
        .and_then(char::from_u32);
    let (mut modifiers, kind) = parse_modifier_param(parts.next());
    let mut keycode = match code {
        27 => KeyCode::Esc,
        13 => KeyCode::Enter,
        9 if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
        9 => KeyCode::Tab,
        127 => KeyCode::Backspace,
        57414 => KeyCode::Enter,
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57425 => KeyCode::Insert,
        57426 => KeyCode::Delete,
        _ => KeyCode::Char(char::from_u32(code)?),
    };
    if modifiers.contains(KeyModifiers::SHIFT)
        && let Some(ch) = shifted
    {
        keycode = KeyCode::Char(ch);
        modifiers.remove(KeyModifiers::SHIFT);
    }
    Some(key_with(keycode, modifiers, kind))
}

fn parse_modifier_param(value: Option<&str>) -> (KeyModifiers, KeyEventKind) {
    let Some(value) = value else {
        return (KeyModifiers::NONE, KeyEventKind::Press);
    };
    let mut parts = value.split(':');
    let Ok(mask) = parts.next().unwrap_or("").parse::<u8>() else {
        return (KeyModifiers::NONE, KeyEventKind::Press);
    };
    let kind = match parts.next().and_then(|part| part.parse::<u8>().ok()) {
        Some(2) => KeyEventKind::Repeat,
        Some(3) => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    };
    (modifiers_from_mask(mask), kind)
}

fn modifiers_from_mask(mask: u8) -> KeyModifiers {
    let bits = mask.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    for (bit, modifier) in [
        (1, KeyModifiers::SHIFT),
        (2, KeyModifiers::ALT),
        (4, KeyModifiers::CONTROL),
        (8, KeyModifiers::SUPER),
        (16, KeyModifiers::HYPER),
        (32, KeyModifiers::META),
    ] {
        if bits & bit != 0 {
            modifiers |= modifier;
        }
    }
    modifiers
}

fn parse_sgr_mouse(params: &[u8], final_byte: u8) -> Option<Event> {
    let text = std::str::from_utf8(params.strip_prefix(b"<")?).ok()?;
    let mut parts = text.split(';');
    let cb = parts.next()?.parse::<u16>().ok()?;
    let column = parts.next()?.parse::<u16>().ok()?.checked_sub(1)?;
    let row = parts.next()?.parse::<u16>().ok()?.checked_sub(1)?;
    if parts.next().is_some() {
        return None;
    }
    let mut modifiers = KeyModifiers::empty();
    if cb & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    let button = (cb & 3) | ((cb & 0xc0) >> 4);
    let dragging = cb & 0x20 != 0;
    let kind = match (button, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };
    let kind = if final_byte == b'm' {
        match kind {
            MouseEventKind::Down(button) => MouseEventKind::Up(button),
            other => other,
        }
    } else {
        kind
    };
    Some(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    }))
}

const ESC: u8 = 0x1b;

#[derive(Default)]
struct Paste {
    data: Vec<u8>,
    mark: [u8; 6],
    mark_len: usize,
}

impl Paste {
    fn consume(&mut self, bytes: &[u8], out: &mut Vec<Event>) -> (usize, bool) {
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == PASTE_END[self.mark_len] {
                self.mark[self.mark_len] = byte;
                self.mark_len += 1;
                if self.mark_len == PASTE_END.len() {
                    out.push(Event::Paste(
                        String::from_utf8_lossy(&self.data).into_owned(),
                    ));
                    return (index + 1, true);
                }
            } else {
                let mark = self.mark;
                let len = self.mark_len;
                self.mark_len = 0;
                self.append(&mark[..len]);
                if byte == PASTE_END[0] {
                    self.mark[0] = byte;
                    self.mark_len = 1;
                } else {
                    self.append(&[byte]);
                }
            }
        }
        (bytes.len(), false)
    }

    fn append(&mut self, bytes: &[u8]) {
        let room = MAX_PASTE_BYTES.saturating_sub(self.data.len());
        let take = room.min(bytes.len());
        self.data.extend_from_slice(&bytes[..take]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::MouseButton;

    fn decode(bytes: &[u8]) -> Vec<Event> {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.feed(bytes, &mut events);
        events
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    fn collect_chars(events: &[Event]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Key(KeyEvent {
                    code: KeyCode::Char(ch),
                    modifiers,
                    ..
                }) if !modifiers.contains(KeyModifiers::CONTROL)
                    && !modifiers.contains(KeyModifiers::ALT) =>
                {
                    Some(*ch)
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ascii_and_chinese_utf8_survive_arbitrary_chunk_splits() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        for byte in "a你好B".as_bytes() {
            decoder.feed(&[*byte], &mut events);
        }
        assert!(!decoder.has_pending());
        assert_eq!(
            events,
            vec![
                press(KeyCode::Char('a'), KeyModifiers::NONE),
                press(KeyCode::Char('你'), KeyModifiers::NONE),
                press(KeyCode::Char('好'), KeyModifiers::NONE),
                press(KeyCode::Char('B'), KeyModifiers::SHIFT),
            ]
        );
        for split in 0.."你".len() {
            let bytes = "你".as_bytes();
            assert_eq!(collect_chars(&decode(&bytes[..split])), "");
            let mut joined = bytes[..split].to_vec();
            joined.extend_from_slice(&bytes[split..]);
            assert_eq!(collect_chars(&decode(&joined)), "你");
        }
    }

    #[test]
    fn existing_ui_keys_and_modified_sequences_are_decoded() {
        let events = decode(
            b"\x03\x04\x15\x18\x10\x0f\x1b[Z\t\r\x7f\
              \x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[5~\x1b[6~\x1b[3~\
              \x1b[1;5F\x1b[1;3A\x1b\r\x1bOB\x1b[27u\x1b[27u\x1bOP\x1b[15~\x1b[117;5u",
        );
        assert_eq!(
            events,
            vec![
                press(KeyCode::Char('c'), KeyModifiers::CONTROL),
                press(KeyCode::Char('d'), KeyModifiers::CONTROL),
                press(KeyCode::Char('u'), KeyModifiers::CONTROL),
                press(KeyCode::Char('x'), KeyModifiers::CONTROL),
                press(KeyCode::Char('p'), KeyModifiers::CONTROL),
                press(KeyCode::Char('o'), KeyModifiers::CONTROL),
                press(KeyCode::BackTab, KeyModifiers::SHIFT),
                press(KeyCode::Tab, KeyModifiers::NONE),
                press(KeyCode::Enter, KeyModifiers::NONE),
                press(KeyCode::Backspace, KeyModifiers::NONE),
                press(KeyCode::Up, KeyModifiers::NONE),
                press(KeyCode::Down, KeyModifiers::NONE),
                press(KeyCode::Right, KeyModifiers::NONE),
                press(KeyCode::Left, KeyModifiers::NONE),
                press(KeyCode::Home, KeyModifiers::NONE),
                press(KeyCode::End, KeyModifiers::NONE),
                press(KeyCode::PageUp, KeyModifiers::NONE),
                press(KeyCode::PageDown, KeyModifiers::NONE),
                press(KeyCode::Delete, KeyModifiers::NONE),
                press(KeyCode::End, KeyModifiers::CONTROL),
                press(KeyCode::Up, KeyModifiers::ALT),
                press(KeyCode::Enter, KeyModifiers::ALT),
                press(KeyCode::Down, KeyModifiers::NONE),
                press(KeyCode::Esc, KeyModifiers::NONE),
                press(KeyCode::Esc, KeyModifiers::NONE),
                press(KeyCode::F(1), KeyModifiers::NONE),
                press(KeyCode::F(5), KeyModifiers::NONE),
                press(KeyCode::Char('u'), KeyModifiers::CONTROL),
            ]
        );
    }

    #[test]
    fn alt_keys_and_utf8_are_decoded() {
        assert_eq!(
            decode(b"\x1bx\x1b\r\x1b\xe4\xbd\xa0"),
            vec![
                press(KeyCode::Char('x'), KeyModifiers::ALT),
                press(KeyCode::Enter, KeyModifiers::ALT),
                press(KeyCode::Char('你'), KeyModifiers::ALT),
            ]
        );
    }

    #[test]
    fn escape_timeout_flushes_pending_bytes_without_swallowing() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.feed(b"\x1b", &mut events);
        assert!(events.is_empty() && decoder.has_pending());
        decoder.flush_timeout(&mut events);
        assert_eq!(events, vec![press(KeyCode::Esc, KeyModifiers::NONE)]);
        assert!(!decoder.has_pending());

        events.clear();
        decoder.feed(b"a\x1b[1;", &mut events);
        assert_eq!(events, vec![press(KeyCode::Char('a'), KeyModifiers::NONE)]);
        assert!(decoder.has_pending());
        decoder.flush_timeout(&mut events);
        assert_eq!(events[0], press(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(events[1], press(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(collect_chars(&events[1..]), "[1;");
        assert!(!decoder.has_pending());
    }

    #[test]
    fn sgr_mouse_press_release_and_wheel_are_decoded() {
        let events = decode(b"\x1b[<0;12;5M\x1b[<0;12;5m\x1b[<64;1;1M\x1b[<81;3;4M");
        assert_eq!(
            events,
            vec![
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 11,
                    row: 4,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: 11,
                    row: 4,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 2,
                    row: 3,
                    modifiers: KeyModifiers::CONTROL,
                }),
            ]
        );
    }

    #[test]
    fn bracketed_paste_handles_utf8_split_markers_and_following_keys() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.feed(b"\x1b[200~hello \xe4\xbd", &mut events);
        assert!(events.is_empty());
        decoder.feed(b"\xa0\x1b[20", &mut events);
        assert!(events.is_empty());
        decoder.feed(b"1~tail", &mut events);
        assert_eq!(events[0], Event::Paste("hello 你".to_string()));
        assert_eq!(collect_chars(&events[1..]), "tail");

        let events = decode(b"\x1b[200~a\x1b[20xb\x1b[201~");
        assert_eq!(events, vec![Event::Paste("a\x1b[20xb".to_string())]);
    }

    #[test]
    fn csi_u_and_functional_keys_handle_shift_and_kinds() {
        assert_eq!(
            decode(b"\x1b[97;5u\x1b[97:65;2u\x1b[27;1:3u"),
            vec![
                press(KeyCode::Char('a'), KeyModifiers::CONTROL),
                press(KeyCode::Char('A'), KeyModifiers::NONE),
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Esc,
                    KeyModifiers::NONE,
                    KeyEventKind::Release
                )),
            ]
        );
    }

    #[test]
    fn terminal_reports_and_unknown_csi_do_not_become_text() {
        assert_eq!(
            decode(b"\x1b[?25h\x1b[?62;22c\x1b[999~"),
            Vec::<Event>::new()
        );
        assert_eq!(
            decode(b"\x1b[1;5Fok"),
            vec![
                press(KeyCode::End, KeyModifiers::CONTROL),
                press(KeyCode::Char('o'), KeyModifiers::NONE),
                press(KeyCode::Char('k'), KeyModifiers::NONE),
            ]
        );
    }

    #[test]
    fn image_outcomes_synthesize_paste_or_failure_and_enforce_the_limit() {
        let png = b"\x89PNG\r\n\x1a\nsynthetic";
        let InputEvent::Image(bytes) = image_event(Outcome::Image(png.to_vec())) else {
            panic!("expected image")
        };
        assert_eq!(bytes, png);
        assert!(matches!(
            image_event(Outcome::Image(vec![0; MAX_IMAGE_BYTES + 1])),
            InputEvent::ImagePasteFailed
        ));
        for outcome in [
            Outcome::NoImage,
            Outcome::Unsupported,
            Outcome::Denied,
            Outcome::Busy,
            Outcome::TooLarge,
            Outcome::Malformed,
            Outcome::TimedOut,
            Outcome::Cancelled,
        ] {
            assert!(matches!(image_event(outcome), InputEvent::ImagePasteFailed));
        }
        assert_eq!(MAX_IMAGE_BYTES, 1024 * 1024);
    }
}
