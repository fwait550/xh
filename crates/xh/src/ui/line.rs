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
    // Each run ends on a UTF-8 boundary in text. Colors are part of the diff.
    runs: Vec<(usize, Tone)>,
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

    pub fn write(&self, out: &mut Vec<u8>, palette: &Palette) {
        debug_assert!(!self.text.chars().any(char::is_control));
        let mut start = 0;
        for &(end, tone) in &self.runs {
            if let Tone::Pixels(top, bottom) = tone {
                palette.pixels(out, top, bottom, (end - start) / '▀'.len_utf8());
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
}
