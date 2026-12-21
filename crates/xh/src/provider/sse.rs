//! Decode event boundaries before interpreting JSON or UTF-8. A network read
//! may stop inside a multibyte character, the initial BOM, or a CRLF pair.
// One SSE event carries a bounded model message; the line limit also leaves
// room for the `data:` framing. The round total remains capped at 16 MiB.
const EVENT_LIMIT: usize = 10 * 1024 * 1024;
const LINE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Decoder {
    line: Vec<u8>,
    data: Vec<u8>,
    skip_lf: bool,
    seen_line: bool,
}

impl Decoder {
    pub(crate) fn feed(
        &mut self,
        bytes: &[u8],
        mut on_event: impl FnMut(&[u8]) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        for &byte in bytes {
            let skip = self.skip_lf && byte == b'\n';
            self.skip_lf = byte == b'\r';
            if skip {
                continue;
            }
            if !matches!(byte, b'\r' | b'\n') {
                if self.line.len() >= LINE_LIMIT {
                    return Err("SSE line exceeds limit");
                }
                self.line.push(byte);
                continue;
            }
            let mut line = self.line.as_slice();
            if !self.seen_line {
                line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
                self.seen_line = true;
            }
            if line.is_empty() && !self.data.is_empty() {
                self.data.pop(); // Only the final data field loses its newline.
                on_event(&self.data)?;
                self.data.clear();
            } else if let Some(field) = line
                .strip_prefix(b"data:")
                .or_else(|| (line == b"data").then_some(&[][..]))
            {
                let value = field.strip_prefix(b" ").unwrap_or(field);
                if self.data.len() + value.len() > EVENT_LIMIT {
                    return Err("SSE event exceeds limit");
                }
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            }
            self.line.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_every_split_and_ignores_unterminated_events() {
        let bytes = "\u{feff}: note\r\nevent: message\ndata: 你\r\ndata:好\r\rdata\n\ndata:  x\n\ndata: tail\n".as_bytes();
        for i in 0..=bytes.len() {
            let mut decoder = Decoder::default();
            let mut events = vec![];
            for chunk in [&bytes[..i], &bytes[i..]] {
                decoder
                    .feed(chunk, |data| {
                        events.push(String::from_utf8(data.to_vec()).unwrap());
                        Ok(())
                    })
                    .unwrap();
            }
            assert_eq!(events, ["你\n好", "", " x"]);
        }
    }
    #[test]
    fn line_and_event_limits_are_independent() {
        let mut decoder = Decoder::default();
        decoder.feed(&vec![b'x'; LINE_LIMIT], |_| Ok(())).unwrap();
        assert_eq!(
            decoder.feed(b"x", |_| Ok(())),
            Err("SSE line exceeds limit")
        );
        for extra in 0..=1 {
            let payload = format!(
                "data:{}\ndata:{}\n\n",
                "x".repeat(EVENT_LIMIT / 2),
                "y".repeat(EVENT_LIMIT / 2 - 1 + extra)
            );
            let result = Decoder::default().feed(payload.as_bytes(), |data| {
                assert_eq!(data.len(), EVENT_LIMIT);
                Ok(())
            });
            assert_eq!(result.is_ok(), extra == 0);
        }
    }
    #[test]
    fn accepts_large_tool_argument_events() {
        let payload = format!("data: {}\n\n", "x".repeat(2 * 1024 * 1024));
        let mut size = 0;
        Decoder::default()
            .feed(payload.as_bytes(), |data| {
                size = data.len();
                Ok(())
            })
            .unwrap();
        assert_eq!(size, 2 * 1024 * 1024);
    }
}
