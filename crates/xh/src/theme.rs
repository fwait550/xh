//! Terminal-local colors. Validate overrides before entering raw mode. Resolve
//! color depth, background and all SGR parameters once per terminal.
use serde::Deserialize;
use std::{collections::BTreeMap, env};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Theme {
    mode: Mode,
    colors: BTreeMap<Slot, Rgb>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Auto,
    Dark,
    Light,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Slot {
    Text,
    Muted,
    Accent,
    SelectedBg,
    SelectedFg,
    SelectedText,
    PromptBg,
    PromptFg,
    InlineCode,
    Code,
    Thinking,
    Footer,
    Border,
    Success,
    Warning,
    Error,
    ToolTitle,
    ToolArgument,
    ToolOutput,
    ToolBg,
    ToolPendingBg,
    ToolErrorBg,
    ScrollHintBg,
    ScrollHintFg,
    Working,
    EffortLow,
    EffortMedium,
    EffortHigh,
    EffortXhigh,
    EffortMax,
    EffortUltra,
    EffortPersistent,
    #[serde(rename = "agent_1")]
    Agent1,
    #[serde(rename = "agent_2")]
    Agent2,
    #[serde(rename = "agent_3")]
    Agent3,
    #[serde(rename = "agent_4")]
    Agent4,
    #[serde(rename = "agent_5")]
    Agent5,
    #[serde(rename = "agent_6")]
    Agent6,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
struct Rgb(u32);

impl TryFrom<String> for Rgb {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        let digits = s
            .strip_prefix('#')
            .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        digits
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .map(Self)
            .ok_or("expected #RRGGBB")
    }
}

impl Rgb {
    fn channels(self) -> [u8; 3] {
        let [_, r, g, b] = self.0.to_be_bytes();
        [r, g, b]
    }
    fn subdued(self, light: bool) -> Self {
        // Move toward the background without changing the level's hue.
        let [r, g, b] = self
            .channels()
            .map(|c| ((u16::from(c) * 4 + if light { 255 } else { 0 }) / 5) as u8);
        Self(u32::from_be_bytes([0, r, g, b]))
    }
    fn index(self) -> u8 {
        // Entries 0..16 depend on the terminal theme. Compare the fixed
        // 6x6x6 color cube and the 24-step gray ramp instead.
        let rgb = self.channels().map(i32::from);
        let channel = |n: i32| [0, 95, 135, 175, 215, 255][n as usize];
        (16..=255u8)
            .min_by_key(|&i| {
                let n = i32::from(i) - 16;
                let candidate = if n < 216 {
                    [channel(n / 36), channel(n / 6 % 6), channel(n % 6)]
                } else {
                    [8 + (n - 216) * 10; 3]
                };
                (0..3).map(|i| (candidate[i] - rgb[i]).pow(2)).sum::<i32>()
            })
            .unwrap()
    }
    fn sgr(self, base: u8, truecolor: bool) -> String {
        if truecolor {
            let [r, g, b] = self.channels();
            format!("{base};2;{r};{g};{b}")
        } else {
            format!("{base};5;{}", self.index())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Tone {
    Text,
    Bold,
    Italic,
    Strike,
    Prompt,
    Selected,
    SelectedText,
    Accent,
    InlineCode,
    Muted,
    Footer,
    Thinking,
    Tool,
    ToolDetail,
    ToolResult,
    ToolCode,
    ToolKeyword,
    ToolType,
    ToolNumber,
    ToolAdded,
    ToolRemoved,
    ToolPending,
    ToolError,
    Rule,
    Success,
    Code,
    Warning,
    Error,
    Jump,
    Working,
    Border(Level),
    Label(Level),
    Agent(u8),
    Pixels([u8; 3], [u8; 3]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Low,
    Medium,
    High,
    Extra,
    Max,
    Ultra,
    Persistent,
}

impl Level {
    pub fn from_name(level: &str) -> Option<Self> {
        Some(match level {
            "low" | "minimal" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::Extra,
            "max" => Self::Max,
            "ultra" => Self::Ultra,
            "persistent" => Self::Persistent,
            _ => return None,
        })
    }
}

#[derive(Default)]
pub(crate) struct Palette(BTreeMap<Tone, String>, u8);
impl Palette {
    pub fn pixels(&self, out: &mut Vec<u8>, fg: [u8; 3], bg: [u8; 3], n: usize) {
        use std::io::Write;
        let [r, g, b] = fg;
        let [x, y, z] = bg;
        let glyph = match self.1 {
            24 => {
                let _ = write!(out, "\x1b[38;2;{r};{g};{b};48;2;{x};{y};{z}m");
                "▀"
            }
            8 => {
                let cube = |c: [u8; 3]| {
                    let [a, b, c] = c.map(|v| match v {
                        0..=47 => 0,
                        48..=114 => 1,
                        115..=154 => 2,
                        155..=194 => 3,
                        195..=234 => 4,
                        _ => 5,
                    });
                    16 + 36 * a + 6 * b + c
                };
                let _ = write!(out, "\x1b[38;5;{};48;5;{}m", cube(fg), cube(bg));
                "▀"
            }
            4 => {
                let index = |[r, g, b]: [u8; 3]| {
                    u8::from(r >= 128) + 2 * u8::from(g >= 128) + 4 * u8::from(b >= 128)
                };
                let _ = write!(out, "\x1b[{};{}m", 30 + index(fg), 40 + index(bg));
                "▀"
            }
            _ => {
                let sum = [r, g, b, x, y, z]
                    .into_iter()
                    .map(usize::from)
                    .sum::<usize>();
                ["░", "▒", "▓", "█"][sum / 384]
            }
        };
        for _ in 0..n {
            out.extend_from_slice(glyph.as_bytes());
        }
        if self.1 != 0 {
            out.extend_from_slice(b"\x1b[0m");
        }
    }
    pub fn style(&self, tone: Tone) -> &str {
        self.0.get(&tone).map_or("", String::as_str)
    }
    pub fn detect(theme: &Theme) -> Self {
        let var = |name| env::var(name).unwrap_or_default();
        Self::choose(
            theme,
            &var("TERM"),
            &var("COLORTERM"),
            &var("COLORFGBG"),
            !var("NO_COLOR").is_empty(),
        )
    }
    pub fn choose(theme: &Theme, term: &str, colorterm: &str, fg_bg: &str, no_color: bool) -> Self {
        let term = term.to_ascii_lowercase();
        if no_color || term == "dumb" {
            return Self::default();
        }
        let colorterm = colorterm.to_ascii_lowercase();
        let truecolor = ["direct", "24bit", "truecolor"]
            .iter()
            .any(|s| term.contains(s) || colorterm.contains(s));
        let basic = !truecolor && !term.contains("256color");
        let light = match theme.mode {
            Mode::Dark => false,
            Mode::Light => true,
            Mode::Auto => matches!(fg_bg.rsplit(';').next(), Some("7" | "15")),
        };
        let get = |key| theme.colors.get(&key).copied();
        let color = |key, dark, bright| get(key).unwrap_or(Rgb(if light { bright } else { dark }));
        let mut styles = BTreeMap::new();
        let mut set = |tone, ansi: &str, attr: &str, fg: Option<Rgb>, bg: Option<Rgb>| {
            let style = if basic {
                ansi.to_string()
            } else {
                let mut parts = vec![];
                if !attr.is_empty() {
                    parts.push(attr.to_owned());
                }
                if let Some(fg) = fg {
                    parts.push(fg.sgr(38, truecolor));
                }
                if let Some(bg) = bg {
                    parts.push(bg.sgr(48, truecolor));
                }
                parts.join(";")
            };
            styles.insert(tone, style);
        };
        use Slot as S;
        use Tone::*;
        let text = get(S::Text);
        let accent = color(S::Accent, 0x97b6e3, 0x285886);
        let selected = Some(color(S::SelectedBg, 0x293949, 0xdce9f7));
        let tool = Some(color(S::ToolBg, 0x0b1622, 0xeef3f8));
        let title = color(S::ToolTitle, 0x9ab8e8, 0x25537e);
        let error = color(S::Error, 0xe28d91, 0x9c2636);
        set(Text, "", "", text, None);
        set(Bold, "1", "1", text, None);
        set(Italic, "3", "3", text, None);
        set(Strike, "9", "9", text, None);
        set(
            Prompt,
            "1",
            "",
            get(S::PromptFg).or(text),
            Some(color(S::PromptBg, 0x475363, 0xe2eaf3)),
        );
        set(Accent, "1;36", "1", Some(accent), None);
        set(
            Selected,
            "1;36",
            "1",
            get(S::SelectedFg).or(Some(accent)),
            selected,
        );
        set(
            SelectedText,
            "1",
            "1",
            Some(color(S::SelectedText, 0xe5edf9, 0x20354a)),
            selected,
        );
        set(
            Jump,
            "1;36",
            "",
            Some(color(S::ScrollHintFg, 0xb9cbe5, 0x1e507e)),
            Some(color(S::ScrollHintBg, 0x2b384f, 0xe0ebf7)),
        );
        set(Tool, "1;36", "1", Some(title), None);
        set(
            ToolDetail,
            "36",
            "",
            Some(color(S::ToolArgument, 0xb4c5e5, 0x34516c)),
            None,
        );
        set(
            ToolResult,
            "",
            "",
            Some(color(S::ToolOutput, 0x8295b3, 0x51677a)),
            tool,
        );
        set(
            ToolCode,
            "",
            "",
            Some(color(S::Code, 0xc5d6ee, 0x345976)),
            tool,
        );
        set(ToolKeyword, "1;36", "1", Some(accent), tool);
        set(
            ToolType,
            "36",
            "",
            Some(color(S::InlineCode, 0x8fcbc9, 0x176561)),
            tool,
        );
        set(
            ToolNumber,
            "33",
            "",
            Some(color(S::Warning, 0xddb485, 0x8b521d)),
            tool,
        );
        set(
            ToolAdded,
            "32",
            "",
            Some(color(S::Success, 0x85d4bb, 0x276454)),
            tool,
        );
        set(ToolRemoved, "31", "", Some(error), tool);
        set(
            ToolPending,
            "36",
            "",
            Some(title),
            Some(color(S::ToolPendingBg, 0x1d293b, 0xe3edfa)),
        );
        set(
            ToolError,
            "31",
            "",
            Some(error),
            Some(color(S::ToolErrorBg, 0x311d27, 0xffebec)),
        );
        set(Error, "31", "", Some(error), None);
        for (tone, key, ansi, attr, dark, bright) in [
            (Muted, S::Muted, "2", "", 0x8593aa, 0x536579),
            (Footer, S::Footer, "2", "", 0x7386a5, 0x5d6f83),
            (Thinking, S::Thinking, "3;2", "3", 0x8999b5, 0x576883),
            (Rule, S::Border, "2", "", 0x576985, 0x8998a9),
            (InlineCode, S::InlineCode, "36", "", 0x8fcbc9, 0x176561),
            (Code, S::Code, "36", "", 0x9abece, 0x345976),
            (Success, S::Success, "32", "", 0x81bba8, 0x276454),
            (Warning, S::Warning, "33", "", 0xddb485, 0x8b521d),
            (Working, S::Working, "36", "", 0x9ab8e8, 0x285886),
        ] {
            set(tone, ansi, attr, Some(color(key, dark, bright)), None);
        }
        for (level, key, ansi, dark, bright) in [
            (Level::Low, S::EffortLow, "36", 0x70bbb6, 0x216a68),
            (Level::Medium, S::EffortMedium, "34", 0x75abd7, 0x256194),
            (Level::High, S::EffortHigh, "94", 0x93aef1, 0x435baa),
            (Level::Extra, S::EffortXhigh, "35", 0xb0a0e6, 0x7650a0),
            (Level::Max, S::EffortMax, "95", 0xc999dc, 0x883d91),
            (Level::Ultra, S::EffortUltra, "91", 0xe99bbb, 0xa63e68),
            (
                Level::Persistent,
                S::EffortPersistent,
                "93",
                0xe7c397,
                0x8e561b,
            ),
        ] {
            let rgb = color(key, dark, bright);
            set(Border(level), ansi, "", Some(rgb), None);
            set(Label(level), ansi, "", Some(rgb.subdued(light)), None);
        }
        for (index, key, ansi, dark, bright) in [
            (0, S::Agent1, "34", 0x8fb8e8, 0x2f5f96),
            (1, S::Agent2, "32", 0x8fc9a8, 0x2e6e4f),
            (2, S::Agent3, "33", 0xd8b98a, 0x7a5a1f),
            (3, S::Agent4, "35", 0xb5a8e0, 0x5d4a8c),
            (4, S::Agent5, "36", 0x83c9c9, 0x1f6b6b),
            (5, S::Agent6, "31", 0xd9a0ae, 0x8c4355),
        ] {
            let rgb = color(key, dark, bright);
            set(Tone::Agent(index), ansi, "", Some(rgb), None);
        }
        Self(
            styles,
            if truecolor {
                24
            } else if basic {
                4
            } else {
                8
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respect_terminal_capabilities_and_background() {
        let theme = Theme::default();
        let palette = |term, color, bg, off| Palette::choose(&theme, term, color, bg, off);
        for p in [
            palette("dumb", "truecolor", "", false),
            palette("xterm-256color", "24bit", "", true),
        ] {
            assert_eq!(p.style(Tone::Thinking), "");
            assert_eq!(p.style(Tone::Prompt), "");
        }
        assert_eq!(palette("xterm", "", "", false).style(Tone::Accent), "1;36");
        for term in ["tmux-256color", "xterm-256color"] {
            let p = palette(term, "", "15;0", false);
            assert!(p.style(Tone::Prompt).starts_with("48;5;"));
            assert_eq!(p.style(Tone::Text), "");
        }
        let dark = palette("screen", "TrueColor", "15;0", false);
        let light = palette("xterm-direct", "", "0;15", false);
        assert_eq!(dark.style(Tone::Prompt), "48;2;71;83;99");
        assert_ne!(dark.style(Tone::Prompt), light.style(Tone::Prompt));
        assert_eq!(Rgb(0x0087ff).index(), 33);
        assert_eq!(Rgb(0xeeeeee).index(), 255);
    }

    #[test]
    fn user_colors_are_data_and_never_verbatim_terminal_commands() {
        for value in [
            "#123",
            "#abcdef00",
            "abcdef",
            "#+12345",
            "#abⅥc",
            "\x1b[0m",
            "#ff00ef\n",
        ] {
            assert!(Rgb::try_from(value.to_owned()).is_err());
        }
        let theme: Theme = serde_json::from_str(r##"{"colors":{"effort_high":"#3296fA","scroll_hint_bg":"#102030","working":"#aabbcc"}}"##).unwrap();
        let p = Palette::choose(&theme, "xterm", "24bit", "", false);
        assert_eq!(p.style(Tone::Border(Level::High)), "38;2;50;150;250");
        assert_eq!(p.style(Tone::Label(Level::High)), "38;2;40;120;200");
        assert!(p.style(Tone::Jump).ends_with("48;2;16;32;48"));
        assert_eq!(p.style(Tone::Working), "38;2;170;187;204");
    }

    #[test]
    fn agent_colors_are_distinct_soft_and_customizable() {
        let theme = Theme::default();
        let p = Palette::choose(&theme, "xterm", "24bit", "", false);
        let colors: Vec<_> = (0..6).map(|i| p.style(Tone::Agent(i))).collect();
        assert!(
            colors
                .iter()
                .all(|style| style.starts_with("38;2;") && !style.starts_with("1;"))
        );
        let unique: std::collections::BTreeSet<_> = colors.iter().collect();
        assert_eq!(unique.len(), 6);
        let basic = Palette::choose(&theme, "xterm", "", "", false);
        let basic_colors: std::collections::BTreeSet<_> =
            (0..6).map(|i| basic.style(Tone::Agent(i))).collect();
        assert_eq!(basic_colors.len(), 6);
        let custom: Theme = serde_json::from_str(r##"{"colors":{"agent_3":"#123456"}}"##).unwrap();
        let p = Palette::choose(&custom, "xterm", "truecolor", "", false);
        assert_eq!(p.style(Tone::Agent(2)), "38;2;18;52;86");
    }
}
