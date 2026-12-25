//! Layout measures plain text. Only the final write can introduce terminal styling.
use crate::theme::{Palette, Tone};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Line {
    pub text: String,
    /// Display-only left margin, in ASCII spaces.
    pub inset: usize,
    /// A soft wrap continues the previous row with this many omitted spaces.
    pub continuation: Option<u32>,
    /// Optional OSC 8 terminal hyperlink target for the non-inset content.
    pub link: Option<String>,
    // Each run ends on a UTF-8 boundary in text. Colors are part of the diff.
    runs: Vec<(usize, Tone)>,
    // Display-only picture rows overlaid on these pixel cells in Kitty mode.
    pub(super) pictures: Vec<super::pictures::Picture>,
}

fn is_safe_osc8_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= 4096
        && url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
}

impl Line {
    pub fn new(tone: Tone, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            runs: vec![(text.len(), tone)],
            text,
            ..Self::default()
        }
    }

    pub fn with_link(mut self, url: impl Into<String>) -> Self {
        self.link = Some(url.into());
        self
    }

    pub fn push(&mut self, tone: Tone, part: &str) {
        if !part.is_empty() {
            self.text.push_str(part);
            match self.runs.last_mut() {
                Some((end, current)) if *current == tone => *end = self.text.len(),
                _ => self.runs.push((self.text.len(), tone)),
            }
        }
    }

    pub fn runs(&self) -> &[(usize, Tone)] {
        &self.runs
    }

    pub fn append(&mut self, other: &Self) {
        self.append_range(other, 0..other.text.len());
    }

    /// Range boundaries are UTF-8 offsets from the layout pass. No ANSI bytes
    /// are stored in the wrapped text or counted as display columns.
    pub fn append_range(&mut self, other: &Self, range: std::ops::Range<usize>) {
        if !other.pictures.is_empty() && range.start < range.end {
            let dest_col = self.width();
            let src_start = other.text[..range.start].width();
            let src_end = other.text[..range.end].width();
            for pic in &other.pictures {
                let left = pic.x.max(src_start);
                let right = (pic.x + pic.cols).min(src_end);
                if left < right {
                    let mut clipped = pic.clone();
                    clipped.source_x += left - pic.x;
                    clipped.x = dest_col + left - src_start;
                    clipped.cols = right - left;
                    self.pictures.push(clipped);
                }
            }
        }
        let mut start = range.start;
        let first = other.runs.partition_point(|&(end, _)| end <= start);
        for &(end, tone) in &other.runs[first..] {
            let end = end.min(range.end);
            self.push(tone, &other.text[start..end]);
            if end == range.end {
                break;
            }
            start = end;
        }
    }

    pub fn width(&self) -> usize {
        self.text.width()
    }

    pub fn inset(&mut self, columns: usize) {
        if columns == 0 || self.text.is_empty() {
            return;
        }
        self.inset += columns;
        self.text.insert_str(0, &" ".repeat(columns));
        for (end, _) in &mut self.runs {
            *end += columns;
        }
        for picture in &mut self.pictures {
            picture.x += columns;
        }
        self.runs.insert(0, (columns, Tone::Text));
    }
    pub fn fill(&mut self, tone: Tone, width: usize) {
        self.push(tone, &" ".repeat(width.saturating_sub(self.width())));
    }

    pub fn right(&mut self, tone: Tone, text: &str, width: usize) {
        if let Some(pad) = width.checked_sub(self.width() + text.width()) {
            self.push(Tone::Text, &" ".repeat(pad));
            self.push(tone, text);
        }
    }

    // A live timer can gain digits between layout and painting. Keep the
    // duration visible without changing the overflow behaviour of other rows.
    pub fn right_priority(&mut self, tone: Tone, text: &str, width: usize) {
        let text = if text.width() > width {
            text.rsplit_once(' ').map_or(text, |(_, duration)| duration)
        } else {
            text
        };
        let limit = width.saturating_sub(text.width() + 1);
        if self.width() > limit {
            let clipped = super::text::truncate_line(&self.text, limit);
            let mut line = Line::default();
            let prefix = clipped.strip_suffix('…').unwrap_or(&clipped);
            line.append_range(self, 0..prefix.len());
            line.push(Tone::Muted, &clipped[prefix.len()..]);
            *self = line;
        }
        self.right(tone, text, width);
    }

    pub fn write(&self, out: &mut Vec<u8>, palette: &Palette) {
        self.write_impl(out, palette, false);
    }

    /// In Kitty mode the pixel runs are empty cells covered by native graphics.
    pub fn write_kitty(&self, out: &mut Vec<u8>, palette: &Palette) {
        self.write_impl(out, palette, true);
    }

    fn write_impl(&self, out: &mut Vec<u8>, palette: &Palette, kitty: bool) {
        debug_assert!(!self.text.chars().any(char::is_control));
        let osc8_url = self
            .link
            .as_deref()
            .filter(|url| palette.is_styled() && is_safe_osc8_url(url));
        let mut osc8_open = false;
        let mut start = 0;
        for &(end, tone) in &self.runs {
            if !osc8_open
                && start >= self.inset
                && start < end
                && let Some(url) = osc8_url
            {
                out.extend_from_slice(b"\x1b]8;;");
                out.extend_from_slice(url.as_bytes());
                out.extend_from_slice(b"\x1b\\");
                osc8_open = true;
            }
            if let Tone::Pixels(top, bottom) = tone {
                let count = (end - start) / '▀'.len_utf8();
                if kitty {
                    out.resize(out.len() + count, b' ');
                } else {
                    palette.pixels(out, top, bottom, count);
                }
                start = end;
                continue;
            }
            let style = palette.style(tone);
            if !style.is_empty() {
                out.extend_from_slice(b"\x1b[");
                out.extend_from_slice(style.as_bytes());
                out.push(b'm');
            }
            out.extend_from_slice(&self.text.as_bytes()[start..end]);
            if !style.is_empty() {
                out.extend_from_slice(b"\x1b[0m");
            }
            start = end;
        }
        if osc8_open {
            out.extend_from_slice(b"\x1b]8;;\x1b\\");
        }
    }

    /// Selection keeps raw text styling, but image cells stay blank in Kitty mode.
    pub fn selection_bytes(&self, range: std::ops::Range<usize>, kitty: bool) -> Vec<u8> {
        if !kitty || self.pictures.is_empty() {
            return self.text[range].as_bytes().to_vec();
        }
        let mut out = Vec::with_capacity(range.len());
        let mut start = 0;
        for &(end, tone) in &self.runs {
            if end <= range.start {
                start = end;
                continue;
            }
            if start >= range.end {
                break;
            }
            let a = start.max(range.start);
            let b = end.min(range.end);
            if matches!(tone, Tone::Pixels(..)) {
                let cells = (b - a) / '▀'.len_utf8();
                out.resize(out.len() + cells, b' ');
            } else {
                out.extend_from_slice(&self.text.as_bytes()[a..b]);
            }
            start = end;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_is_optional_and_does_not_change_cell_width() {
        let mut line = Line::new(Tone::Accent, "你好");
        line.right(Tone::Muted, "xh", 10);
        assert_eq!(line.width(), 10);
        assert_eq!(line.text, "你好    xh");
        let mut out = Vec::new();
        line.write(&mut out, &Palette::default());
        assert_eq!(out, line.text.as_bytes());
        out.clear();
        line.write(
            &mut out,
            &Palette::choose(&Default::default(), "xterm-256color", "", "", false),
        );
        assert!(out.ends_with(b"\x1b[0m"));
        assert_ne!(line, Line::new(Tone::Muted, line.text.clone()));
    }

    #[test]
    fn right_keeps_suffix_when_chinese_text_is_too_long() {
        let mut line = Line::new(Tone::Text, "很长的中文标题内容");
        line.right_priority(Tone::Error, "failed 0ms", 16);
        assert_eq!(line.width(), 16);
        assert!(line.text.ends_with("failed 0ms"));
        line.right_priority(Tone::Error, "failed 1.2s", 8);
        assert_eq!(line.width(), 8);
        assert!(line.text.ends_with("1.2s"));
    }

    #[test]
    fn osc8_link_wraps_only_non_inset_content_when_styled() {
        let url = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id=abc";
        let mut line = Line::new(Tone::Accent, "https://accounts.google.com/...").with_link(url);
        line.inset(2);

        let mut plain = Vec::new();
        line.write(&mut plain, &Palette::default());
        assert_eq!(plain, line.text.as_bytes());

        let mut styled = Vec::new();
        line.write(
            &mut styled,
            &Palette::choose(&Default::default(), "xterm-256color", "", "", false),
        );
        let rendered = String::from_utf8(styled).unwrap();
        assert!(rendered.starts_with("  \x1b]8;;https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id=abc\x1b\\"));
        assert!(rendered.ends_with("\x1b]8;;\x1b\\"));
    }
}
