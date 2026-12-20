//! Layout measures plain text. Only the final write can introduce terminal styling.
use std::env;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Text,
    Bold,
    Italic,
    Strike,
    Prompt,
    Selected,
    SelectedText,
    Accent,
    Violet,
    Muted,
    Footer,
    Thinking,
    Tool,
    ToolDetail,
    ToolResult,
    ToolPending,
    ToolError,
    Rule,
    Low,
    Medium,
    High,
    Extra,
    Max,
    Ultra,
    Persistent,
    Success,
    Code,
    Warning,
}

impl Tone {
    pub fn level(level: Option<&str>) -> Self {
        match level {
            Some("low" | "minimal") => Self::Low,
            Some("medium") => Self::Medium,
            Some("high") => Self::High,
            Some("xhigh") => Self::Extra,
            Some("max") => Self::Max,
            Some("ultra") => Self::Ultra,
            Some("persistent") => Self::Persistent,
            _ => Self::Rule,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Palette {
    Plain,
    Basic,
    Dark,
    Light,
}

impl Palette {
    pub fn detect() -> Self {
        let var = |name| env::var(name).unwrap_or_default();
        Self::choose(
            &var("TERM"),
            &var("COLORTERM"),
            &var("COLORFGBG"),
            !var("NO_COLOR").is_empty(),
        )
    }

    fn choose(term: &str, color: &str, fg_bg: &str, no_color: bool) -> Self {
        if no_color || term == "dumb" {
            return Self::Plain;
        }
        if !term.contains("256color")
            && !term.contains("direct")
            && !matches!(color, "truecolor" | "24bit")
        {
            return Self::Basic;
        }
        match fg_bg.rsplit(';').next() {
            Some("7" | "15") => Self::Light,
            _ => Self::Dark,
        }
    }

    fn style(self, tone: Tone) -> &'static str {
        use Tone::*;
        let (basic, dark, light) = match tone {
            Text => return "",
            Bold => ("1", "1", "1"),
            Italic => ("3", "3", "3"),
            Strike => ("9", "9", "9"),
            Prompt => ("1", "48;5;239", "48;5;254"),
            Selected => ("1;36", "1;38;5;80;48;5;236", "1;38;5;30;48;5;254"),
            SelectedText => ("1", "1;38;5;255;48;5;236", "1;38;5;235;48;5;254"),
            Accent => ("1;36", "1;38;5;80", "1;38;5;30"),
            Violet => ("1;35", "1;38;5;141", "1;38;5;97"),
            Muted => ("2", "38;5;246", "38;5;242"),
            Footer => ("2", "38;5;103", "38;5;60"),
            Thinking => ("3;2", "3;38;5;103", "3;38;5;60"),
            Tool => ("1;32", "1;38;5;115;48;5;234", "1;38;5;29;48;5;255"),
            ToolDetail => ("36", "38;5;109;48;5;234", "38;5;24;48;5;255"),
            ToolResult => ("", "38;5;249;48;5;234", "38;5;239;48;5;255"),
            ToolPending => ("36", "38;5;111;48;5;235", "38;5;24;48;5;254"),
            ToolError => ("31", "38;5;174;48;5;52", "38;5;124;48;5;224"),
            Rule => ("2", "38;5;240", "38;5;249"),
            Low => ("36", "38;5;73", "38;5;30"),
            Medium => ("34", "38;5;75", "38;5;25"),
            High => ("94", "38;5;111", "38;5;62"),
            Extra => ("35", "38;5;141", "38;5;97"),
            Max => ("95", "38;5;177", "38;5;127"),
            Ultra => ("91", "38;5;211", "38;5;161"),
            Persistent => ("93", "38;5;223", "38;5;166"),
            Success => ("32", "38;5;114", "38;5;28"),
            Code => ("36", "38;5;116", "38;5;24"),
            Warning => ("33", "38;5;215", "38;5;130"),
        };
        match self {
            Self::Plain => "",
            Self::Basic => basic,
            Self::Dark => dark,
            Self::Light => light,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Line {
    pub text: String,
    // Each run ends on a UTF-8 boundary in text. Colors are part of the diff.
    runs: Vec<(usize, Tone)>,
}

impl Line {
    pub fn new(tone: Tone, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            runs: vec![(text.len(), tone)],
            text,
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

    pub fn write(&self, out: &mut Vec<u8>, palette: Palette) {
        debug_assert!(!self.text.chars().any(char::is_control));
        let mut start = 0;
        for &(end, tone) in &self.runs {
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
        line.write(&mut out, Palette::Plain);
        assert_eq!(out, line.text.as_bytes());
        out.clear();
        line.write(&mut out, Palette::Dark);
        assert!(out.ends_with(b"\x1b[0m"));
        assert_ne!(line, Line::new(Tone::Muted, line.text.clone()));
    }

    #[test]
    fn respect_terminal_capabilities_and_background() {
        assert_eq!(
            Palette::choose("dumb", "truecolor", "", false),
            Palette::Plain
        );
        assert_eq!(
            Palette::choose("xterm-256color", "", "", true),
            Palette::Plain
        );
        assert_eq!(Palette::choose("xterm", "", "", false), Palette::Basic);
        assert_eq!(
            Palette::choose("screen", "truecolor", "0;15", false),
            Palette::Light
        );
        assert_eq!(
            Palette::choose("tmux-256color", "", "15;0", false),
            Palette::Dark
        );
    }
}
