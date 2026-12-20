//! Stream raw answer lines into styled rows; inline styles survive soft wraps.
use super::text::wrap_line;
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
    pub(super) fn table(lines: &[&str], width: usize) -> Option<(usize, Vec<Line>)> {
        table::render(lines, width)
    }
    pub(super) fn in_code(self) -> bool {
        self.fence.is_some()
    }
    fn advance(&mut self, text: &str) {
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
    /// Render one raw answer line into width-bounded styled rows.
    pub(super) fn line(&mut self, raw: &str, width: usize) -> Vec<Line> {
        let styled = self.render(raw, width);
        wrap_line(&styled, width)
    }
    pub(super) fn render(&mut self, raw: &str, width: usize) -> Line {
        let expanded = if raw.contains('\t') {
            std::borrow::Cow::Owned(raw.replace('\t', "    "))
        } else {
            std::borrow::Cow::Borrowed(raw)
        };
        let raw = expanded.as_ref();
        let mut next = *self;
        next.advance(raw);
        let mut styled = Line::default();
        if self.fence != next.fence {
            if let Some((_, _, language)) = fence(raw) {
                let opening = next.fence.is_some();
                styled.push(Tone::Rule, if opening { "╭─ " } else { "╰──" });
                if opening {
                    styled.push(Tone::Muted, language);
                }
            }
            *self = next;
            return styled;
        }
        if self.fence.is_some() {
            if 2 + unicode_width::UnicodeWidthStr::width(raw) <= width {
                styled.push(Tone::Rule, "│ ");
            }
            styled.push(Tone::Code, raw);
            *self = next;
            return styled;
        }
        *self = next;
        let trimmed = raw.trim_start_matches(' ');
        let indent = raw.len() - trimmed.len();
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            inline(&mut styled, &trimmed[hashes + 1..], Tone::Accent);
        } else if trimmed.starts_with(['-', '*', '+']) && trimmed[1..].starts_with(' ') {
            styled.push(Tone::Text, &raw[..indent]);
            styled.push(Tone::Code, "- ");
            inline(&mut styled, &trimmed[2..], Tone::Text);
        } else if let Some(quote) = trimmed.strip_prefix("> ") {
            styled.push(Tone::Rule, "│ ");
            inline(&mut styled, quote, Tone::Muted);
        } else {
            inline(&mut styled, raw, Tone::Text);
        }
        styled
    }
}

const MAX_INLINE_DEPTH: usize = 16;

fn inline(line: &mut Line, text: &str, base: Tone) {
    inline_depth(line, text, base, 0);
}

fn inline_depth(line: &mut Line, text: &str, base: Tone, depth: usize) {
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if bytes.get(i + 1).is_some_and(|b| b.is_ascii_punctuation()) => {
                line.push(base, &text[start..i]);
                line.push(base, &text[i + 1..i + 2]);
                i += 2;
                start = i;
            }
            b'`' => {
                let n = run_len(bytes, i, b'`');
                if let Some(end) = find_backticks(bytes, i + n, n) {
                    line.push(base, &text[start..i]);
                    line.push(Tone::InlineCode, &text[i + n..end]);
                    i = end + n;
                    start = i;
                } else {
                    i += n;
                }
            }
            b'*' | b'~' => {
                // Long rules are literal text. Do not rescan the rest of a
                // delimiter run for every marker in it.
                let run = run_len(bytes, i, bytes[i]);
                if run > 3
                    || depth >= MAX_INLINE_DEPTH
                    || bytes.get(i + run).is_none_or(u8::is_ascii_whitespace)
                {
                    i += run;
                    continue;
                }
                let (marker, tone) = match (bytes[i], bytes.get(i + 1) == Some(&bytes[i])) {
                    (b'*', true) => ("**", Tone::Bold),
                    (b'*', false) => ("*", Tone::Italic),
                    (b'~', true) => ("~~", Tone::Strike),
                    _ => {
                        i += 1;
                        continue;
                    }
                };
                let from = i + marker.len();
                let end = emphasis_end(bytes, from, bytes[i], marker.len());
                if let Some(end) = end
                    && valid_inner(&text[from..end])
                {
                    line.push(base, &text[start..i]);
                    inline_depth(line, &text[from..end], tone, depth + 1);
                    i = end + marker.len();
                    start = i;
                } else {
                    i += marker.len();
                }
            }
            _ => i += 1,
        }
    }
    line.push(base, &text[start..]);
}

fn valid_inner(text: &str) -> bool {
    !text.is_empty() && text.trim() == text && !text.ends_with('\\')
}

fn skip_escape(bytes: &[u8], i: usize) -> usize {
    if bytes.get(i + 1).is_some_and(|b| b.is_ascii_punctuation()) {
        2
    } else {
        1
    }
}

fn run_len(bytes: &[u8], i: usize, mark: u8) -> usize {
    bytes[i..].iter().take_while(|&&b| b == mark).count()
}

fn find_backticks(bytes: &[u8], mut i: usize, run: usize) -> Option<usize> {
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let n = run_len(bytes, i, b'`');
            if n == run {
                return Some(i);
            }
            i += n;
        } else {
            i += 1;
        }
    }
    None
}

fn skip_code(bytes: &[u8], i: usize) -> usize {
    let run = run_len(bytes, i, b'`');
    find_backticks(bytes, i + run, run).map_or(i + run, |end| end + run)
}

// Skip escaped delimiters and code so `*` inside a code span cannot
// terminate the surrounding emphasis. A triple closer ends the inner span first.
fn emphasis_end(bytes: &[u8], mut i: usize, mark: u8, len: usize) -> Option<usize> {
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += skip_escape(bytes, i),
            b'`' => i = skip_code(bytes, i),
            b if b == mark => {
                let n = run_len(bytes, i, mark);
                if (len == 1 && n % 2 == 1) || (len == 2 && n >= 2) {
                    return Some(i + n - len);
                }
                i += n;
            }
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Palette;
    use unicode_width::UnicodeWidthStr;

    fn inline_line(raw: &str) -> Line {
        let mut line = Line::default();
        inline(&mut line, raw, Tone::Text);
        line
    }

    fn tones(line: &Line) -> Vec<(Tone, String)> {
        let mut start = 0;
        line.runs()
            .iter()
            .map(|&(end, tone)| {
                let part = line.text[start..end].to_string();
                start = end;
                (tone, part)
            })
            .collect()
    }

    fn tone_text(rows: &[Line], tone: Tone) -> String {
        let mut out = String::new();
        for row in rows {
            let mut start = 0;
            for &(end, run_tone) in row.runs() {
                if run_tone == tone {
                    out.push_str(&row.text[start..end]);
                }
                start = end;
            }
        }
        out
    }

    #[test]
    fn markdown_keeps_code_verbatim_and_never_widens_a_row() {
        let mut md = Markdown::default();
        for (raw, expected) in [
            ("## 标题", "标题"),
            ("- **粗体** 和 `a  b`", "- 粗体 和 a  b"),
            ("```rust", "╭─ rust"),
            ("  let x = `a` + **n**;", "  let x = `a` + **n**;"),
            ("```", "╰──"),
            ("__init__ **open", "__init__ **open"),
            ("**************", "**************"),
            ("**`*literal*`**", "*literal*"),
            ("**`a**b`**", "a**b"),
            ("`未完成", "`未完成"),
            ("目录\\**file", "目录**file"),
            ("## **Title**", "Title"),
            ("> *quote* and ~~old~~", "│ quote and old"),
            ("a * b * c", "a * b * c"),
        ] {
            let rows = md.line(raw, raw.width());
            let text: String = rows.iter().map(|row| row.text.as_str()).collect();
            assert_eq!(text, expected);
            for row in &rows {
                assert!(row.width() <= raw.width());
                let mut out = vec![];
                row.write(&mut out, &Palette::default());
                assert_eq!(out, row.text.as_bytes());
            }
        }
    }

    #[test]
    fn inline_nests_code_and_emphasis() {
        let line = inline_line("**`usql`**");
        assert_eq!(line.text, "usql");
        assert!(tones(&line).contains(&(Tone::InlineCode, "usql".into())));

        let line = inline_line("**bold *italic***");
        assert_eq!(line.text, "bold italic");
        let parts = tones(&line);
        assert!(parts.contains(&(Tone::Bold, "bold ".into())));
        assert!(parts.contains(&(Tone::Italic, "italic".into())));

        let line = inline_line("*italic **bold***");
        assert_eq!(line.text, "italic bold");
        let parts = tones(&line);
        assert!(parts.contains(&(Tone::Italic, "italic ".into())));
        assert!(parts.contains(&(Tone::Bold, "bold".into())));

        let line = inline_line("`**literal**` and ~~old~~");
        assert_eq!(line.text, "**literal** and old");
        let parts = tones(&line);
        assert!(parts.contains(&(Tone::InlineCode, "**literal**".into())));
        assert!(parts.contains(&(Tone::Strike, "old".into())));

        let line = inline_line("目录\\**file");
        assert_eq!(line.text, "目录**file");
    }

    #[test]
    fn styled_wrap_keeps_code_bold_and_chinese_across_rows() {
        let raw = "start `abcdefghijklmnopqrst` end **粗体** 中文";
        let rows = Markdown::default().line(raw, 8);
        assert!(rows.len() > 1);
        for row in &rows {
            assert!(row.width() <= 8, "row exceeds width: {:?}", row.text);
            assert!(!row.text.chars().any(char::is_control));
        }
        assert_eq!(tone_text(&rows, Tone::InlineCode), "abcdefghijklmnopqrst");
        assert_eq!(tone_text(&rows, Tone::Bold), "粗体");
        let all: String = rows.iter().map(|row| row.text.as_str()).collect();
        assert!(all.contains("start") && all.contains("end") && all.contains("中文"));
        assert!(!all.contains('`') && !all.contains('*'));
    }

    #[test]
    fn fences_keep_code_verbatim_and_wrap_with_code_tone() {
        let mut md = Markdown::default();
        assert_eq!(md.line("```rust", 80)[0].text, "╭─ rust");
        let rows = md.line("let x = `**not inline**`;", 80);
        assert_eq!(rows[0].text, "│ let x = `**not inline**`;");
        assert_eq!(tone_text(&rows, Tone::Code), "let x = `**not inline**`;");
        let rows = md.line("`abcdefghijklmnop`", 6);
        assert!(rows.len() > 1);
        for row in &rows {
            assert!(row.width() <= 6);
        }
        assert_eq!(tone_text(&rows, Tone::Code), "`abcdefghijklmnop`");
        assert_eq!(md.line("```", 80)[0].text, "╰──");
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
