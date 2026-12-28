//! Bounded Kitty OSC 5522 clipboard reads for a raw input layer.
//!
//! The module sits before keyboard decoding, owns no terminal file descriptor,
//! and never accesses the clipboard, filesystem, environment, or network. It
//! only classifies bytes that are already being read by the host's input owner:
//!
//! * A terminal paste event offers a MIME list and a one-use password. The
//!   focused input chooses whether to accept it. Unsolicited content and
//!   late replies are discarded. A forwarded Ctrl+Shift+V can still start
//!   an explicit read with a mode query.
//! * While a request is active, ordinary bytes pass through immediately. At
//!   most [`MAX_PREFIX_BYTES`] escape-prefixed bytes are held while they could
//!   still be a protocol prefix; a mismatching byte flushes them unchanged and
//!   is processed again. A pending lone Escape is delivered after
//!   `prefix_timeout_ms` when idle, or cancels the request while active.
//! * After a protocol packet starts, times out, or exceeds a limit, its late
//!   rest is dropped as reply text up to `max_packet_bytes + 2` bytes, or until
//!   BEL/ST/a non-reply byte ends the resync. This is the deliberate tradeoff
//!   that keeps late protocol bytes out of user input while bounding how much
//!   input can be suppressed.
//! * Every buffer and every wait has a fixed limit from [`Config`]. Packet
//!   bodies are capped by `max_packet_bytes`. Only one bounded payload is
//!   buffered. A requested text stream supersedes a PNG fallback.
//!
//! This layer is meant to sit in front of keyboard decoding. It does not by
//! itself replace crossterm's `EventStream`: on Unix sessions its private
//! parser consumes bytes from the raw terminal descriptor, so it cannot run
//! beside `EventStream` without stealing or reordering bytes. Integrate this
//! module only in an input owner that sends every raw byte through
//! [`PasteReader::feed`]/[`PasteReader::poll`] first. Windows uses the
//! crossterm `EventStream` path directly.
//!
//! Never expose clipboard contents or paste grants in diagnostics.

use crate::{clipboard::MAX_TEXT_PASTE_BYTES, raster::MAX_SOURCE_BYTES};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use std::fmt;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const PACKET_PREFIX: &[u8] = b"\x1b]5522;";
const MODE_PREFIX: &[u8] = b"\x1b[?5522;";
const PNG_MIME_BASE64: &[u8] = b"aW1hZ2UvcG5n";
const TEXT_MIME_BASE64: &[u8] = b"dGV4dC9wbGFpbg==";
const UTF8_MIME_BASE64: &[u8] = b"dGV4dC9wbGFpbjtjaGFyc2V0PXV0Zi04";
const MAX_LIST_BYTES: usize = 16 * 1024;
const MODE_PREFIX_BYTES: usize = MODE_PREFIX.len();
const MAX_PREFIX_BYTES: usize = MODE_PREFIX_BYTES + 3;
/// Protocol maximum is 4096 decoded bytes per DATA packet, but terminals
/// commonly send 2-3 KiB chunks; budget conservatively for 1 KiB chunks.
const KITTY_CHUNK_ESTIMATE_BYTES: usize = 1024;
/// OK, DONE, and a little slack for empty/duplicate protocol packets.
const PACKET_COUNT_SLACK: usize = 8;
// Base64 of a maximum-size source image, about 85.3 MiB for a 64 MiB PNG.
const MAX_BASE64_BYTES: usize = MAX_SOURCE_BYTES.div_ceil(3) * 4;
// Worst-case encoded transfer at 256 KiB/s, plus the 60 s permission wait,
// mode query, and margin. The total deadline stays strictly bounded.
const MAX_TOTAL_TIMEOUT_MS: u64 =
    60_000 + ((MAX_BASE64_BYTES as u64 * 1000) / (256 * 1024)) + 30_000;

const _: () = assert!(MODE_PREFIX_BYTES + 3 == MAX_PREFIX_BYTES);
const _: () = assert!(PACKET_PREFIX.len() < MAX_PREFIX_BYTES);

/// The payload decodes to `text/plain image/png`.
const TEXT_REQUEST: &[u8] = b"\x1b[?5522$p\x1b]5522;type=read;dGV4dC9wbGFpbiBpbWFnZS9wbmc=\x1b\\";

/// Limits and timeouts for one reader. All values are hard bounds.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Maximum bytes of one OSC 5522 packet body, excluding prefix and terminator.
    pub max_packet_bytes: usize,
    /// Maximum decoded PNG bytes returned for one request.
    pub max_image_bytes: usize,
    /// Maximum complete OSC 5522 packets considered during one request.
    pub max_packets: usize,
    /// Time allowed for the DECRQM report on a forwarded Ctrl+Shift+V.
    pub mode_timeout_ms: u64,
    /// Time allowed for the first read reply after the mode report.
    pub reply_timeout_ms: u64,
    /// Longest pause between complete packets during a transfer.
    pub transfer_idle_timeout_ms: u64,
    /// Longest pause inside one packet body.
    pub packet_idle_timeout_ms: u64,
    /// Hard deadline for the whole transfer.
    pub total_timeout_ms: u64,
    /// How long an ambiguous/certain protocol prefix may wait for its next byte.
    pub prefix_timeout_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_packet_bytes: 8 * 1024,
            max_image_bytes: MAX_SOURCE_BYTES,
            max_packets: MAX_SOURCE_BYTES
                .div_ceil(KITTY_CHUNK_ESTIMATE_BYTES)
                .saturating_add(PACKET_COUNT_SLACK),
            mode_timeout_ms: 2_000,
            reply_timeout_ms: 60_000,
            transfer_idle_timeout_ms: 5_000,
            packet_idle_timeout_ms: 1_000,
            total_timeout_ms: MAX_TOTAL_TIMEOUT_MS,
            prefix_timeout_ms: 100,
        }
    }
}

/// A grant belongs to a single terminal paste, including its selection and formats.
#[derive(PartialEq, Eq)]
pub struct Offer {
    password: String,
    primary: bool,
    mime: &'static str,
}

impl Offer {
    fn new(password: &[u8], primary: bool) -> Option<Self> {
        if password.is_empty() || password.len() > 1024 {
            return None;
        }
        // Only validated base64 may be reflected into a terminal control sequence.
        BASE64_STANDARD.decode(password).ok()?;
        Some(Self {
            password: std::str::from_utf8(password).ok()?.to_owned(),
            primary,
            mime: "",
        })
    }
}

/// The terminal offered data or answered a clipboard request.
#[derive(PartialEq, Eq)]
pub enum Outcome {
    Offer(Offer),
    /// Decoded `image/png` bytes from the terminal. Caller owns the buffer.
    Image(Vec<u8>),
    Text(String),
    TextTooLarge,
    /// The terminal finished the transfer without sending any PNG data.
    NoImage,
    /// Mode 5522 is unavailable or the DECRQM query timed out.
    Unsupported,
    /// The terminal refused the clipboard read (`EPERM`).
    Denied,
    /// The terminal was busy (`EBUSY`).
    Busy,
    /// The decoded image exceeded the source byte limit.
    TooLarge,
    /// The reply did not follow OSC 5522.
    Malformed,
    /// No complete reply arrived within the configured deadline.
    TimedOut,
    /// The user pressed Escape or a stalled prefix cancelled the request.
    Cancelled,
}

impl Outcome {
    /// Stable, payload-free status name for UI notices and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Offer(_) => "offer",
            Self::Image(_) => "image",
            Self::Text(_) => "text",
            Self::TextTooLarge => "text_too_large",
            Self::NoImage => "no_image",
            Self::Unsupported => "unsupported",
            Self::Denied => "denied",
            Self::Busy => "busy",
            Self::TooLarge => "too_large",
            Self::Malformed => "malformed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Debug for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Image(bytes) => f.debug_struct("Image").field("len", &bytes.len()).finish(),
            other => f.write_str(other.kind()),
        }
    }
}

/// Returned by [`PasteReader::begin`] when another request or protocol suffix
/// still owns the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestPending;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Png,
    PreferText,
    Text,
}

/// Incremental filter and single-request state machine for OSC 5522.
pub struct PasteReader {
    config: Config,
    active: Option<Active>,
    parser: Parser,
    data: Vec<u8>,
    format: Format,
    listing: Option<Offer>,
    packets: usize,
}

impl PasteReader {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            active: None,
            parser: Parser::Normal,
            data: Vec::new(),
            format: Format::Png,
            listing: None,
            packets: 0,
        }
    }

    pub fn can_begin(&self) -> bool {
        self.active.is_none() && matches!(self.parser, Parser::Normal)
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Earliest protocol or request deadline that needs a [`Self::poll`] call.
    #[allow(dead_code)]
    pub fn next_deadline_ms(&self) -> Option<u64> {
        let active = self.active.map(|active| active.phase.deadline());
        let parser = match &self.parser {
            Parser::Normal => None,
            Parser::Prefix(prefix) => Some(prefix.deadline),
            Parser::Guard(guard) if guard.len > guard.base_len => Some(guard.deadline),
            Parser::Guard(_) => None,
            Parser::Packet(packet) => Some(packet.deadline),
            Parser::Resync(resync) => resync.escape_deadline,
        };
        match (active, parser) {
            (Some(active), Some(parser)) => Some(active.min(parser)),
            (active, parser) => active.or(parser),
        }
    }

    pub fn accept(&mut self, now_ms: u64, offer: Offer, allow_image: bool) -> Option<Vec<u8>> {
        if !self.can_begin() || (offer.mime == "image/png" && !allow_image) {
            return None;
        }
        self.start_transfer(now_ms);
        self.format = if offer.mime == "image/png" {
            Format::Png
        } else {
            Format::Text
        };
        let selection = if offer.primary { ":loc=primary" } else { "" };
        let mime = BASE64_STANDARD.encode(offer.mime);
        Some(
            format!(
                "\x1b]5522;type=read:name=UGFzdGUgZXZlbnQ=:pw={}{};{}\x1b\\",
                offer.password, selection, mime
            )
            .into_bytes(),
        )
    }

    fn start_transfer(&mut self, now_ms: u64) {
        self.packets = 0;
        self.data.clear();
        let total_deadline = now_ms.saturating_add(self.config.total_timeout_ms);
        let deadline = now_ms
            .saturating_add(self.config.reply_timeout_ms)
            .min(total_deadline);
        self.active = Some(Active {
            total_deadline,
            phase: Phase::AwaitingReply { deadline },
        });
    }

    /// Direct fallback when a terminal forwards Ctrl+Shift+V as a keystroke.
    pub fn begin(&mut self, now_ms: u64) -> Result<&'static [u8], RequestPending> {
        if !self.can_begin() {
            return Err(RequestPending);
        }
        self.data.clear();
        self.packets = 0;
        let total_deadline = now_ms.saturating_add(self.config.total_timeout_ms);
        let deadline = now_ms
            .saturating_add(self.config.mode_timeout_ms)
            .min(total_deadline);
        self.active = Some(Active {
            total_deadline,
            phase: Phase::AwaitingMode { deadline },
        });
        self.format = Format::PreferText;
        Ok(TEXT_REQUEST)
    }

    /// Routes input bytes through the reader, appending every non-protocol byte
    /// unchanged to `input` in arrival order.
    ///
    /// Returns at most one outcome. After a request ends, bytes still arriving
    /// for it are discarded; ordinary bytes continue to be appended to `input`.
    pub fn feed(&mut self, now_ms: u64, bytes: &[u8], input: &mut Vec<u8>) -> Option<Outcome> {
        let mut outcome = self.poll(now_ms, input);
        for &byte in bytes {
            self.feed_byte(now_ms, byte, input, &mut outcome);
        }
        outcome
    }

    /// Applies timeouts without new input. Call regularly while active, and
    /// while `can_begin` is false after a stalled protocol prefix.
    pub fn poll(&mut self, now_ms: u64, input: &mut Vec<u8>) -> Option<Outcome> {
        let mut outcome = None;
        if let Some(active) = self.active
            && now_ms >= active.phase.deadline()
        {
            let kind = match active.phase {
                Phase::AwaitingMode { .. } => Outcome::Unsupported,
                Phase::AwaitingReply { .. } | Phase::Receiving { .. } => Outcome::TimedOut,
            };
            self.fail_active(kind, &mut outcome);
            self.abandon_protocol_prefix_or_packet(now_ms);
        }
        self.expire_parser(now_ms, input, &mut outcome);
        outcome
    }

    fn feed_byte(
        &mut self,
        now_ms: u64,
        byte: u8,
        input: &mut Vec<u8>,
        outcome: &mut Option<Outcome>,
    ) {
        loop {
            let parser = std::mem::replace(&mut self.parser, Parser::Normal);
            let mut reprocess = false;
            match parser {
                Parser::Normal => {
                    if byte == ESC {
                        self.parser =
                            Parser::Prefix(Prefix::start(now_ms, self.config.prefix_timeout_ms));
                    } else {
                        input.push(byte);
                    }
                }
                Parser::Prefix(mut prefix) => {
                    if prefix.len >= MAX_PREFIX_BYTES {
                        input.extend_from_slice(&prefix.bytes[..prefix.len]);
                        reprocess = true;
                    } else {
                        prefix.bytes[prefix.len] = byte;
                        let len = prefix.len + 1;
                        match classify_prefix(&prefix.bytes[..len]) {
                            PrefixMatch::Possible => {
                                prefix.len = len;
                                prefix.deadline =
                                    now_ms.saturating_add(self.config.prefix_timeout_ms);
                                self.parser = Parser::Prefix(prefix);
                            }
                            PrefixMatch::Packet => {
                                self.parser = Parser::Packet(Packet::start(
                                    now_ms,
                                    self.config.packet_idle_timeout_ms,
                                ));
                            }
                            PrefixMatch::Mode(support) => {
                                self.on_mode_report(support, now_ms, outcome);
                            }
                            PrefixMatch::Invalid => {
                                input.extend_from_slice(&prefix.bytes[..prefix.len]);
                                reprocess = true;
                            }
                        }
                    }
                }
                Parser::Guard(mut guard) => {
                    if guard.len >= MAX_PREFIX_BYTES {
                        input.extend_from_slice(&guard.bytes[guard.base_len..guard.len]);
                        reprocess = true;
                    } else {
                        guard.bytes[guard.len] = byte;
                        let len = guard.len + 1;
                        match classify_prefix(&guard.bytes[..len]) {
                            PrefixMatch::Possible => {
                                guard.len = len;
                                guard.deadline =
                                    now_ms.saturating_add(self.config.prefix_timeout_ms);
                                self.parser = Parser::Guard(guard);
                            }
                            PrefixMatch::Packet => {
                                self.parser = Parser::Packet(Packet::start(
                                    now_ms,
                                    self.config.packet_idle_timeout_ms,
                                ));
                            }
                            PrefixMatch::Mode(_) => {
                                // A late mode report after the request ended is dropped.
                            }
                            PrefixMatch::Invalid => {
                                input.extend_from_slice(&guard.bytes[guard.base_len..guard.len]);
                                reprocess = true;
                            }
                        }
                    }
                }
                Parser::Packet(packet) => {
                    if packet.escape_pending {
                        if byte == b'\\' {
                            let body = packet.body;
                            self.on_packet(&body, now_ms, outcome);
                        } else {
                            self.fail_active(Outcome::Malformed, outcome);
                            self.parser = self.resync();
                        }
                    } else {
                        match byte {
                            BEL => self.on_packet(&packet.body, now_ms, outcome),
                            ESC => {
                                let mut packet = packet;
                                packet.escape_pending = true;
                                packet.deadline =
                                    now_ms.saturating_add(self.config.packet_idle_timeout_ms);
                                self.parser = Parser::Packet(packet);
                            }
                            _ => {
                                let mut packet = packet;
                                if packet.try_append(
                                    byte,
                                    self.config.max_packet_bytes,
                                    now_ms,
                                    self.config.packet_idle_timeout_ms,
                                ) {
                                    self.parser = Parser::Packet(packet);
                                } else {
                                    self.fail_active(Outcome::Malformed, outcome);
                                    self.parser = self.resync();
                                }
                            }
                        }
                    }
                }
                Parser::Resync(mut resync) => {
                    if resync.escape_deadline.is_some() {
                        if byte == b'\\' {
                            // ST terminates the late packet; both bytes are dropped.
                        } else {
                            input.push(ESC);
                            reprocess = true;
                        }
                    } else if resync.remaining == 0 {
                        reprocess = true;
                    } else {
                        match byte {
                            BEL => {}
                            ESC => {
                                resync.escape_deadline =
                                    Some(now_ms.saturating_add(self.config.prefix_timeout_ms));
                                self.parser = Parser::Resync(resync);
                            }
                            _ if is_reply_text_byte(byte) => {
                                resync.remaining -= 1;
                                if resync.remaining > 0 {
                                    self.parser = Parser::Resync(resync);
                                }
                            }
                            _ => reprocess = true,
                        }
                    }
                }
            }
            if !reprocess {
                break;
            }
            // `self.parser` is Normal here; process the unconsumed byte again.
            if self.parser_is_not_normal() {
                break;
            }
        }
    }

    fn parser_is_not_normal(&self) -> bool {
        !matches!(self.parser, Parser::Normal)
    }

    fn expire_parser(&mut self, now_ms: u64, input: &mut Vec<u8>, outcome: &mut Option<Outcome>) {
        match std::mem::replace(&mut self.parser, Parser::Normal) {
            Parser::Prefix(prefix) if now_ms >= prefix.deadline => {
                self.prefix_timed_out(prefix, now_ms, input, outcome);
            }
            Parser::Guard(guard) if guard.len > guard.base_len && now_ms >= guard.deadline => {
                // A partial continuation stalled. Drop only those extra
                // protocol-looking bytes. With no extra bytes the guard stays
                // armed for the next byte, which resolves it immediately unless
                // it really continues the protocol.
                let _ = guard;
            }
            Parser::Packet(packet) if now_ms >= packet.deadline => {
                self.fail_active(Outcome::TimedOut, outcome);
                self.parser = self.resync();
            }
            Parser::Resync(resync)
                if resync
                    .escape_deadline
                    .is_some_and(|deadline| now_ms >= deadline) =>
            {
                input.push(ESC);
            }
            other => self.parser = other,
        }
    }

    fn prefix_timed_out(
        &mut self,
        prefix: Prefix,
        now_ms: u64,
        input: &mut Vec<u8>,
        outcome: &mut Option<Outcome>,
    ) {
        if self.active.is_some() {
            let kind = if prefix.len == 1 {
                Outcome::Cancelled
            } else {
                Outcome::TimedOut
            };
            self.fail_active(kind, outcome);
        } else if should_deliver_idle_prefix(&prefix.bytes[..prefix.len]) {
            input.extend_from_slice(&prefix.bytes[..prefix.len]);
        }
        self.parser = Parser::Guard(Guard {
            bytes: prefix.bytes,
            base_len: prefix.len,
            len: prefix.len,
            deadline: now_ms.saturating_add(self.config.prefix_timeout_ms),
        });
    }

    fn abandon_protocol_prefix_or_packet(&mut self, now_ms: u64) {
        match std::mem::replace(&mut self.parser, Parser::Normal) {
            Parser::Prefix(prefix) => {
                self.parser = Parser::Guard(Guard {
                    bytes: prefix.bytes,
                    base_len: prefix.len,
                    len: prefix.len,
                    deadline: now_ms.saturating_add(self.config.prefix_timeout_ms),
                });
            }
            Parser::Packet(_) => {
                self.parser = self.resync();
            }
            other => self.parser = other,
        }
    }

    fn resync(&self) -> Parser {
        Parser::Resync(Resync {
            // Room for one maximal packet body plus BEL or ESC \.
            remaining: self.config.max_packet_bytes.saturating_add(2).max(1),
            escape_deadline: None,
        })
    }

    fn on_mode_report(&mut self, support: ModeSupport, now_ms: u64, outcome: &mut Option<Outcome>) {
        let Some(active) = self.active else {
            return;
        };
        match active.phase {
            Phase::AwaitingMode { .. } => match support {
                ModeSupport::Supported => {
                    let deadline = now_ms
                        .saturating_add(self.config.reply_timeout_ms)
                        .min(active.total_deadline);
                    self.active = Some(Active {
                        total_deadline: active.total_deadline,
                        phase: Phase::AwaitingReply { deadline },
                    });
                }
                ModeSupport::Unsupported => {
                    self.fail_active(Outcome::Unsupported, outcome);
                }
            },
            Phase::AwaitingReply { .. } | Phase::Receiving { .. } => {}
        }
    }

    fn on_packet(&mut self, body: &[u8], now_ms: u64, outcome: &mut Option<Outcome>) {
        let Some(packet) = parse_packet(body) else {
            self.fail_active(Outcome::Malformed, outcome);
            return;
        };
        if packet.kind != b"read" {
            return;
        }
        if self.active.is_none() {
            if packet.status != b"OK" {
                return;
            }
            let Some(offer) = packet
                .password
                .and_then(|pw| Offer::new(pw, packet.primary))
            else {
                return;
            };
            self.start_transfer(now_ms);
            self.listing = Some(offer);
        }
        let Some(active) = self.active else {
            return;
        };
        self.packets += 1;
        if self.packets > self.config.max_packets {
            self.fail_active(Outcome::Malformed, outcome);
            return;
        }
        if let Some(offer) = &self.listing {
            if packet
                .password
                .is_some_and(|pw| pw != offer.password.as_bytes())
                || (packet.status == b"OK" && self.packets != 1)
            {
                self.fail_active(Outcome::Malformed, outcome);
                return;
            }
        } else if packet.password.is_some() {
            // A second paste listing cannot be part of a pending content reply.
            self.fail_active(Outcome::Busy, outcome);
            return;
        }
        match packet.status {
            b"OK" => {
                self.enter_receiving(active, now_ms);
            }
            b"DATA" => {
                self.enter_receiving(active, now_ms);
                match packet.mime {
                    Some(b"Lg==") if self.listing.is_some() => {
                        self.append_payload(packet.payload, outcome)
                    }
                    _ if self.listing.is_some() => self.fail_active(Outcome::Malformed, outcome),
                    Some(TEXT_MIME_BASE64 | UTF8_MIME_BASE64) if self.format != Format::Png => {
                        if self.format == Format::PreferText {
                            self.data.clear();
                            self.format = Format::Text;
                        }
                        self.append_payload(packet.payload, outcome);
                    }
                    Some(PNG_MIME_BASE64) if self.format != Format::Text => {
                        self.append_payload(packet.payload, outcome);
                    }
                    _ => (),
                }
            }
            b"DONE" => {
                if let Some(mut offer) = self.listing.take() {
                    let formats = self.data.split(u8::is_ascii_whitespace);
                    let preferred = ["text/plain;charset=utf-8", "text/plain", "image/png"]
                        .into_iter()
                        .find(|mime| formats.clone().any(|value| value == mime.as_bytes()));
                    self.active = None;
                    self.data.clear();
                    if let Some(mime) = preferred {
                        offer.mime = mime;
                        self.set_outcome(Outcome::Offer(offer), outcome);
                    } else {
                        self.set_outcome(Outcome::NoImage, outcome);
                    }
                } else if self.data.is_empty() {
                    self.fail_active(Outcome::NoImage, outcome);
                } else {
                    let data = std::mem::take(&mut self.data);
                    self.active = None;
                    let result = if self.format == Format::Text {
                        String::from_utf8(data).map_or(Outcome::Malformed, Outcome::Text)
                    } else {
                        Outcome::Image(data)
                    };
                    self.set_outcome(result, outcome);
                }
            }
            b"EPERM" => self.fail_active(Outcome::Denied, outcome),
            b"EBUSY" => self.fail_active(Outcome::Busy, outcome),
            b"ENOSYS" => self.fail_active(Outcome::Unsupported, outcome),
            _ => self.fail_active(Outcome::Malformed, outcome),
        }
    }

    fn enter_receiving(&mut self, active: Active, now_ms: u64) {
        let deadline = now_ms
            .saturating_add(self.config.transfer_idle_timeout_ms)
            .min(active.total_deadline);
        self.active = Some(Active {
            total_deadline: active.total_deadline,
            phase: Phase::Receiving { deadline },
        });
    }

    fn append_payload(&mut self, payload: &[u8], outcome: &mut Option<Outcome>) {
        let Some(decoded_len) = base64_decoded_len(payload) else {
            self.fail_active(Outcome::Malformed, outcome);
            return;
        };
        let (limit, too_large) = if self.listing.is_some() {
            (MAX_LIST_BYTES, Outcome::Malformed)
        } else if self.format == Format::Text {
            (MAX_TEXT_PASTE_BYTES, Outcome::TextTooLarge)
        } else {
            (self.config.max_image_bytes, Outcome::TooLarge)
        };
        if decoded_len > limit.saturating_sub(self.data.len()) {
            self.fail_active(too_large, outcome);
            return;
        }
        let start = self.data.len();
        self.data.resize(start + decoded_len, 0);
        match BASE64_STANDARD.decode_slice(payload, &mut self.data[start..]) {
            Ok(written) => self.data.truncate(start + written),
            Err(_) => {
                self.data.truncate(start);
                self.fail_active(Outcome::Malformed, outcome);
            }
        }
    }

    fn fail_active(&mut self, outcome: Outcome, slot: &mut Option<Outcome>) {
        if self.active.is_some() {
            self.active = None;
            self.listing = None;
            self.data.clear();
            self.set_outcome(outcome, slot);
        }
    }

    fn set_outcome(&mut self, outcome: Outcome, slot: &mut Option<Outcome>) {
        if slot.is_none() {
            *slot = Some(outcome);
        }
    }
}

#[derive(Clone, Copy)]
struct Active {
    total_deadline: u64,
    phase: Phase,
}

#[derive(Clone, Copy)]
enum Phase {
    AwaitingMode { deadline: u64 },
    AwaitingReply { deadline: u64 },
    Receiving { deadline: u64 },
}

impl Phase {
    fn deadline(self) -> u64 {
        match self {
            Self::AwaitingMode { deadline }
            | Self::AwaitingReply { deadline }
            | Self::Receiving { deadline } => deadline,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeSupport {
    Supported,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrefixMatch {
    Possible,
    Packet,
    Mode(ModeSupport),
    Invalid,
}

fn classify_prefix(bytes: &[u8]) -> PrefixMatch {
    if bytes.first() != Some(&ESC) {
        return PrefixMatch::Invalid;
    }
    if bytes == PACKET_PREFIX {
        return PrefixMatch::Packet;
    }
    if bytes.len() < PACKET_PREFIX.len() && PACKET_PREFIX.starts_with(bytes) {
        return PrefixMatch::Possible;
    }
    if bytes.len() <= MODE_PREFIX_BYTES {
        if MODE_PREFIX.starts_with(bytes) {
            return PrefixMatch::Possible;
        }
    } else if bytes.starts_with(MODE_PREFIX) {
        match &bytes[MODE_PREFIX_BYTES..] {
            [digit] if digit.is_ascii_digit() => return PrefixMatch::Possible,
            [digit, b'$'] if digit.is_ascii_digit() => return PrefixMatch::Possible,
            [digit, b'$', b'y'] if digit.is_ascii_digit() => {
                let supported = matches!(digit, b'1'..=b'3');
                return PrefixMatch::Mode(if supported {
                    ModeSupport::Supported
                } else {
                    ModeSupport::Unsupported
                });
            }
            _ => {}
        }
    }
    PrefixMatch::Invalid
}

fn should_deliver_idle_prefix(bytes: &[u8]) -> bool {
    matches!(bytes, b"\x1b" | b"\x1b[" | b"\x1b]")
}

fn is_reply_text_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'+' | b'/' | b'=' | b':' | b';' | b'_' | b'-' | b'$')
}

fn base64_decoded_len(encoded: &[u8]) -> Option<usize> {
    if encoded.is_empty() {
        return Some(0);
    }
    if !encoded.len().is_multiple_of(4) {
        return None;
    }
    let mut len = (encoded.len() / 4).checked_mul(3)?;
    if encoded.ends_with(b"==") {
        len = len.checked_sub(2)?;
    } else if encoded.ends_with(b"=") {
        len = len.checked_sub(1)?;
    }
    Some(len)
}

struct ParsedPacket<'a> {
    kind: &'a [u8],
    status: &'a [u8],
    mime: Option<&'a [u8]>,
    password: Option<&'a [u8]>,
    primary: bool,
    payload: &'a [u8],
}

fn parse_packet(body: &[u8]) -> Option<ParsedPacket<'_>> {
    let split = body.iter().position(|&byte| byte == b';');
    let metadata = split.map_or(body, |index| &body[..index]);
    let payload = split.map_or(&[][..], |index| &body[index + 1..]);
    let mut kind = None;
    let mut status = &[][..];
    let mut mime = None;
    let mut password = None;
    let mut primary = false;
    if metadata.is_empty() {
        return None;
    }
    for field in metadata.split(|&byte| byte == b':') {
        let equals = field.iter().position(|&byte| byte == b'=')?;
        let (key, value) = field.split_at(equals);
        let value = &value[1..];
        match key {
            b"type" => kind = Some(value),
            b"status" => status = value,
            b"mime" => mime = Some(value),
            b"pw" if password.is_none() => password = Some(value),
            b"pw" => return None,
            b"loc" if value == b"primary" => primary = true,
            b"loc" if value != b"clipboard" => return None,
            _ => {}
        }
    }
    Some(ParsedPacket {
        kind: kind?,
        status,
        mime,
        password,
        primary,
        payload,
    })
}

struct Prefix {
    bytes: [u8; MAX_PREFIX_BYTES],
    len: usize,
    deadline: u64,
}

impl Prefix {
    fn start(now_ms: u64, timeout_ms: u64) -> Self {
        let mut bytes = [0; MAX_PREFIX_BYTES];
        bytes[0] = ESC;
        Self {
            bytes,
            len: 1,
            deadline: now_ms.saturating_add(timeout_ms),
        }
    }
}

struct Guard {
    bytes: [u8; MAX_PREFIX_BYTES],
    base_len: usize,
    len: usize,
    deadline: u64,
}

struct Packet {
    body: Vec<u8>,
    deadline: u64,
    escape_pending: bool,
}

impl Packet {
    fn start(now_ms: u64, timeout_ms: u64) -> Self {
        Self {
            body: Vec::new(),
            deadline: now_ms.saturating_add(timeout_ms),
            escape_pending: false,
        }
    }

    fn try_append(
        &mut self,
        byte: u8,
        max_packet_bytes: usize,
        now_ms: u64,
        timeout_ms: u64,
    ) -> bool {
        if self.body.len() >= max_packet_bytes {
            return false;
        }
        if self.body.len() == self.body.capacity() {
            let grow = self
                .body
                .capacity()
                .saturating_mul(2)
                .max(64)
                .min(max_packet_bytes);
            if grow > self.body.capacity() {
                self.body.reserve_exact(grow - self.body.len());
            }
        }
        self.body.push(byte);
        self.deadline = now_ms.saturating_add(timeout_ms);
        true
    }
}

struct Resync {
    remaining: usize,
    escape_deadline: Option<u64>,
}

impl Resync {
    #[cfg(test)]
    fn escape_pending(&self) -> bool {
        self.escape_deadline.is_some()
    }
}

enum Parser {
    Normal,
    Prefix(Prefix),
    Guard(Guard),
    Packet(Packet),
    Resync(Resync),
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nsynthetic-image";
    const OUT: &[u8] = b"\x1b\\";

    fn config() -> Config {
        Config {
            max_packet_bytes: 128,
            max_image_bytes: 64,
            max_packets: 16,
            mode_timeout_ms: 100,
            reply_timeout_ms: 500,
            transfer_idle_timeout_ms: 200,
            packet_idle_timeout_ms: 50,
            total_timeout_ms: 1_000,
            prefix_timeout_ms: 20,
        }
    }

    fn b64(bytes: &[u8]) -> String {
        BASE64_STANDARD.encode(bytes)
    }

    fn mode_report(code: u8) -> Vec<u8> {
        format!("\x1b[?5522;{code}$y").into_bytes()
    }

    fn packet(status: &str, mime: Option<&str>, payload: &[u8], bel: bool) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(PACKET_PREFIX);
        out.extend_from_slice(b"type=read:status=");
        out.extend_from_slice(status.as_bytes());
        if let Some(mime) = mime {
            out.extend_from_slice(b":mime=");
            out.extend_from_slice(mime.as_bytes());
        }
        out.extend_from_slice(b";");
        out.extend_from_slice(payload);
        out.push(if bel { BEL } else { ESC });
        if !bel {
            out.push(b'\\');
        }
        out
    }

    fn data_packet(chunk: &[u8], bel: bool) -> Vec<u8> {
        packet("DATA", Some("aW1hZ2UvcG5n"), b64(chunk).as_bytes(), bel)
    }

    fn ok_packet() -> Vec<u8> {
        packet("OK", None, b"", false)
    }

    fn done_packet() -> Vec<u8> {
        packet("DONE", None, b"", false)
    }

    fn full_reply() -> Vec<u8> {
        let mut out = mode_report(2);
        out.extend_from_slice(&ok_packet());
        out.extend_from_slice(&data_packet(&PNG[..7], false));
        out.extend_from_slice(&data_packet(&PNG[7..], true));
        out.extend_from_slice(&done_packet());
        out
    }

    fn expect_kind(outcome: Option<Outcome>, expected: &str) {
        let outcome = outcome.expect("expected an outcome");
        assert_eq!(outcome.kind(), expected, "unexpected outcome {outcome:?}");
    }

    fn feed_all(
        reader: &mut PasteReader,
        now: u64,
        bytes: &[u8],
        input: &mut Vec<u8>,
    ) -> Option<Outcome> {
        reader.feed(now, bytes, input)
    }

    #[test]
    fn default_limits_cover_the_shared_64_mib_source_limit() {
        let config = Config::default();
        assert_eq!(MAX_SOURCE_BYTES, 64 * 1024 * 1024);
        assert_eq!(config.max_image_bytes, MAX_SOURCE_BYTES);
        let conservative_packets = MAX_SOURCE_BYTES.div_ceil(1024) + PACKET_COUNT_SLACK;
        assert_eq!(config.max_packets, conservative_packets);
        assert!(config.max_packets >= MAX_SOURCE_BYTES.div_ceil(4096) + 4);
        assert!(config.total_timeout_ms > 120_000);
        assert!(config.total_timeout_ms >= 60_000 + 180_000);
        assert!(MAX_BASE64_BYTES > config.max_image_bytes);
    }

    #[test]
    fn default_reader_accepts_a_one_and_a_half_mib_image_in_4096_byte_chunks() {
        let mut reader = PasteReader::new(Config::default());
        let mut input = Vec::new();
        let image = vec![0x5a; 1536 * 1024];
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        assert_eq!(feed_all(&mut reader, 2, &ok_packet(), &mut input), None);
        for (index, chunk) in image.chunks(4096).enumerate() {
            let packet = data_packet(chunk, index % 2 == 0);
            assert_eq!(
                feed_all(&mut reader, 3 + index as u64, &packet, &mut input),
                None
            );
        }
        let mut done = done_packet();
        done.push(b'x');
        let outcome = feed_all(
            &mut reader,
            3 + image.len().div_ceil(4096) as u64,
            &done,
            &mut input,
        );
        match outcome.unwrap() {
            Outcome::Image(bytes) => assert_eq!(bytes, image),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(input, b"x");
    }

    #[test]
    fn png_requires_a_grant_and_an_image_capable_input() {
        let mut reader = PasteReader::new(config());
        let listing = b"\x1b]5522;type=read:status=OK:pw=YWJj\x1b\\\x1b]5522;type=read:status=DATA:mime=Lg==;aW1hZ2UvcG5n\x1b\\\x1b]5522;type=read:status=DONE\x1b\\";
        for allowed in [false, true] {
            let mut input = Vec::new();
            let Some(Outcome::Offer(offer)) = feed_all(&mut reader, 0, listing, &mut input) else {
                panic!("expected a paste offer")
            };
            assert!(input.is_empty());
            let request = reader.accept(1, offer, allowed);
            if allowed {
                assert_eq!(
                    request.unwrap(),
                    b"\x1b]5522;type=read:name=UGFzdGUgZXZlbnQ=:pw=YWJj;aW1hZ2UvcG5n\x1b\\"
                );
                assert_eq!(
                    feed_all(&mut reader, 2, &full_reply(), &mut input),
                    Some(Outcome::Image(PNG.to_vec()))
                );
            } else {
                assert!(request.is_none());
                assert!(reader.can_begin());
            }
        }
    }

    #[test]
    fn idle_reader_discards_unsolicited_content_without_a_grant() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        assert!(reader.can_begin());
        assert_eq!(feed_all(&mut reader, 0, b"hello", &mut input), None);
        assert_eq!(input, b"hello");
        input.clear();
        assert_eq!(feed_all(&mut reader, 1, &full_reply(), &mut input), None);
        assert!(input.is_empty());
        assert_eq!(feed_all(&mut reader, 2, b"ok", &mut input), None);
        assert_eq!(input, b"ok");
    }

    #[test]
    fn module_never_interprets_a_ctrl_v_byte_as_itself() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        assert_eq!(feed_all(&mut reader, 0, b"\x16", &mut input), None);
        assert_eq!(input, b"\x16");
        assert!(reader.can_begin());
        assert!(!reader.is_active());
        assert_eq!(reader.begin(1).unwrap(), TEXT_REQUEST);
    }

    #[test]
    fn a_key_after_an_idle_escape_guard_releases_the_reader() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        feed_all(&mut reader, 0, b"\x1b", &mut input);
        let timeout = reader.config.prefix_timeout_ms;
        assert_eq!(reader.poll(timeout, &mut input), None);
        assert_eq!(input, b"\x1b");
        assert!(!reader.can_begin());
        assert_eq!(
            feed_all(&mut reader, timeout + 1, b"\x16", &mut input),
            None
        );
        assert_eq!(input, b"\x1b\x16");
        assert!(reader.can_begin());
        assert_eq!(reader.begin(timeout + 2).unwrap(), TEXT_REQUEST);
    }

    #[test]
    fn begin_is_explicit_and_only_one_request_can_be_active() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        assert_eq!(reader.begin(0).unwrap(), TEXT_REQUEST);
        assert!(reader.is_active());
        assert_eq!(reader.begin(1), Err(RequestPending));
        feed_all(&mut reader, 2, &mode_report(2), &mut input);
        assert_eq!(reader.begin(3), Err(RequestPending));
    }

    #[test]
    fn mode_report_supported_leads_to_bounded_image() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        assert_eq!(feed_all(&mut reader, 1, &mode_report(2), &mut input), None);
        assert_eq!(feed_all(&mut reader, 2, &ok_packet(), &mut input), None);
        assert_eq!(
            feed_all(&mut reader, 3, &data_packet(&PNG[..7], false), &mut input),
            None
        );
        assert_eq!(
            feed_all(&mut reader, 4, &data_packet(&PNG[7..], true), &mut input),
            None
        );
        let outcome = feed_all(&mut reader, 5, &done_packet(), &mut input).unwrap();
        assert!(input.is_empty());
        match outcome {
            Outcome::Image(bytes) => assert_eq!(bytes, PNG),
            other => panic!("unexpected {other:?}"),
        }
        assert!(!reader.is_active());
        assert!(reader.can_begin());
    }

    #[test]
    fn unsupported_mode_outcome_and_input_are_isolated() {
        for code in [0, 4] {
            let mut reader = PasteReader::new(config());
            let mut input = Vec::new();
            reader.begin(0).unwrap();
            let outcome = feed_all(&mut reader, 1, &mode_report(code), &mut input);
            expect_kind(outcome, "unsupported");
            assert!(input.is_empty());
            assert_eq!(feed_all(&mut reader, 2, b"ok", &mut input), None);
            assert_eq!(input, b"ok");
            assert!(reader.can_begin());
        }
    }

    #[test]
    fn every_split_and_one_byte_chunks_produce_the_same_image() {
        let reply = full_reply();
        for split in 0..=reply.len() {
            let mut reader = PasteReader::new(config());
            let mut input = Vec::new();
            reader.begin(0).unwrap();
            let mut outcome = feed_all(&mut reader, 1, &reply[..split], &mut input);
            let second = feed_all(&mut reader, 2, &reply[split..], &mut input);
            if outcome.is_none() {
                outcome = second;
            }
            assert!(input.is_empty(), "split {split}");
            match outcome.unwrap() {
                Outcome::Image(bytes) => assert_eq!(bytes, PNG, "split {split}"),
                other => panic!("split {split}: unexpected {other:?}"),
            }
        }

        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        let mut outcome = None;
        for (index, byte) in reply.iter().enumerate() {
            let got = feed_all(&mut reader, 10 + index as u64, &[*byte], &mut input);
            if got.is_some() {
                assert!(outcome.is_none());
                outcome = got;
            }
        }
        assert!(input.is_empty());
        match outcome.unwrap() {
            Outcome::Image(bytes) => assert_eq!(bytes, PNG),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn ordinary_bytes_and_escape_keys_pass_while_waiting() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        let mut outcome = feed_all(&mut reader, 1, &mode_report(2), &mut input);
        assert!(outcome.is_none());
        let typed = b"hello\x1b[A\x1b]x";
        outcome = feed_all(&mut reader, 2, typed, &mut input);
        assert!(outcome.is_none());
        assert_eq!(input, typed);
        // A complete reply still arrives after the ordinary bytes.
        let mut reply = ok_packet();
        reply.extend_from_slice(&data_packet(PNG, false));
        reply.extend_from_slice(&done_packet());
        outcome = feed_all(&mut reader, 3, &reply, &mut input);
        match outcome.unwrap() {
            Outcome::Image(bytes) => assert_eq!(bytes, PNG),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(input, typed);
    }

    #[test]
    fn data_without_ok_and_other_statuses_are_handled() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        // DATA without a preceding OK enters receiving.
        let mut reply = data_packet(PNG, false);
        reply.extend_from_slice(&done_packet());
        let outcome = feed_all(&mut reader, 2, &reply, &mut input);
        match outcome.unwrap() {
            Outcome::Image(bytes) => assert_eq!(bytes, PNG),
            other => panic!("unexpected {other:?}"),
        }

        for (status, expected) in [
            ("EPERM", "denied"),
            ("EBUSY", "busy"),
            ("ENOSYS", "unsupported"),
            ("WHAT", "malformed"),
        ] {
            let mut reader = PasteReader::new(config());
            let mut input = Vec::new();
            reader.begin(0).unwrap();
            feed_all(&mut reader, 1, &mode_report(2), &mut input);
            let reply = packet(status, None, b"", false);
            expect_kind(feed_all(&mut reader, 2, &reply, &mut input), expected);
            assert!(input.is_empty());
        }
    }

    #[test]
    fn a_text_paste_keeps_one_format_and_never_logs_or_replays_its_contents() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        let mime = Some("dGV4dC9wbGFpbg==");
        assert_eq!(reader.begin(0).unwrap(), TEXT_REQUEST);
        let reply = [
            mode_report(2),
            ok_packet(),
            packet("DATA", mime, b64(b"private").as_bytes(), false),
            data_packet(PNG, true),
            done_packet(),
        ]
        .concat();
        let result = reader.feed(1, &reply, &mut input).unwrap();
        assert_eq!(format!("{result:?}"), "text");
        assert_eq!(result, Outcome::Text("private".into()));
        assert_eq!(reader.feed(2, &reply, &mut input), None);
        assert!(input.is_empty());
        reader.begin(3).unwrap();
        let bad = [
            mode_report(2),
            packet("DATA", mime, b"/w==", true),
            done_packet(),
        ]
        .concat();
        assert_eq!(reader.feed(4, &bad, &mut input), Some(Outcome::Malformed));
        reader.begin(5).unwrap();
        reader.format = Format::Text;
        reader.data.resize(MAX_TEXT_PASTE_BYTES, b'x');
        let extra = packet("DATA", mime, b"eA==", true);
        assert_eq!(
            reader.feed(6, &extra, &mut input),
            Some(Outcome::TextTooLarge)
        );
        assert!(reader.data.is_empty());
    }

    #[test]
    fn empty_and_wrong_mime_replies_report_no_image() {
        for reply in [
            {
                let mut value = ok_packet();
                value.extend_from_slice(&done_packet());
                value
            },
            {
                let mut value = packet("DATA", Some("dGV4dC9odG1s"), b"aGVsbG8=", false);
                value.extend_from_slice(&done_packet());
                value
            },
        ] {
            let mut reader = PasteReader::new(config());
            let mut input = Vec::new();
            reader.begin(0).unwrap();
            feed_all(&mut reader, 1, &mode_report(2), &mut input);
            expect_kind(feed_all(&mut reader, 2, &reply, &mut input), "no_image");
            assert!(input.is_empty());
        }
    }

    #[test]
    fn malformed_packets_and_bad_base64_report_malformed() {
        for body in [
            b"type=read:status=DATA:mime=aW1hZ2UvcG5n;not base64!".as_slice(),
            b"type=read:status".as_slice(),
            b"status=OK".as_slice(),
            b"type=read:status=DATA:mime=aW1hZ2UvcG5n;A===".as_slice(),
        ] {
            let mut reader = PasteReader::new(config());
            let mut input = Vec::new();
            reader.begin(0).unwrap();
            feed_all(&mut reader, 1, &mode_report(2), &mut input);
            let mut raw = Vec::new();
            raw.extend_from_slice(PACKET_PREFIX);
            raw.extend_from_slice(body);
            raw.extend_from_slice(OUT);
            expect_kind(feed_all(&mut reader, 2, &raw, &mut input), "malformed");
            assert!(input.is_empty());
        }
    }

    #[test]
    fn oversized_packet_is_malformed_and_the_rest_is_resynced() {
        let mut cfg = config();
        cfg.max_packet_bytes = 64;
        let mut reader = PasteReader::new(cfg);
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        let mut raw = Vec::new();
        raw.extend_from_slice(PACKET_PREFIX);
        raw.extend_from_slice(b"type=read:status=DATA:mime=aW1hZ2UvcG5n;");
        raw.extend(std::iter::repeat_n(b'A', 30));
        let outcome = feed_all(&mut reader, 2, &raw, &mut input);
        expect_kind(outcome, "malformed");
        assert!(input.is_empty());
        // The remainder is reply text and is dropped until a non-reply byte.
        let mut rest = b"QUJD".to_vec();
        rest.push(BEL);
        assert_eq!(feed_all(&mut reader, 3, &rest, &mut input), None);
        assert!(input.is_empty());
        assert_eq!(feed_all(&mut reader, 4, b"ok", &mut input), None);
        assert_eq!(input, b"ok");
        assert!(reader.data.capacity() <= reader.config.max_image_bytes);
    }

    #[test]
    fn image_limit_is_enforced_across_packets() {
        let mut cfg = config();
        cfg.max_image_bytes = 16;
        let mut reader = PasteReader::new(cfg);
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        feed_all(&mut reader, 2, &ok_packet(), &mut input);
        feed_all(&mut reader, 3, &data_packet(&PNG[..8], false), &mut input);
        feed_all(&mut reader, 4, &data_packet(&PNG[8..16], false), &mut input);
        let outcome = feed_all(&mut reader, 5, &data_packet(&PNG[16..], true), &mut input);
        expect_kind(outcome, "too_large");
        assert!(input.is_empty());
        assert!(reader.data.capacity() <= 16);
        // Later packets from the failed transfer are ignored while idle.
        assert_eq!(feed_all(&mut reader, 6, &done_packet(), &mut input), None);
        assert!(input.is_empty());
    }

    #[test]
    fn packet_count_is_bounded() {
        let mut cfg = config();
        cfg.max_packets = 3;
        let mut reader = PasteReader::new(cfg);
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        feed_all(&mut reader, 2, &ok_packet(), &mut input);
        feed_all(&mut reader, 3, &data_packet(b"", false), &mut input);
        feed_all(&mut reader, 4, &data_packet(b"", false), &mut input);
        let outcome = feed_all(&mut reader, 5, &data_packet(b"", false), &mut input);
        expect_kind(outcome, "malformed");
        assert!(input.is_empty());
    }

    #[test]
    fn packet_stall_times_out_and_drops_late_rest_without_leaking_input() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        // Stop in the middle of a DATA packet.
        let partial = b"\x1b]5522;type=read:status=DATA:mime=aW1hZ2UvcG5n;QU";
        assert_eq!(feed_all(&mut reader, 2, partial, &mut input), None);
        expect_kind(
            reader.poll(2 + reader.config.packet_idle_timeout_ms, &mut input),
            "timed_out",
        );
        assert!(input.is_empty());
        // Late reply text is discarded until BEL ends the packet.
        assert_eq!(feed_all(&mut reader, 100, b"JDREVG\x07", &mut input), None);
        assert!(input.is_empty());
        assert_eq!(feed_all(&mut reader, 101, b"ok", &mut input), None);
        assert_eq!(input, b"ok");
        // A complete late packet after the timeout is still filtered while idle.
        input.clear();
        let mut reply = ok_packet();
        reply.extend_from_slice(&data_packet(PNG, false));
        reply.extend_from_slice(&done_packet());
        assert_eq!(feed_all(&mut reader, 102, &reply, &mut input), None);
        assert!(input.is_empty());
    }

    #[test]
    fn resync_keeps_room_for_the_st_terminator_after_a_maximal_body() {
        let mut cfg = config();
        cfg.max_packet_bytes = 32;
        let mut reader = PasteReader::new(cfg);
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        assert_eq!(feed_all(&mut reader, 2, PACKET_PREFIX, &mut input), None);
        expect_kind(
            reader.poll(2 + reader.config.packet_idle_timeout_ms, &mut input),
            "timed_out",
        );
        // The late rest is a maximal packet body followed by ST. Every byte,
        // including ESC and the backslash, must be dropped.
        let mut late = vec![b'A'; 32];
        late.extend_from_slice(b"\x1b\\");
        assert_eq!(feed_all(&mut reader, 100, &late, &mut input), None);
        assert!(input.is_empty());
        assert_eq!(feed_all(&mut reader, 101, b"ok", &mut input), None);
        assert_eq!(input, b"ok");
    }

    #[test]
    fn request_deadline_discards_late_full_reply_and_keeps_input() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        let deadline = 1 + reader.config.reply_timeout_ms;
        expect_kind(reader.poll(deadline, &mut input), "timed_out");
        assert!(input.is_empty());
        assert_eq!(
            feed_all(&mut reader, deadline + 1, &full_reply(), &mut input),
            None
        );
        assert!(input.is_empty());
        assert_eq!(feed_all(&mut reader, deadline + 2, b"ok", &mut input), None);
        assert_eq!(input, b"ok");
        assert!(reader.can_begin());
    }

    #[test]
    fn mode_deadline_reports_unsupported_and_filters_late_reports() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        expect_kind(
            reader.poll(reader.config.mode_timeout_ms, &mut input),
            "unsupported",
        );
        assert_eq!(
            feed_all(&mut reader, 200, &mode_report(2), &mut input),
            None
        );
        assert!(input.is_empty());
        assert_eq!(feed_all(&mut reader, 201, b"ok", &mut input), None);
        assert_eq!(input, b"ok");
    }

    #[test]
    fn escape_cancels_active_request_and_guard_drops_late_continuation() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        assert_eq!(feed_all(&mut reader, 2, b"\x1b", &mut input), None);
        expect_kind(
            reader.poll(2 + reader.config.prefix_timeout_ms, &mut input),
            "cancelled",
        );
        assert!(input.is_empty());
        let late = b"]5522;type=read:status=OK\x07";
        assert_eq!(feed_all(&mut reader, 50, late, &mut input), None);
        assert!(input.is_empty());
        assert_eq!(feed_all(&mut reader, 51, b"ok", &mut input), None);
        assert_eq!(input, b"ok");
    }

    #[test]
    fn idle_escape_is_delivered_promptly_and_late_protocol_suffix_is_dropped() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        assert_eq!(feed_all(&mut reader, 0, b"a\x1b", &mut input), None);
        assert_eq!(input, b"a");
        assert_eq!(
            reader.poll(reader.config.prefix_timeout_ms, &mut input),
            None
        );
        assert_eq!(input, b"a\x1b");
        let late = b"]5522;type=read:status=OK\x07";
        assert_eq!(feed_all(&mut reader, 30, late, &mut input), None);
        assert_eq!(input, b"a\x1b");
        assert_eq!(feed_all(&mut reader, 31, b"ok", &mut input), None);
        assert_eq!(input, b"a\x1bok");
    }

    #[test]
    fn idle_escape_sequence_that_is_not_protocol_passes_unchanged() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        let keys = b"\x1b[A\x1b]x\x1b[?25h";
        assert_eq!(feed_all(&mut reader, 0, keys, &mut input), None);
        assert_eq!(input, keys);
    }

    #[test]
    fn one_idle_prefix_timeout_flushes_pending_bytes_once() {
        let mut reader = PasteReader::new(config());
        let mut input = Vec::new();
        feed_all(&mut reader, 0, b"\x1b[", &mut input);
        assert!(input.is_empty());
        reader.poll(reader.config.prefix_timeout_ms, &mut input);
        assert_eq!(input, b"\x1b[");
        reader.poll(reader.config.prefix_timeout_ms + 100, &mut input);
        assert_eq!(input, b"\x1b[");
        // The guard stays armed for a possible continuation. The next ordinary
        // byte resolves it immediately and is preserved.
        assert!(!reader.can_begin());
        let timeout = reader.config.prefix_timeout_ms;
        feed_all(&mut reader, timeout + 101, b"a", &mut input);
        assert_eq!(input, b"\x1b[a");
        assert!(reader.can_begin());
    }

    #[test]
    fn debug_output_redacts_image_bytes() {
        let outcome = Outcome::Image(b"secret-clipboard-bytes".to_vec());
        let text = format!("{outcome:?}");
        assert_eq!(text, "Image { len: 22 }");
        assert!(!text.contains("secret"));
        assert_eq!(Outcome::TimedOut.kind(), "timed_out");
        assert_eq!(Outcome::Malformed.kind(), "malformed");
    }

    #[test]
    fn parser_buffers_stay_within_limits_for_long_input() {
        let mut cfg = config();
        cfg.max_packet_bytes = 64;
        cfg.max_image_bytes = 32;
        let mut reader = PasteReader::new(cfg);
        let mut input = Vec::new();
        reader.begin(0).unwrap();
        feed_all(&mut reader, 1, &mode_report(2), &mut input);
        let mut raw = Vec::new();
        raw.extend_from_slice(PACKET_PREFIX);
        raw.extend(std::iter::repeat_n(b'A', 64));
        feed_all(&mut reader, 2, &raw, &mut input);
        match &reader.parser {
            Parser::Packet(packet) => {
                assert!(packet.body.len() <= cfg.max_packet_bytes);
                assert!(packet.body.capacity() <= cfg.max_packet_bytes);
            }
            Parser::Resync(resync) => assert!(resync.remaining <= cfg.max_packet_bytes + 2),
            _ => {}
        }
        // Overrun transitions to resync with a bounded drop budget.
        feed_all(&mut reader, 3, b"A", &mut input);
        match &reader.parser {
            Parser::Resync(resync) => {
                assert!(resync.remaining <= cfg.max_packet_bytes + 2);
                assert!(!resync.escape_pending());
            }
            other => panic!("unexpected state {}", parser_name(other)),
        }
        // Once the resync byte budget is spent or a non-reply byte appears,
        // ordinary bytes pass again without unbounded buffer growth.
        feed_all(&mut reader, 4, &vec![b'A'; 1_000], &mut input);
        assert!(input.len() <= 1_000);
        assert!(reader.data.len() <= cfg.max_image_bytes);
    }

    fn parser_name(parser: &Parser) -> &'static str {
        match parser {
            Parser::Normal => "normal",
            Parser::Prefix(_) => "prefix",
            Parser::Guard(_) => "guard",
            Parser::Packet(_) => "packet",
            Parser::Resync(_) => "resync",
        }
    }
}
