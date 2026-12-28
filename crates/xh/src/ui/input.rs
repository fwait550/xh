//! Terminal input owner for Unix raw input and Windows crossterm input.
//!
//! On Unix, sessions use a nonblocking terminal descriptor (never the
//! inherited stdin flags) and decode keys, SGR mouse, bracketed paste, live
//! terminal color-scheme reports (`CSI ? 997 ; 1/2 n`), `OSC 11` background
//! replies, Kitty Graphics APC replies, and resize signals. Sessions route OSC 5522
//! paste events through the same reader. Windows keeps crossterm's
//! `EventStream` unchanged.

#![cfg_attr(all(not(unix), not(test)), allow(dead_code))]

#[cfg(unix)]
use super::terminal_image::{Config, PasteReader};
use super::terminal_image::{Offer, Outcome};
use anyhow::{Context, Result};
#[cfg(not(unix))]
use crossterm::event::EventStream;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
#[cfg(not(unix))]
use futures_core::Stream;
#[cfg(unix)]
use rustix::fs::{Mode, OFlags, open};
use std::collections::VecDeque;
#[cfg(unix)]
use std::fs::File;
#[cfg(not(unix))]
use std::future::poll_fn;
#[cfg(unix)]
use std::io::{self, Read};
#[cfg(not(unix))]
use std::pin::Pin;
#[cfg(unix)]
use std::time::Duration;
use std::time::Instant;
#[cfg(unix)]
use tokio::io::unix::AsyncFd;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::{clipboard::MAX_TEXT_PASTE_BYTES, raster::MAX_SOURCE_BYTES};
#[cfg(unix)]
const ESCAPE_TIMEOUT: Duration = Duration::from_millis(50);
const PASTE_END: &[u8] = b"\x1b[201~";
/// Base64 encoding overhead of a full source image, plus data-URL prefix and
/// whitespace slack. Only data:image/ pastes may grow past the text limit.
const MAX_IMAGE_DATA_URL_BYTES: usize = MAX_SOURCE_BYTES.div_ceil(3) * 4 + 256;
const MAX_LEADING_WHITESPACE: usize = 256;
const MAX_CSI_BYTES: usize = 64;
const MAX_OSC_BYTES: usize = 512;

pub(super) enum InputEvent {
    Event(Event),
    Selection,
    Picture(crate::raster::Raster),
    Offer(Offer),
    Clipboard(Result<Option<String>>),
    Image(Vec<u8>),
    ImageTooLarge,
    PasteFailed,
    ColorScheme { light: bool },
    TerminalBg(crate::theme::Rgb),
    KittySupported,
    ThemeChanged,
}

pub(super) enum Input {
    #[cfg(not(unix))]
    Crossterm(EventStream),
    #[cfg(unix)]
    Raw(Box<RawInput>),
}

impl Input {
    pub(super) fn open() -> Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self::Raw(Box::new(RawInput::open(is_ssh_session())?)))
        }
        #[cfg(not(unix))]
        {
            Ok(Self::Crossterm(EventStream::new()))
        }
    }

    pub(super) fn is_remote(&self) -> bool {
        match self {
            #[cfg(not(unix))]
            Self::Crossterm(_) => false,
            #[cfg(unix)]
            Self::Raw(raw) => raw.remote,
        }
    }

    #[cfg(unix)]
    pub(super) fn expect_kitty_reply(&mut self) {
        let Self::Raw(raw) = self;
        raw.decoder.kitty_pending = true;
    }

    #[cfg(unix)]
    pub(super) fn consume_probe(&mut self, bytes: &[u8]) -> bool {
        let Self::Raw(raw) = self;
        raw.consume(bytes);
        // The startup probe applies these before drawing the first frame.
        let mut supported = false;
        raw.queue.retain(|event| match event {
            InputEvent::KittySupported => {
                supported = true;
                false
            }
            InputEvent::ColorScheme { .. } | InputEvent::TerminalBg(_) => false,
            _ => true,
        });
        supported
    }

    pub(super) fn can_query_terminal(&self) -> bool {
        match self {
            #[cfg(not(unix))]
            Self::Crossterm(_) => false,
            #[cfg(unix)]
            Self::Raw(raw) => raw.decoder.paste.is_none() && raw.paste.next_deadline_ms().is_none(),
        }
    }

    pub(super) fn begin_paste(
        &mut self,
        offer: Option<Offer>,
        allow_image: bool,
    ) -> Option<Vec<u8>> {
        match self {
            #[cfg(not(unix))]
            Self::Crossterm(_) => {
                let _ = (offer, allow_image);
                None
            }
            #[cfg(unix)]
            Self::Raw(raw) => match offer {
                Some(offer) => raw.paste.accept(raw.now_ms(), offer, allow_image),
                None if raw.remote => raw.paste.begin(raw.now_ms()).ok().map(<[u8]>::to_vec),
                None => None,
            },
        }
    }

    pub(super) async fn next(&mut self) -> Result<Option<InputEvent>> {
        match self {
            #[cfg(not(unix))]
            Self::Crossterm(events) => poll_fn(|cx| Pin::new(&mut *events).poll_next(cx))
                .await
                .transpose()
                .context("read terminal input")
                .map(|event| event.map(InputEvent::Event)),
            #[cfg(unix)]
            Self::Raw(raw) => raw.next().await,
        }
    }
}

#[cfg(unix)]
fn is_ssh_session() -> bool {
    std::env::vars_os().any(|(key, value)| {
        matches!(
            key.to_str(),
            Some("SSH_CONNECTION" | "SSH_CLIENT" | "SSH_TTY")
        ) && !value.is_empty()
    })
}

#[cfg(unix)]
pub(super) struct RawInput {
    fd: AsyncFd<File>,
    winch: Signal,
    remote: bool,
    started: Instant,
    decoder: Decoder,
    paste: PasteReader,
    queue: VecDeque<InputEvent>,
    decoder_deadline: Option<Instant>,
}

#[cfg(unix)]
impl RawInput {
    fn open(remote: bool) -> Result<Self> {
        let file = open_terminal().context("open terminal input")?;
        // Tokio 1.54 deprecated its safe constructor in favor of an unsafe
        // registration API; this workspace forbids unsafe code.
        #[allow(deprecated)]
        let fd = AsyncFd::new(file).context("register terminal input")?;
        let winch = signal(SignalKind::window_change()).context("watch terminal size")?;
        Ok(Self {
            fd,
            winch,
            remote,
            started: Instant::now(),
            decoder: Decoder::default(),
            paste: PasteReader::new(Config {
                max_image_bytes: MAX_SOURCE_BYTES,
                ..Config::default()
            }),
            queue: VecDeque::new(),
            decoder_deadline: None,
        })
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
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
            self.decoder_deadline = self.decoder.has_pending().then(|| {
                // SSH may split a reply at any byte, including right after
                // ESC _. Bound the wait so a truncated APC cannot eat input
                // indefinitely. Ordinary Esc/Alt keep their shorter timeout.
                let wait = if self.decoder.graphics_pending() {
                    Duration::from_secs(1)
                } else {
                    ESCAPE_TIMEOUT
                };
                Instant::now() + wait
            });
        }
        if let Some(outcome) = outcome {
            self.queue.push_back(paste_event(outcome));
        }
    }

    fn push_events(&mut self, events: Vec<InputEvent>) {
        self.queue.extend(events);
    }
}

#[cfg(unix)]
enum Wake {
    Read(io::Result<usize>),
    WouldBlock,
    Resize,
    DecoderTimeout,
    PasteDeadline,
}

pub(super) async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(unix)]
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

fn image_accepts_len(len: usize) -> bool {
    len <= MAX_SOURCE_BYTES
}

fn paste_event(outcome: Outcome) -> InputEvent {
    match outcome {
        Outcome::Offer(offer) => InputEvent::Offer(offer),
        Outcome::Text(text) => InputEvent::Clipboard(Ok(Some(text))),
        Outcome::TextTooLarge => {
            InputEvent::Clipboard(Err(anyhow::anyhow!("Clipboard text exceeds 2 MiB")))
        }
        Outcome::Image(bytes) if image_accepts_len(bytes.len()) => InputEvent::Image(bytes),
        Outcome::Image(_) | Outcome::TooLarge => InputEvent::ImageTooLarge,
        _ => InputEvent::PasteFailed,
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
    skip_osc_esc: Option<bool>,
    kitty_pending: bool,
    expired_query: Vec<u8>,
}

impl Decoder {
    fn has_pending(&self) -> bool {
        !self.buf.is_empty() || self.skip_osc_esc.is_some()
    }

    fn graphics_pending(&self) -> bool {
        self.buf.front() == Some(&ESC)
            && self.buf.get(1) == Some(&b'_')
            && (self.buf.get(2) == Some(&b'G') || (self.kitty_pending && self.buf.len() == 2))
    }

    fn feed(&mut self, bytes: &[u8], out: &mut Vec<InputEvent>) {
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
            if !self.expired_query.is_empty() {
                self.resume_query(rest);
            }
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

    // A delayed SSH read can cross even the APC timeout. Reattach a timed-out
    // prefix only if the new bytes complete our query through ST. Ordinary
    // typing after a truncated reply must pass through immediately.
    fn resume_query(&mut self, bytes: &[u8]) {
        let split = self.expired_query.len();
        self.expired_query
            .extend(bytes.iter().take(MAX_OSC_BYTES + 4));
        if let Some(payload) = self.expired_query.strip_prefix(super::kitty::QUERY_REPLY)
            && let Some(end) = payload.iter().position(|&byte| byte < 0x20)
            && payload[end..].starts_with(b"\x1b\\")
        {
            self.buf.extend(&self.expired_query[..split]);
        }
        self.expired_query.clear();
    }

    fn flush_timeout(&mut self, out: &mut Vec<InputEvent>) {
        if self.paste.is_some() {
            return;
        }
        if self.skip_osc_esc.is_some() {
            self.skip_osc_esc = None;
            self.buf.clear();
            return;
        }
        while !self.buf.is_empty() {
            if self.parse_one(out) == Step::Progress {
                continue;
            }
            if self.kitty_pending && self.buf.front() == Some(&ESC) {
                let prefix = self.buf.make_contiguous();
                let header = super::kitty::QUERY_REPLY;
                if header.starts_with(prefix) || prefix.starts_with(header) {
                    self.expired_query.extend_from_slice(prefix);
                }
            }
            if self.buf.len() == 2 && self.buf[0] == ESC && matches!(self.buf[1], b']' | b'_') {
                let ch = self.buf[1] as char;
                self.buf.drain(..2);
                push_event(out, key(KeyCode::Char(ch), KeyModifiers::ALT));
                continue;
            }
            // Discard a stalled control string without sending it as keys.
            if self.graphics_pending()
                || (self.buf.len() >= 3
                    && self.buf[0] == ESC
                    && self.buf[1] == b']'
                    && self.buf[2].is_ascii_digit())
            {
                self.buf.clear();
                break;
            }
            let byte = self.buf.pop_front().expect("non-empty");
            if byte == ESC {
                push_event(out, key(KeyCode::Esc, KeyModifiers::NONE));
            } else {
                push_event(out, key(KeyCode::Char('\u{FFFD}'), KeyModifiers::NONE));
            }
        }
    }

    fn parse_one(&mut self, out: &mut Vec<InputEvent>) -> Step {
        if let Some(saw_esc) = self.skip_osc_esc {
            let Some(&byte) = self.buf.front() else {
                return Step::NeedMore;
            };
            if saw_esc {
                self.skip_osc_esc = None;
                if byte == b'\\' {
                    self.buf.pop_front();
                } else {
                    self.buf.push_front(ESC);
                }
                return Step::Progress;
            }
            match byte {
                0x07 => {
                    self.buf.pop_front();
                    self.skip_osc_esc = None;
                }
                ESC => {
                    self.buf.pop_front();
                    self.skip_osc_esc = Some(true);
                }
                0x00..=0x1f => {
                    self.skip_osc_esc = None;
                }
                _ => {
                    self.buf.pop_front();
                }
            }
            return Step::Progress;
        }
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
                push_event(out, key(KeyCode::Char('\u{FFFD}'), KeyModifiers::NONE));
                Step::Progress
            }
            Simple::Key { len, event } => {
                self.buf.drain(..len);
                push_event(out, Event::Key(event));
                Step::Progress
            }
        }
    }

    fn parse_escape(&mut self, out: &mut Vec<InputEvent>) -> Step {
        if self.buf.len() == 1 {
            return Step::NeedMore;
        }
        match self.buf[1] {
            b'[' => self.parse_csi(out),
            b']' | b'_' => self.parse_control_string(out),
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
                        push_event(out, key(KeyCode::Esc, KeyModifiers::NONE));
                        return Step::Progress;
                    }
                };
                self.buf.drain(..3);
                push_event(out, key(code, KeyModifiers::NONE));
                Step::Progress
            }
            ESC => {
                self.buf.pop_front();
                push_event(out, key(KeyCode::Esc, KeyModifiers::NONE));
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
                        push_event(out, key(KeyCode::Esc, KeyModifiers::NONE));
                        Step::Progress
                    }
                    Simple::Key { len, mut event } => {
                        self.buf.drain(..1 + len);
                        event.modifiers |= KeyModifiers::ALT;
                        push_event(out, Event::Key(event));
                        Step::Progress
                    }
                }
            }
        }
    }

    fn parse_control_string(&mut self, out: &mut Vec<InputEvent>) -> Step {
        if self.buf.len() == 2 {
            return Step::NeedMore;
        }
        let graphics = self.buf[1] == b'_';
        if (graphics && self.buf[2] != b'G') || (!graphics && !self.buf[2].is_ascii_digit()) {
            let ch = self.buf[1] as char;
            self.buf.drain(..2);
            push_event(out, key(KeyCode::Char(ch), KeyModifiers::ALT));
            return Step::Progress;
        }
        enum OscScan {
            Complete(usize),
            Aborted(usize),
            Oversized,
            NeedMore,
        }
        let scan = {
            let bytes = self.buf.make_contiguous();
            let mut result = OscScan::NeedMore;
            for (k, &byte) in bytes[2..].iter().enumerate() {
                let pos = 2 + k;
                if byte == 0x07 {
                    result = OscScan::Complete(pos + 1);
                    break;
                }
                if byte == ESC {
                    if pos + 1 == bytes.len() {
                        result = OscScan::NeedMore;
                    } else if bytes[pos + 1] == b'\\' {
                        result = OscScan::Complete(pos + 2);
                    } else {
                        result = OscScan::Aborted(pos);
                    }
                    break;
                }
                if byte < 0x20 {
                    result = OscScan::Aborted(pos);
                    break;
                }
                if k >= MAX_OSC_BYTES {
                    result = OscScan::Oversized;
                    break;
                }
            }
            result
        };
        match scan {
            OscScan::Complete(end) => {
                let packet = &self.buf.make_contiguous()[..end];
                if graphics {
                    if self.kitty_pending
                        && let Some(reply) = packet.strip_prefix(super::kitty::QUERY_REPLY)
                    {
                        self.kitty_pending = false;
                        if reply == b"OK\x1b\\" {
                            out.push(InputEvent::KittySupported);
                        }
                    }
                } else if let Some(rgb) = crate::theme::parse_osc11_packet(packet) {
                    out.push(InputEvent::TerminalBg(rgb));
                }
                self.buf.drain(..end);
                Step::Progress
            }
            OscScan::Aborted(pos) => {
                self.buf.drain(..pos);
                Step::Progress
            }
            OscScan::Oversized => {
                self.buf.drain(..2 + MAX_OSC_BYTES);
                self.skip_osc_esc = Some(false);
                Step::Progress
            }
            OscScan::NeedMore => Step::NeedMore,
        }
    }

    fn parse_csi(&mut self, out: &mut Vec<InputEvent>) -> Step {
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
            push_event(out, key(KeyCode::Esc, KeyModifiers::NONE));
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
        if final_byte == b'n' && params == b"?997;1" {
            out.push(InputEvent::ColorScheme { light: false });
            return Step::Progress;
        }
        if final_byte == b'n' && params == b"?997;2" {
            out.push(InputEvent::ColorScheme { light: true });
            return Step::Progress;
        }
        if let Some(event) = parse_csi_event(params, final_byte) {
            push_event(out, event);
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

fn push_event(out: &mut Vec<InputEvent>, event: Event) {
    out.push(InputEvent::Event(event));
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
        // xterm modifyOtherKeys sends CSI 27;modifier;code~.
        27 => {
            let code = match parts.next()? {
                "13" => KeyCode::Enter,
                "99" | "67" => KeyCode::Char('c'),
                "118" | "86" => KeyCode::Char('v'),
                _ => return None,
            };
            if parts.next().is_some() {
                return None;
            }
            code
        }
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
        57364..=57398 => KeyCode::F((code - 57363) as u8),
        57399..=57408 => KeyCode::Char((b'0' + (code - 57399) as u8) as char),
        57409 => KeyCode::Char('.'),
        57410 => KeyCode::Char('/'),
        57411 => KeyCode::Char('*'),
        57412 => KeyCode::Char('-'),
        57413 => KeyCode::Char('+'),
        57414 => KeyCode::Enter,
        57415 => KeyCode::Char('='),
        57416 => KeyCode::Char(','),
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
        0xE000..=0xF8FF => return None,
        _ => KeyCode::Char(char::from_u32(code)?),
    };
    if matches!(keycode, KeyCode::Char(_))
        && modifiers.contains(KeyModifiers::SHIFT)
        && let Some(ch) = shifted
    {
        keycode = KeyCode::Char(ch);
        // Only a bare Shift resolves into the shifted character. Keep every
        // extra modifier (Ctrl, Alt, Super, Hyper, Meta) so shortcuts cannot
        // mistake modified chords for their unmodified or plain-Chord forms.
        if modifiers == KeyModifiers::SHIFT {
            modifiers.remove(KeyModifiers::SHIFT);
        }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PasteKind {
    Unknown,
    Text,
    Image,
}

struct Paste {
    data: Vec<u8>,
    kind: PasteKind,
    overflow: bool,
    mark: [u8; 6],
    mark_len: usize,
    text_limit: usize,
    image_limit: usize,
}

impl Default for Paste {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            kind: PasteKind::Unknown,
            overflow: false,
            mark: [0; 6],
            mark_len: 0,
            text_limit: MAX_TEXT_PASTE_BYTES,
            image_limit: MAX_IMAGE_DATA_URL_BYTES,
        }
    }
}

impl Paste {
    fn consume(&mut self, bytes: &[u8], out: &mut Vec<InputEvent>) -> (usize, bool) {
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == PASTE_END[self.mark_len] {
                self.mark[self.mark_len] = byte;
                self.mark_len += 1;
                if self.mark_len == PASTE_END.len() {
                    self.finish(out);
                    return (index + 1, true);
                }
            } else {
                let mark = self.mark;
                let len = self.mark_len;
                self.mark_len = 0;
                for &held in &mark[..len] {
                    self.push(held, out);
                }
                if byte == PASTE_END[0] {
                    self.mark[0] = byte;
                    self.mark_len = 1;
                } else {
                    self.push(byte, out);
                }
            }
        }
        (bytes.len(), false)
    }

    fn push(&mut self, byte: u8, out: &mut Vec<InputEvent>) {
        if self.overflow {
            return;
        }
        match self.kind {
            PasteKind::Unknown => {
                self.data.push(byte);
                self.classify();
                match self.kind {
                    PasteKind::Text if self.data.len() > self.text_limit => self.flush_text(out),
                    PasteKind::Image if self.data.len() > self.image_limit => self.overflow_image(),
                    _ => {}
                }
            }
            PasteKind::Text => {
                if self.data.len() >= self.text_limit {
                    self.flush_text(out);
                }
                self.data.push(byte);
            }
            PasteKind::Image => {
                if self.data.len() < self.image_limit {
                    self.data.push(byte);
                } else {
                    self.overflow_image();
                }
            }
        }
    }

    /// Classify as soon as the non-whitespace prefix rules out/confirms a
    /// `data:image/` URL. Leading whitespace is bounded so classification
    /// cannot be used to allocate the larger image buffer.
    fn classify(&mut self) {
        let Some(start) = self.data.iter().position(|b| !b.is_ascii_whitespace()) else {
            if self.data.len() > MAX_LEADING_WHITESPACE {
                self.kind = PasteKind::Text;
            }
            return;
        };
        let tail = &self.data[start..];
        const PREFIX: &[u8] = b"data:image/";
        let n = tail.len().min(PREFIX.len());
        if !tail[..n].eq_ignore_ascii_case(&PREFIX[..n]) {
            self.kind = PasteKind::Text;
        } else if tail.len() >= PREFIX.len() {
            self.kind = PasteKind::Image;
        }
    }

    fn overflow_image(&mut self) {
        self.overflow = true;
        // Release the partial image before consuming the rest of the paste.
        self.data = Vec::new();
    }

    /// Emit ordinary text in bounded, UTF-8-safe ordered chunks. Bytes of an
    /// incomplete trailing UTF-8 sequence stay for the next chunk.
    fn flush_text(&mut self, out: &mut Vec<InputEvent>) {
        if self.data.is_empty() {
            return;
        }
        let mut bytes = std::mem::take(&mut self.data);
        let cut = match std::str::from_utf8(&bytes) {
            Ok(_) => bytes.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => bytes.len(),
        };
        let carry = bytes.split_off(cut);
        if !bytes.is_empty() {
            push_event(out, Event::Paste(string_from_utf8(bytes)));
        }
        self.data = carry;
    }

    fn finish(&mut self, out: &mut Vec<InputEvent>) {
        if self.kind == PasteKind::Image && self.overflow {
            out.push(InputEvent::ImageTooLarge);
            return;
        }
        let bytes = std::mem::take(&mut self.data);
        push_event(out, Event::Paste(string_from_utf8(bytes)));
    }
}

fn string_from_utf8(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use crossterm::event::MouseButton;

    fn decode_raw(bytes: &[u8]) -> Vec<InputEvent> {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.feed(bytes, &mut events);
        events
    }

    fn event(event: InputEvent) -> Event {
        match event {
            InputEvent::Event(event) => event,
            _ => panic!("unexpected non-key input event"),
        }
    }

    fn decode(bytes: &[u8]) -> Vec<Event> {
        decode_raw(bytes).into_iter().map(event).collect()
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
            events.into_iter().map(event).collect::<Vec<_>>(),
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
        let decoded_events = events.drain(..).map(event).collect::<Vec<_>>();
        assert_eq!(
            decoded_events,
            vec![press(KeyCode::Esc, KeyModifiers::NONE)]
        );
        assert!(!decoder.has_pending());

        decoder.feed(b"a\x1b[1;", &mut events);
        let decoded_events = events.drain(..).map(event).collect::<Vec<_>>();
        assert_eq!(
            decoded_events,
            vec![press(KeyCode::Char('a'), KeyModifiers::NONE)]
        );
        assert!(decoder.has_pending());
        decoder.flush_timeout(&mut events);
        let decoded_events = events.drain(..).map(event).collect::<Vec<_>>();
        assert_eq!(decoded_events[0], press(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(collect_chars(&decoded_events), "[1;");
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
        let decoded_events = events.drain(..).map(event).collect::<Vec<_>>();
        assert_eq!(decoded_events[0], Event::Paste("hello 你".to_string()));
        assert_eq!(collect_chars(&decoded_events[1..]), "tail");

        let events = decode(b"\x1b[200~a\x1b[20xb\x1b[201~");
        assert_eq!(events, vec![Event::Paste("a\x1b[20xb".to_string())]);
    }

    #[test]
    fn decode_modified_enter_separately_from_submit_and_queue() {
        assert_eq!(
            decode(b"\x1b[13;2u\x1b[27;2;13~\x1b[13;3u\r\n"),
            vec![
                press(KeyCode::Enter, KeyModifiers::SHIFT),
                press(KeyCode::Enter, KeyModifiers::SHIFT),
                press(KeyCode::Enter, KeyModifiers::ALT),
                press(KeyCode::Enter, KeyModifiers::NONE),
                press(KeyCode::Char('j'), KeyModifiers::CONTROL),
            ]
        );
    }

    #[test]
    fn xterm_clipboard_keys_preserve_the_shift_modifier() {
        let mods = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            decode(b"\x1b[27;6;67~\x1b[27;6;118~"),
            vec![
                press(KeyCode::Char('c'), mods),
                press(KeyCode::Char('v'), mods)
            ]
        );
    }

    #[test]
    fn csi_u_shifted_aliases_preserve_control_shortcut_modifiers() {
        let both = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            decode(b"\x1b[111:79;6u\x1b[111;6u\x1b[13:13;6u\x1b[99:67;6u"),
            vec![
                press(KeyCode::Char('O'), both),
                press(KeyCode::Char('o'), both),
                press(KeyCode::Enter, both),
                press(KeyCode::Char('C'), both),
            ]
        );
    }

    #[test]
    fn csi_u_preserves_extra_modifiers_with_shifted_characters() {
        assert_eq!(
            decode(b"\x1b[111;13u\x1b[111;37u\x1b[97:65;4u"),
            vec![
                press(
                    KeyCode::Char('o'),
                    KeyModifiers::CONTROL | KeyModifiers::SUPER
                ),
                press(
                    KeyCode::Char('o'),
                    KeyModifiers::CONTROL | KeyModifiers::META
                ),
                press(KeyCode::Char('A'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            ]
        );
    }

    #[test]
    fn traditional_control_characters_keep_their_shortcuts() {
        assert_eq!(
            decode(b"\x0f\x15\x04\r\n"),
            vec![
                press(KeyCode::Char('o'), KeyModifiers::CONTROL),
                press(KeyCode::Char('u'), KeyModifiers::CONTROL),
                press(KeyCode::Char('d'), KeyModifiers::CONTROL),
                press(KeyCode::Enter, KeyModifiers::NONE),
                press(KeyCode::Char('j'), KeyModifiers::CONTROL),
            ]
        );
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
    fn image_outcomes_distinguish_too_large_from_failure_and_accept_large_pngs() {
        let png = b"\x89PNG\r\n\x1a\nsynthetic";
        let InputEvent::Image(bytes) = paste_event(Outcome::Image(png.to_vec())) else {
            panic!("expected image")
        };
        assert_eq!(bytes, png);
        assert!(image_accepts_len(1536 * 1024));
        assert!(image_accepts_len(MAX_SOURCE_BYTES));
        assert!(!image_accepts_len(MAX_SOURCE_BYTES + 1));
        let InputEvent::Image(bytes) = paste_event(Outcome::Image(vec![7; 1536 * 1024])) else {
            panic!("expected 1.5 MiB image");
        };
        assert_eq!(bytes.len(), 1536 * 1024);
        assert!(matches!(
            paste_event(Outcome::TooLarge),
            InputEvent::ImageTooLarge
        ));
        for outcome in [
            Outcome::NoImage,
            Outcome::Unsupported,
            Outcome::Denied,
            Outcome::Busy,
            Outcome::Malformed,
            Outcome::TimedOut,
            Outcome::Cancelled,
        ] {
            assert!(matches!(paste_event(outcome), InputEvent::PasteFailed));
        }
        assert_eq!(MAX_SOURCE_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_TEXT_PASTE_BYTES, 2 * 1024 * 1024);
        assert!(MAX_IMAGE_DATA_URL_BYTES >= MAX_SOURCE_BYTES.div_ceil(3) * 4 + 22);
    }

    #[test]
    fn data_url_paste_larger_than_text_limit_keeps_whole_image_and_order() {
        let png = vec![0_u8; 1536 * 1024];
        let uri = format!(
            "data:image/png;base64,{}",
            base64::prelude::BASE64_STANDARD.encode(&png)
        );
        assert!(uri.len() > MAX_TEXT_PASTE_BYTES);
        assert!(uri.len() <= MAX_IMAGE_DATA_URL_BYTES);
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(uri.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~z");
        let events = decode_raw(&bytes);
        assert_eq!(events.len(), 2);
        match &events[0] {
            InputEvent::Event(Event::Paste(text)) => assert_eq!(text, &uri),
            _ => panic!("unexpected first event"),
        }
        assert_eq!(
            event(events.into_iter().nth(1).unwrap()),
            press(KeyCode::Char('z'), KeyModifiers::NONE)
        );
    }

    #[test]
    fn data_url_paste_with_leading_whitespace_uses_image_limit() {
        let uri = "  \n\tdata:image/png;base64,AAAA";
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(uri.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        let events = decode_raw(&bytes);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            InputEvent::Event(Event::Paste(text)) if text == uri
        ));
    }

    #[test]
    fn oversized_image_data_url_emits_too_large_and_preserves_following_input() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.feed(b"\x1b[200~", &mut events);
        decoder.paste.as_mut().unwrap().image_limit = 32;
        decoder.feed(
            b"data:image/png;base64,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\x1b[201~Z",
            &mut events,
        );
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], InputEvent::ImageTooLarge));
        assert_eq!(
            event(events.into_iter().nth(1).unwrap()),
            press(KeyCode::Char('Z'), KeyModifiers::NONE)
        );
        assert!(decoder.paste.is_none());
    }

    #[test]
    fn ordinary_text_paste_keeps_limit_without_silent_loss_or_split_utf8() {
        let text = "ab你cd好ef你的文本";
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.feed(b"\x1b[200~", &mut events);
        decoder.paste.as_mut().unwrap().text_limit = 8;
        decoder.feed(text.as_bytes(), &mut events);
        decoder.feed(b"\x1b[201~Q", &mut events);
        let mut pasted = String::new();
        let mut chunks = 0;
        let mut tail = None;
        for decoded in events {
            match decoded {
                InputEvent::Event(Event::Paste(chunk)) => {
                    assert!(chunk.len() <= 8, "chunk too long: {chunk:?}");
                    pasted.push_str(&chunk);
                    chunks += 1;
                }
                InputEvent::Event(Event::Key(key)) => {
                    assert_eq!(key.code, KeyCode::Char('Q'));
                    assert!(tail.is_none());
                    tail = Some(());
                }
                _ => panic!("unexpected non-paste input event"),
            }
        }
        assert!(chunks > 1);
        assert_eq!(pasted, text, "text paste lost or reordered bytes");
        assert!(tail.is_some(), "key after paste must follow it");
    }

    #[test]
    fn dec_mode_2031_color_scheme_reports_decode_across_chunk_splits() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        for &byte in b"\x1b[?997;1n\x1b[?997;2n" {
            decoder.feed(&[byte], &mut events);
        }
        assert!(!decoder.has_pending());
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            InputEvent::ColorScheme { light: false }
        ));
        assert!(matches!(events[1], InputEvent::ColorScheme { light: true }));
    }

    #[test]
    fn osc11_replies_decode_across_splits_without_leaking_text() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        let stream = b"a\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\b\x1b]11;rgb:efef/f1f1/f5f5\x07c";
        for &byte in stream {
            decoder.feed(&[byte], &mut events);
        }
        assert!(!decoder.has_pending());
        assert_eq!(events.len(), 5);
        assert!(matches!(
            events[0],
            InputEvent::Event(Event::Key(KeyEvent {
                code: KeyCode::Char('a'),
                modifiers: KeyModifiers::NONE,
                ..
            }))
        ));
        assert!(matches!(
            events[1],
            InputEvent::TerminalBg(rgb) if rgb == crate::theme::Rgb::from_channels(0x1e, 0x1e, 0x2e)
        ));
        assert!(matches!(
            events[2],
            InputEvent::Event(Event::Key(KeyEvent {
                code: KeyCode::Char('b'),
                modifiers: KeyModifiers::NONE,
                ..
            }))
        ));
        assert!(matches!(
            events[3],
            InputEvent::TerminalBg(rgb) if rgb == crate::theme::Rgb::from_channels(0xef, 0xf1, 0xf5)
        ));
        assert!(matches!(
            events[4],
            InputEvent::Event(Event::Key(KeyEvent {
                code: KeyCode::Char('c'),
                modifiers: KeyModifiers::NONE,
                ..
            }))
        ));
    }

    #[test]
    fn kitty_query_preserves_keys_and_handles_fragmented_late_replies() {
        let mut decoder = Decoder {
            kitty_pending: true,
            ..Decoder::default()
        };
        let mut out = Vec::new();
        decoder.feed(b"a\x1b_Gi=222;OK\x1b\\b\x1b[?62;22c", &mut out);
        for &byte in super::super::kitty::QUERY_REPLY {
            decoder.feed(&[byte], &mut out);
            if byte != ESC {
                assert!(decoder.graphics_pending());
            }
        }
        decoder.feed(b"OK\x1b", &mut out);
        assert!(decoder.graphics_pending());
        decoder.feed(b"\\c", &mut out);
        assert!(matches!(out.remove(2), InputEvent::KittySupported));
        assert!(!decoder.kitty_pending);
        assert_eq!(
            collect_chars(&out.into_iter().map(event).collect::<Vec<_>>()),
            "abc"
        );
        assert!(!decoder.has_pending());
    }

    #[test]
    fn kitty_query_recovers_after_timeout_at_every_split() {
        for status in [b"OK\x1b\\".as_slice(), b"EINVAL: unsupported\x1b\\"] {
            let reply = [super::super::kitty::QUERY_REPLY, status].concat();
            for split in 1..reply.len() {
                let mut decoder = Decoder {
                    kitty_pending: true,
                    ..Decoder::default()
                };
                let mut out = Vec::new();
                decoder.feed(&reply[..split], &mut out);
                decoder.flush_timeout(&mut out);
                assert!(!decoder.has_pending());
                // A bare Esc and Alt+_ retain their normal key semantics.
                assert_eq!(out.len(), usize::from(split <= 2));
                out.clear();
                decoder.feed(&[&reply[split..], b"tail"].concat(), &mut out);
                assert!(!decoder.kitty_pending, "split {split}");
                assert!(!decoder.has_pending());
                if status.starts_with(b"OK") {
                    assert!(matches!(out.remove(0), InputEvent::KittySupported));
                }
                assert_eq!(
                    collect_chars(&out.into_iter().map(event).collect::<Vec<_>>()),
                    "tail"
                );
            }
        }
    }

    #[test]
    fn truncated_query_cannot_swallow_later_keys() {
        let mut decoder = Decoder {
            kitty_pending: true,
            ..Decoder::default()
        };
        let mut out = Vec::new();
        decoder.feed(super::super::kitty::QUERY_REPLY, &mut out);
        decoder.flush_timeout(&mut out);
        decoder.feed(b"typed\x1b[D", &mut out);
        assert_eq!(
            event(out.pop().unwrap()),
            press(KeyCode::Left, KeyModifiers::NONE)
        );
        assert_eq!(
            collect_chars(&out.into_iter().map(event).collect::<Vec<_>>()),
            "typed"
        );
        assert!(!decoder.has_pending());
    }

    #[test]
    fn kitty_errors_duplicates_and_paste_cannot_enable_graphics() {
        let mut decoder = Decoder {
            kitty_pending: true,
            ..Decoder::default()
        };
        let mut out = Vec::new();
        let reply = [super::super::kitty::QUERY_REPLY, b"OK\x1b\\"].concat();
        decoder.feed(b"\x1b[200~", &mut out);
        decoder.feed(&reply, &mut out);
        decoder.feed(b"\x1b[201~", &mut out);
        assert_eq!(
            event(out.pop().unwrap()),
            Event::Paste(String::from_utf8(reply.clone()).unwrap())
        );
        assert!(decoder.kitty_pending);
        decoder.feed(super::super::kitty::QUERY_REPLY, &mut out);
        decoder.feed(b"EINVAL: unsupported\x1b\\", &mut out);
        assert!(!decoder.kitty_pending);
        decoder.feed(&reply, &mut out);
        decoder.feed(b"\x1b_Gi=1;part", &mut out);
        decoder.flush_timeout(&mut out);
        assert!(!decoder.has_pending());
        assert!(out.is_empty());
        decoder.feed(b"\x1b_", &mut out);
        decoder.flush_timeout(&mut out);
        assert_eq!(
            event(out.pop().unwrap()),
            press(KeyCode::Char('_'), KeyModifiers::ALT)
        );
    }

    #[test]
    fn alt_right_bracket_and_stalled_or_oversized_osc_behave_cleanly() {
        // Alt+] followed by timeout emits Alt+].
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.feed(b"\x1b]", &mut events);
        assert!(events.is_empty() && decoder.has_pending());
        decoder.flush_timeout(&mut events);
        assert!(!decoder.has_pending());
        assert_eq!(
            events.drain(..).map(event).collect::<Vec<_>>(),
            vec![press(KeyCode::Char(']'), KeyModifiers::ALT)]
        );

        // Alt+] followed immediately by non-digit 'a' emits Alt+] then 'a'.
        assert_eq!(
            decode(b"\x1b]a"),
            vec![
                press(KeyCode::Char(']'), KeyModifiers::ALT),
                press(KeyCode::Char('a'), KeyModifiers::NONE),
            ]
        );

        // Stalled partial OSC reply discards cleanly on timeout without leaking text.
        decoder.feed(b"\x1b]11;rgb:1234", &mut events);
        assert!(events.is_empty() && decoder.has_pending());
        decoder.flush_timeout(&mut events);
        assert!(events.is_empty() && !decoder.has_pending());

        // Oversized OSC body skips cleanly up to ST and preserves following keys.
        let mut big = b"\x1b]11;".to_vec();
        big.resize(big.len() + MAX_OSC_BYTES + 64, b'x');
        big.extend_from_slice(b"\x1b\\z");
        let events = decode(&big);
        assert_eq!(events, vec![press(KeyCode::Char('z'), KeyModifiers::NONE)]);
    }

    #[test]
    fn kitty_csi_u_numpad_fkeys_and_modifier_only_pua_keys() {
        // Modifier-only / lock PUA keys produce zero events.
        assert_eq!(
            decode(b"\x1b[57441;2u\x1b[57442;5u\x1b[57358u"),
            Vec::<Event>::new()
        );
        // Numpad and F-keys decode cleanly.
        assert_eq!(
            decode(b"\x1b[57399u\x1b[57408u\x1b[57413u\x1b[57409u\x1b[57364u\x1b[57398u"),
            vec![
                press(KeyCode::Char('0'), KeyModifiers::NONE),
                press(KeyCode::Char('9'), KeyModifiers::NONE),
                press(KeyCode::Char('+'), KeyModifiers::NONE),
                press(KeyCode::Char('.'), KeyModifiers::NONE),
                press(KeyCode::F(1), KeyModifiers::NONE),
                press(KeyCode::F(35), KeyModifiers::NONE),
            ]
        );
    }
}
