//! A small state snapshot per wrapped answer row lets the viewport start inside a fence.
use super::{Line, Tone};
mod table;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Markdown {
    fence: Option<(u8, u16)>,
}

fn fence(text: &str) -> Option<(u8, u16, &str)> {
    let body = text.trim_start_matches(' ');
    if text.len() - body.len() > 3 {
        return None;
    }
    let mark = *body.as_bytes().first()?;
    if !matches!(mark, b'`' | b'~') {
        return None;
    }
    let n = body.bytes().take_while(|b| *b == mark).count();
    (n >= 3).then_some((mark, n.try_into().ok()?, body[n..].trim()))
}

impl Markdown {
    pub(super) fn table(lines: &[&str], width: usize) -> Option<(usize, Vec<String>)> {
        table::render(lines, width)
    }
    pub(super) fn in_code(self) -> bool {
        self.fence.is_some()
    }
    pub(super) fn advance(&mut self, text: &str) {
        if let Some((mark, n, tail)) = fence(text) {
            match self.fence {
                Some((opener, len)) if mark == opener && n >= len && tail.is_empty() => {
                    self.fence = None
                }
                None if mark != b'`' || !tail.contains('`') => self.fence = Some((mark, n)),
                _ => (),
            }
        }
    }
    pub(super) fn push(self, line: &mut Line, text: &str, width: usize) {
        let mut next = self;
        next.advance(text);
        if self.fence != next.fence {
            if let Some((_, _, language)) = fence(text) {
                let opening = next.fence.is_some();
                line.push(Tone::Rule, if opening { "╭─ " } else { "╰──" });
                if opening {
                    line.push(Tone::Muted, language);
                }
            }
        } else if self.fence.is_some() {
            if line.width() + 2 + unicode_width::UnicodeWidthStr::width(text) <= width {
                line.push(Tone::Rule, "│ ");
            }
            line.push(Tone::Code, text);
        } else {
            let trimmed = text.trim_start_matches(' ');
            let indent = text.len() - trimmed.len();
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
                inline(line, &trimmed[hashes + 1..], Tone::Accent);
            } else if trimmed.starts_with(['-', '*', '+']) && trimmed[1..].starts_with(' ') {
                line.push(Tone::Text, &text[..indent]);
                line.push(Tone::Accent, "• ");
                inline(line, &trimmed[2..], Tone::Text);
            } else if let Some(quote) = trimmed.strip_prefix("> ") {
                line.push(Tone::Rule, "│ ");
                inline(line, quote, Tone::Muted);
            } else {
                inline(line, text, Tone::Text);
            }
        }
    }
}

// Hide only matched delimiters. A partial stream or a split span stays readable.
fn inline(line: &mut Line, text: &str, base: Tone) {
    let mut start = 0;
    let mut i = 0;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        let (len, end, tone) = match bytes[i] {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                line.push(base, &text[start..i]);
                line.push(base, &text[i + 1..i + 2]);
                i += 2;
                start = i;
                continue;
            }
            b'`' => {
                let n = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                (n, table::find_backticks(bytes, i + n, n), Tone::Violet)
            }
            b'*' | b'~' => {
                let double = bytes.get(i + 1) == Some(&bytes[i]);
                let (marker, tone) = match (bytes[i], double) {
                    (b'*', true) => ("**", Tone::Bold),
                    (b'*', false) => ("*", Tone::Italic),
                    (b'~', true) => ("~~", Tone::Strike),
                    _ => {
                        i += 1;
                        continue;
                    }
                };
                let from = i + marker.len();
                let end = text[from..].find(marker).map(|n| from + n).filter(|&to| {
                    let part = &text[from..to];
                    !part.is_empty() && part.trim() == part && !part.ends_with('\\')
                });
                (marker.len(), end, tone)
            }
            _ => {
                i += 1;
                continue;
            }
        };
        if let Some(end) = end {
            line.push(base, &text[start..i]);
            line.push(tone, &text[i + len..end]);
            i = end + len;
            start = i;
        } else {
            i += len;
        }
    }
    line.push(base, &text[start..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::line::Palette;
    use unicode_width::UnicodeWidthStr;
    #[test]
    fn markdown_keeps_code_verbatim_and_never_widens_a_row() {
        let mut md = Markdown::default();
        for (raw, expected) in [
            ("## 标题", "标题"),
            ("- **粗体** 和 `a  b`", "• 粗体 和 a  b"),
            ("```rust", "╭─ rust"),
            ("  let x = `a` + **n**;", "  let x = `a` + **n**;"),
            ("```", "╰──"),
            ("__init__ **open", "__init__ **open"),
            ("`未完成", "`未完成"),
            ("目录\\**file", "目录**file"),
            ("## **Title**", "Title"),
            ("> *quote* and ~~old~~", "│ quote and old"),
            ("a * b * c", "a * b * c"),
        ] {
            let mut row = Line::default();
            md.push(&mut row, raw, raw.width());
            md.advance(raw);
            assert_eq!(row.text, expected);
            assert!(row.width() <= raw.width());
            let mut out = vec![];
            row.write(&mut out, Palette::Plain);
            assert_eq!(out, expected.as_bytes());
        }
    }
    #[test]
    fn long_fences_require_matching_end() {
        let mut md = Markdown::default();
        md.advance("~~~~python");
        md.advance("~~~");
        md.advance("```");
        assert!(md.fence.is_some());
        md.advance("~~~~");
        assert!(md.fence.is_none());
    }
}
