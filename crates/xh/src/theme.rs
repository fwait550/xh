//! Terminal-local colors. Validate overrides before entering raw mode. Resolve
//! color depth, background and all SGR parameters once per terminal.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, env};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Theme {
    mode: Mode,
    dark_theme: Preset,
    light_theme: Preset,
    accent: Option<Accent>,
    colors: BTreeMap<Slot, Rgb>,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            dark_theme: Preset::CatppuccinMocha,
            light_theme: Preset::CatppuccinLatte,
            accent: None,
            colors: BTreeMap::new(),
        }
    }
}

impl<'de> Deserialize<'de> for Theme {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let input = ThemeInput::deserialize(deserializer)?;
        Ok(Self::resolve(None, None, None, None, Some(input)))
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ThemeTable {
    pub mode: Option<Mode>,
    pub dark_theme: Option<Preset>,
    #[serde(alias = "light_name")]
    pub light_theme: Option<Preset>,
    pub accent: Option<Accent>,
    pub colors: BTreeMap<Slot, Rgb>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ThemeInput {
    Preset(Preset),
    Table(ThemeTable),
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    #[default]
    Auto,
    Dark,
    Light,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub(crate) enum Preset {
    Catppuccin,
    CatppuccinMocha,
    CatppuccinMacchiato,
    CatppuccinFrappe,
    CatppuccinLatte,
    Classic,
}

impl TryFrom<String> for Preset {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        match s.to_ascii_lowercase().as_str() {
            "catppuccin" => Ok(Self::Catppuccin),
            "catppuccin-mocha" => Ok(Self::CatppuccinMocha),
            "catppuccin-macchiato" => Ok(Self::CatppuccinMacchiato),
            "catppuccin-frappe" => Ok(Self::CatppuccinFrappe),
            "catppuccin-latte" => Ok(Self::CatppuccinLatte),
            "classic" => Ok(Self::Classic),
            _ => Err("unknown theme preset"),
        }
    }
}

impl Preset {
    fn for_dark(self) -> Self {
        match self {
            Self::Catppuccin => Self::CatppuccinMocha,
            other => other,
        }
    }

    fn for_light(self) -> Self {
        match self {
            Self::Catppuccin => Self::CatppuccinLatte,
            other => other,
        }
    }

    fn is_light(self, fallback_light: bool) -> bool {
        match self {
            Self::CatppuccinLatte => true,
            Self::CatppuccinMocha | Self::CatppuccinMacchiato | Self::CatppuccinFrappe => false,
            Self::Catppuccin | Self::Classic => fallback_light,
        }
    }

    fn web_name(self, light: bool) -> &'static str {
        match self {
            Self::CatppuccinMocha => "catppuccin-mocha",
            Self::CatppuccinMacchiato => "catppuccin-macchiato",
            Self::CatppuccinFrappe => "catppuccin-frappe",
            Self::CatppuccinLatte => "catppuccin-latte",
            Self::Catppuccin => {
                if light {
                    "catppuccin-latte"
                } else {
                    "catppuccin-mocha"
                }
            }
            Self::Classic => {
                if light {
                    "classic-light"
                } else {
                    "classic-dark"
                }
            }
        }
    }

    fn catppuccin(self) -> Option<Catppuccin> {
        Some(match self {
            Self::CatppuccinMocha => CATPPUCCIN_MOCHA,
            Self::CatppuccinMacchiato => CATPPUCCIN_MACCHIATO,
            Self::CatppuccinFrappe => CATPPUCCIN_FRAPPE,
            Self::CatppuccinLatte => CATPPUCCIN_LATTE,
            Self::Catppuccin | Self::Classic => return None,
        })
    }

    fn accent(self, light: bool, accent: Option<Accent>) -> Rgb {
        if let Some(c) = self.catppuccin() {
            return match accent {
                Some(Accent::Custom(rgb)) => rgb,
                Some(Accent::Named(name)) => c.accent(name),
                None => c.accent(AccentName::Blue),
            };
        }
        match accent {
            Some(Accent::Custom(rgb)) => rgb,
            Some(Accent::Named(name)) => {
                if light {
                    CATPPUCCIN_LATTE.accent(name)
                } else {
                    CATPPUCCIN_MOCHA.accent(name)
                }
            }
            None => Rgb(if light { 0x285886 } else { 0x97b6e3 }),
        }
    }

    fn web_accent(self, light: bool, accent: Option<Accent>) -> Rgb {
        if self == Self::Classic && accent.is_none() {
            return Rgb(if light { 0x0f766e } else { 0x2dd4bf });
        }
        self.accent(light, accent)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AccentName {
    Rosewater,
    Flamingo,
    Pink,
    Mauve,
    Red,
    Maroon,
    Peach,
    Yellow,
    Green,
    Teal,
    Sky,
    Sapphire,
    #[default]
    Blue,
    Lavender,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub(crate) enum Accent {
    Named(AccentName),
    Custom(Rgb),
}

impl TryFrom<String> for Accent {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if s.starts_with('#') {
            return Rgb::try_from(s).map(Self::Custom);
        }
        let name = match s.to_ascii_lowercase().as_str() {
            "rosewater" => AccentName::Rosewater,
            "flamingo" => AccentName::Flamingo,
            "pink" => AccentName::Pink,
            "mauve" => AccentName::Mauve,
            "red" => AccentName::Red,
            "maroon" => AccentName::Maroon,
            "peach" => AccentName::Peach,
            "yellow" => AccentName::Yellow,
            "green" => AccentName::Green,
            "teal" => AccentName::Teal,
            "sky" => AccentName::Sky,
            "sapphire" => AccentName::Sapphire,
            "blue" => AccentName::Blue,
            "lavender" => AccentName::Lavender,
            _ => return Err("expected accent name or #RRGGBB"),
        };
        Ok(Self::Named(name))
    }
}

#[derive(Clone, Copy)]
struct Catppuccin {
    mantle: u32,
    prompt_bg: u32,
    highlight_bg: u32,
    border: u32,
    muted: u32,
    footer: u32,
    subtext0: u32,
    subtext1: u32,
    text: u32,
    rosewater: u32,
    flamingo: u32,
    pink: u32,
    mauve: u32,
    red: u32,
    maroon: u32,
    peach: u32,
    yellow: u32,
    green: u32,
    teal: u32,
    sky: u32,
    sapphire: u32,
    blue: u32,
    lavender: u32,
    tool_error_bg: u32,
}

impl Catppuccin {
    fn slot(self, slot: Slot, accent: Rgb) -> Rgb {
        use Slot as S;
        match slot {
            S::Accent | S::Working | S::ToolTitle | S::SelectedFg | S::ScrollHintFg => accent,
            S::PromptBg => Rgb(self.prompt_bg),
            S::SelectedBg | S::ScrollHintBg | S::ToolPendingBg => Rgb(self.highlight_bg),
            S::SelectedText | S::Text | S::PromptFg => Rgb(self.text),
            S::ToolArgument => Rgb(self.subtext1),
            S::ToolOutput => Rgb(self.subtext0),
            S::ToolBg => Rgb(self.mantle),
            S::ToolErrorBg => Rgb(self.tool_error_bg),
            S::Muted => Rgb(self.muted),
            S::Footer | S::Thinking => Rgb(self.footer),
            S::Border => Rgb(self.border),
            S::InlineCode => Rgb(self.sapphire),
            S::Code => Rgb(self.lavender),
            S::Success => Rgb(self.green),
            S::Warning => Rgb(self.yellow),
            S::Error => Rgb(self.red),
            S::EffortLow => Rgb(self.teal),
            S::EffortMedium => Rgb(self.sapphire),
            S::EffortHigh => Rgb(self.blue),
            S::EffortXhigh => Rgb(self.lavender),
            S::EffortMax => Rgb(self.mauve),
            S::EffortUltra => Rgb(self.pink),
            S::EffortPersistent => Rgb(self.peach),
            S::Agent1 => Rgb(self.blue),
            S::Agent2 => Rgb(self.mauve),
            S::Agent3 => Rgb(self.teal),
            S::Agent4 => Rgb(self.yellow),
            S::Agent5 => Rgb(self.green),
            S::Agent6 => Rgb(self.red),
        }
    }

    fn accent(self, name: AccentName) -> Rgb {
        Rgb(match name {
            AccentName::Rosewater => self.rosewater,
            AccentName::Flamingo => self.flamingo,
            AccentName::Pink => self.pink,
            AccentName::Mauve => self.mauve,
            AccentName::Red => self.red,
            AccentName::Maroon => self.maroon,
            AccentName::Peach => self.peach,
            AccentName::Yellow => self.yellow,
            AccentName::Green => self.green,
            AccentName::Teal => self.teal,
            AccentName::Sky => self.sky,
            AccentName::Sapphire => self.sapphire,
            AccentName::Blue => self.blue,
            AccentName::Lavender => self.lavender,
        })
    }
}

const CATPPUCCIN_MOCHA: Catppuccin = Catppuccin {
    mantle: 0x181825,
    prompt_bg: 0x313244,
    highlight_bg: 0x313244,
    border: 0x45475a,
    muted: 0x7f849c,
    footer: 0x9399b2,
    subtext0: 0xa6adc8,
    subtext1: 0xbac2de,
    text: 0xcdd6f4,
    rosewater: 0xf5e0dc,
    flamingo: 0xf2cdcd,
    pink: 0xf5c2e7,
    mauve: 0xcba6f7,
    red: 0xf38ba8,
    maroon: 0xeba0ac,
    peach: 0xfab387,
    yellow: 0xf9e2af,
    green: 0xa6e3a1,
    teal: 0x94e2d5,
    sky: 0x89dceb,
    sapphire: 0x74c7ec,
    blue: 0x89b4fa,
    lavender: 0xb4befe,
    tool_error_bg: 0x3b222c,
};

const CATPPUCCIN_MACCHIATO: Catppuccin = Catppuccin {
    mantle: 0x1e2030,
    prompt_bg: 0x363a4f,
    highlight_bg: 0x363a4f,
    border: 0x494d64,
    muted: 0x8087a2,
    footer: 0x939ab7,
    subtext0: 0xa5adcb,
    subtext1: 0xb8c0e0,
    text: 0xcad3f5,
    rosewater: 0xf4dbd6,
    flamingo: 0xf0c6c6,
    pink: 0xf5bde6,
    mauve: 0xc6a0f6,
    red: 0xed8796,
    maroon: 0xee99a0,
    peach: 0xf5a97f,
    yellow: 0xeed49f,
    green: 0xa6da95,
    teal: 0x8bd5ca,
    sky: 0x91d7e3,
    sapphire: 0x7dc4e4,
    blue: 0x8aadf4,
    lavender: 0xb7bdf8,
    tool_error_bg: 0x3d2633,
};

const CATPPUCCIN_FRAPPE: Catppuccin = Catppuccin {
    mantle: 0x292c3c,
    prompt_bg: 0x414559,
    highlight_bg: 0x414559,
    border: 0x51576d,
    muted: 0x838ba7,
    footer: 0x949cbb,
    subtext0: 0xa5adce,
    subtext1: 0xb5bfe2,
    text: 0xc6d0f5,
    rosewater: 0xf2d5cf,
    flamingo: 0xeebebe,
    pink: 0xf4b8e4,
    mauve: 0xca9ee6,
    red: 0xe78284,
    maroon: 0xea999c,
    peach: 0xef9f76,
    yellow: 0xe5c890,
    green: 0xa6d189,
    teal: 0x81c8be,
    sky: 0x99d1db,
    sapphire: 0x85c1dc,
    blue: 0x8caaee,
    lavender: 0xbabbf1,
    tool_error_bg: 0x472e38,
};

const CATPPUCCIN_LATTE: Catppuccin = Catppuccin {
    mantle: 0xe6e9ef,
    prompt_bg: 0xe6e9ef,
    highlight_bg: 0xdce0e8,
    border: 0x9ca0b0,
    muted: 0x6c6f85,
    footer: 0x5c5f77,
    subtext0: 0x6c6f85,
    subtext1: 0x5c5f77,
    text: 0x4c4f69,
    rosewater: 0xdc8a78,
    flamingo: 0xdd7878,
    pink: 0xea76cb,
    mauve: 0x8839ef,
    red: 0xd20f39,
    maroon: 0xe64553,
    peach: 0xfe640b,
    yellow: 0xdf8e1d,
    green: 0x40a02b,
    teal: 0x179299,
    sky: 0x04a5e5,
    sapphire: 0x209fb5,
    blue: 0x1e66f5,
    lavender: 0x7287fd,
    tool_error_bg: 0xf5dde3,
};

#[derive(Serialize)]
pub(crate) struct WebTheme {
    pub mode: &'static str,
    pub dark_theme: &'static str,
    pub light_theme: &'static str,
    pub dark_accent: String,
    pub light_accent: String,
}

impl Theme {
    pub(crate) fn resolve(
        theme_mode: Option<Mode>,
        dark_theme: Option<Preset>,
        light_theme: Option<Preset>,
        theme_accent: Option<Accent>,
        theme: Option<ThemeInput>,
    ) -> Self {
        let (shorthand, table) = match theme {
            Some(ThemeInput::Preset(preset)) => (Some(preset), ThemeTable::default()),
            Some(ThemeInput::Table(table)) => (None, table),
            None => (None, ThemeTable::default()),
        };
        Self {
            mode: theme_mode.or(table.mode).unwrap_or(Mode::Auto),
            dark_theme: dark_theme
                .or(table.dark_theme)
                .or(shorthand)
                .unwrap_or(Preset::CatppuccinMocha),
            light_theme: light_theme
                .or(table.light_theme)
                .or(shorthand)
                .unwrap_or(Preset::CatppuccinLatte),
            accent: theme_accent.or(table.accent),
            colors: table.colors,
        }
    }

    pub(crate) fn web_theme(&self) -> WebTheme {
        let dark = self.dark_theme.for_dark();
        let light = self.light_theme.for_light();
        let dark_accent = self
            .colors
            .get(&Slot::Accent)
            .copied()
            .unwrap_or_else(|| dark.web_accent(false, self.accent));
        let light_accent = self
            .colors
            .get(&Slot::Accent)
            .copied()
            .unwrap_or_else(|| light.web_accent(true, self.accent));
        WebTheme {
            mode: self.mode.as_str(),
            dark_theme: dark.web_name(false),
            light_theme: light.web_name(true),
            dark_accent: dark_accent.hex(),
            light_accent: light_accent.hex(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Slot {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Rgb(u32);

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DetectedTerminal {
    pub light: Option<bool>,
    pub bg: Option<Rgb>,
}

#[cfg(any(unix, test))]
pub(crate) fn parse_terminal_probe(bytes: &[u8]) -> (DetectedTerminal, bool) {
    let mut osc_rgb = None;
    let mut osc_light = None;
    let mut scheme_light = None;
    let mut fence_complete = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        let rest = &bytes[i..];
        if let Some((rgb, light, len)) = parse_osc11(rest) {
            osc_rgb = Some(rgb);
            osc_light = Some(light);
            i += len;
            continue;
        }
        if rest.starts_with(b"\x1b[?997;1n") {
            scheme_light = Some(false);
            i += b"\x1b[?997;1n".len();
            continue;
        }
        if rest.starts_with(b"\x1b[?997;2n") {
            scheme_light = Some(true);
            i += b"\x1b[?997;2n".len();
            continue;
        }
        if let Some(len) = parse_da1(rest) {
            fence_complete = true;
            i += len;
            continue;
        }
        i += 1;
    }
    (
        DetectedTerminal {
            light: scheme_light.or(osc_light),
            bg: osc_rgb,
        },
        fence_complete,
    )
}

pub(crate) fn parse_osc11_packet(bytes: &[u8]) -> Option<Rgb> {
    parse_osc11(bytes).and_then(|(rgb, _, len)| (len == bytes.len()).then_some(rgb))
}

fn parse_osc11(bytes: &[u8]) -> Option<(Rgb, bool, usize)> {
    const PREFIX: &[u8] = b"\x1b]11;rgb:";
    let rest = bytes.strip_prefix(PREFIX)?;
    let body_len = rest
        .iter()
        .position(|&b| !(b.is_ascii_hexdigit() || b == b'/'))?;
    let after = &rest[body_len..];
    let term_len = if after.starts_with(b"\x1b\\") {
        2
    } else if after.starts_with(b"\x07") {
        1
    } else {
        return None;
    };
    let mut parts = rest[..body_len].split(|&b| b == b'/');
    let r = parse_osc_channel(parts.next()?)?;
    let g = parse_osc_channel(parts.next()?)?;
    let b = parse_osc_channel(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let luminance = (r * 299 + g * 587 + b * 114) / 1000;
    let rgb = Rgb::from_channels((r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8);
    Some((rgb, luminance > 32768, PREFIX.len() + body_len + term_len))
}

fn parse_osc_channel(part: &[u8]) -> Option<u32> {
    if part.is_empty() || part.len() > 4 || !part.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let text = std::str::from_utf8(part).ok()?;
    let val = u32::from_str_radix(text, 16).ok()?;
    let max = (1u32 << (part.len() * 4)) - 1;
    Some((val * 0xffff) / max)
}

#[cfg(any(unix, test))]
fn parse_da1(bytes: &[u8]) -> Option<usize> {
    const PREFIX: &[u8] = b"\x1b[?";
    let rest = bytes.strip_prefix(PREFIX)?;
    let mut idx = 0;
    let mut run = 0;
    while idx < rest.len() {
        match rest[idx] {
            b'0'..=b'9' => {
                run += 1;
                idx += 1;
            }
            b';' if run > 0 => {
                run = 0;
                idx += 1;
            }
            b'c' if run > 0 => return Some(PREFIX.len() + idx + 1),
            _ => return None,
        }
    }
    None
}

impl Rgb {
    pub(crate) const fn from_channels(r: u8, g: u8, b: u8) -> Self {
        Self(u32::from_be_bytes([0, r, g, b]))
    }
    pub(crate) fn is_light(self) -> bool {
        let [r, g, b] = self.channels();
        (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000 > 128
    }
    pub(crate) fn tint(self, target: u8, percent: u16) -> Self {
        let percent = percent.min(100);
        let [r, g, b] = self.channels().map(|c| {
            ((u16::from(c) * (100 - percent) + u16::from(target) * percent + 50) / 100) as u8
        });
        Self::from_channels(r, g, b)
    }
    fn hex(self) -> String {
        format!("#{:06x}", self.0)
    }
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

#[derive(Default, PartialEq, Eq)]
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
    pub fn is_styled(&self) -> bool {
        !self.0.is_empty()
    }
    pub(crate) fn should_probe() -> bool {
        env::var("NO_COLOR").unwrap_or_default().is_empty()
            && !env::var("TERM")
                .unwrap_or_default()
                .eq_ignore_ascii_case("dumb")
    }
    pub(crate) fn detect_with(theme: &Theme, detected: DetectedTerminal) -> Self {
        let var = |name| env::var(name).unwrap_or_default();
        Self::choose_with(
            theme,
            &var("TERM"),
            &var("COLORTERM"),
            &var("COLORFGBG"),
            &var("TERM_PROGRAM"),
            !var("NO_COLOR").is_empty(),
            detected,
        )
    }
    #[cfg(test)]
    pub fn choose(theme: &Theme, term: &str, colorterm: &str, fg_bg: &str, no_color: bool) -> Self {
        Self::choose_with(
            theme,
            term,
            colorterm,
            fg_bg,
            "",
            no_color,
            DetectedTerminal::default(),
        )
    }
    pub(crate) fn choose_with(
        theme: &Theme,
        term: &str,
        colorterm: &str,
        fg_bg: &str,
        term_program: &str,
        no_color: bool,
        detected: DetectedTerminal,
    ) -> Self {
        let term = term.to_ascii_lowercase();
        if no_color || term == "dumb" {
            return Self::default();
        }
        let colorterm = colorterm.to_ascii_lowercase();
        let program = term_program.trim().to_ascii_lowercase();
        let truecolor = ["direct", "24bit", "truecolor"]
            .iter()
            .any(|s| term.contains(s) || colorterm.contains(s))
            || (term != "xterm"
                && (matches!(program.as_str(), "xt" | "kitty" | "ghostty" | "wezterm")
                    || (detected.bg.is_some() && program != "apple_terminal")));
        let basic = !truecolor && !term.contains("256color");
        let light = match theme.mode {
            Mode::Dark => false,
            Mode::Light => true,
            Mode::Auto => detected
                .light
                .unwrap_or_else(|| matches!(fg_bg.rsplit(';').next(), Some("7" | "15"))),
        };
        let preset = if light {
            theme.light_theme.for_light()
        } else {
            theme.dark_theme.for_dark()
        };
        let is_light = preset.is_light(light);
        let catppuccin = preset.catppuccin();
        let preset_accent = preset.accent(light, theme.accent);
        let custom_accent = theme.accent.map(|_| preset_accent);
        let get = |key| theme.colors.get(&key).copied();
        let color = |key, dark, bright| {
            get(key).unwrap_or_else(|| {
                if let Some(c) = catppuccin {
                    c.slot(key, preset_accent)
                } else {
                    Rgb(if light { bright } else { dark })
                }
            })
        };
        let accented = |key, dark, bright| {
            get(key).unwrap_or_else(|| {
                if let Some(c) = catppuccin {
                    c.slot(key, preset_accent)
                } else {
                    custom_accent.unwrap_or(Rgb(if light { bright } else { dark }))
                }
            })
        };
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
        let accent = accented(S::Accent, 0x97b6e3, 0x285886);
        let selected = Some(color(S::SelectedBg, 0x293949, 0xdce9f7));
        let tool = Some(color(S::ToolBg, 0x0b1622, 0xeef3f8));
        let title = accented(S::ToolTitle, 0x9ab8e8, 0x25537e);
        let error = color(S::Error, 0xe28d91, 0x9c2636);
        set(Text, "", "", text, None);
        set(Bold, "1", "1", text, None);
        set(Italic, "3", "3", text, None);
        set(Strike, "9", "9", text, None);
        let prompt_bg = get(S::PromptBg).unwrap_or_else(|| {
            if is_light && let Some(bg) = detected.bg.filter(|bg| bg.is_light() == is_light) {
                bg.tint(0x00, 5)
            } else {
                color(S::PromptBg, 0x475363, 0xe2eaf3)
            }
        });
        let prompt_fg = get(S::PromptFg).or(text).unwrap_or_else(|| {
            let bg_light = prompt_bg.is_light();
            if bg_light == is_light {
                color(S::PromptFg, 0xe5edf9, 0x20354a)
            } else if bg_light {
                Rgb(if catppuccin.is_some() {
                    CATPPUCCIN_LATTE.text
                } else {
                    0x20354a
                })
            } else {
                Rgb(if catppuccin.is_some() {
                    CATPPUCCIN_MOCHA.text
                } else {
                    0xe5edf9
                })
            }
        });
        set(Prompt, "1", "", Some(prompt_fg), Some(prompt_bg));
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
            Some(accented(S::ScrollHintFg, 0xb9cbe5, 0x1e507e)),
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
        ] {
            set(tone, ansi, attr, Some(color(key, dark, bright)), None);
        }
        set(
            Working,
            "36",
            "",
            Some(accented(S::Working, 0x9ab8e8, 0x285886)),
            None,
        );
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
            set(Label(level), ansi, "", Some(rgb.subdued(is_light)), None);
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
            assert!(p.style(Tone::Prompt).starts_with("38;5;"));
            assert!(p.style(Tone::Prompt).contains(";48;5;"));
            assert_eq!(p.style(Tone::Text), "");
        }
        let dark = palette("screen", "TrueColor", "15;0", false);
        let light = palette("xterm-direct", "", "0;15", false);
        assert_eq!(dark.style(Tone::Prompt), "38;2;205;214;244;48;2;49;50;68");
        assert_eq!(light.style(Tone::Prompt), "38;2;76;79;105;48;2;230;233;239");
        assert_eq!(dark.style(Tone::Accent), "1;38;2;137;180;250");
        assert_eq!(light.style(Tone::Accent), "1;38;2;30;102;245");
        assert_eq!(dark.style(Tone::Text), "");
        assert_eq!(light.style(Tone::Text), "");
        assert_ne!(dark.style(Tone::Prompt), light.style(Tone::Prompt));
        assert_eq!(Rgb(0x0087ff).index(), 33);
        assert_eq!(Rgb(0xeeeeee).index(), 255);
    }

    #[test]
    fn supports_catppuccin_presets_classic_and_accents() {
        for (preset, prompt, accent) in [
            (
                "catppuccin-mocha",
                "38;2;205;214;244;48;2;49;50;68",
                "1;38;2;137;180;250",
            ),
            (
                "catppuccin-macchiato",
                "38;2;202;211;245;48;2;54;58;79",
                "1;38;2;138;173;244",
            ),
            (
                "catppuccin-frappe",
                "38;2;198;208;245;48;2;65;69;89",
                "1;38;2;140;170;238",
            ),
            (
                "catppuccin-latte",
                "38;2;76;79;105;48;2;230;233;239",
                "1;38;2;30;102;245",
            ),
            (
                "classic",
                "38;2;229;237;249;48;2;71;83;99",
                "1;38;2;151;182;227",
            ),
        ] {
            let theme: Theme = serde_json::from_str(&format!(r#""{preset}""#)).unwrap();
            let p = Palette::choose(&theme, "xterm", "truecolor", "15;0", false);
            assert_eq!(p.style(Tone::Prompt), prompt, "{preset}");
            assert_eq!(p.style(Tone::Accent), accent, "{preset}");
        }

        let generic: Theme = serde_json::from_str(r#""Catppuccin""#).unwrap();
        let dark = Palette::choose(&generic, "xterm", "truecolor", "15;0", false);
        let light = Palette::choose(&generic, "xterm", "truecolor", "0;15", false);
        assert_eq!(dark.style(Tone::Prompt), "38;2;205;214;244;48;2;49;50;68");
        assert_eq!(light.style(Tone::Prompt), "38;2;76;79;105;48;2;230;233;239");

        let resolved = Theme::resolve(
            Some(Mode::Dark),
            Some(Preset::CatppuccinMacchiato),
            Some(Preset::CatppuccinLatte),
            Some(Accent::Named(AccentName::Mauve)),
            Some(
                serde_json::from_str::<ThemeInput>(
                    r##"{"mode":"light","dark_theme":"classic","colors":{"working":"#aabbcc"}}"##,
                )
                .unwrap(),
            ),
        );
        let p = Palette::choose(&resolved, "xterm", "truecolor", "0;15", false);
        assert_eq!(p.style(Tone::Prompt), "38;2;202;211;245;48;2;54;58;79");
        assert_eq!(p.style(Tone::Accent), "1;38;2;198;160;246");
        assert_eq!(p.style(Tone::Tool), "1;38;2;198;160;246");
        assert_eq!(p.style(Tone::Working), "38;2;170;187;204");
        let web = resolved.web_theme();
        assert_eq!(web.mode, "dark");
        assert_eq!(web.dark_theme, "catppuccin-macchiato");
        assert_eq!(web.light_theme, "catppuccin-latte");
        assert_eq!(web.dark_accent, "#c6a0f6");
        assert_eq!(web.light_accent, "#8839ef");

        let classic = Theme::resolve(
            None,
            Some(Preset::Classic),
            Some(Preset::Classic),
            None,
            None,
        );
        let classic_web = classic.web_theme();
        assert_eq!(classic_web.dark_theme, "classic-dark");
        assert_eq!(classic_web.light_theme, "classic-light");
        assert_eq!(classic_web.dark_accent, "#2dd4bf");
        assert_eq!(classic_web.light_accent, "#0f766e");

        let custom_accent = Theme::resolve(
            Some(Mode::Light),
            None,
            None,
            Some(Accent::Custom(Rgb(0x112233))),
            None,
        );
        let p = Palette::choose(&custom_accent, "xterm", "truecolor", "15;0", false);
        assert_eq!(p.style(Tone::Accent), "1;38;2;17;34;51");
        assert_eq!(p.style(Tone::Working), "38;2;17;34;51");
        assert!(p.style(Tone::Jump).starts_with("38;2;17;34;51;"));

        assert!(Preset::try_from("unknown".to_owned()).is_err());
        assert!(Accent::try_from("not-an-accent".to_owned()).is_err());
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

    #[test]
    fn parses_terminal_probe_replies_and_da1_fence() {
        let (detected, done) =
            parse_terminal_probe(b"\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b[?997;2n\x1b[?62;22c");
        assert!(done);
        assert_eq!(detected.light, Some(true));
        assert_eq!(detected.bg, Some(Rgb::from_channels(0xef, 0xf1, 0xf5)));

        // 1, 2, 3, and 4 hex digit channels with BEL and ST terminators.
        let (d1, done1) = parse_terminal_probe(b"\x1b]11;rgb:f/f/f\x07\x1b[?6c");
        assert!(done1);
        assert_eq!(d1.light, Some(true));
        assert_eq!(d1.bg, Some(Rgb::from_channels(0xff, 0xff, 0xff)));

        let (d2, done2) = parse_terminal_probe(b"\x1b]11;rgb:1e/1e/2e\x07\x1b[?1;2c");
        assert!(done2);
        assert_eq!(d2.light, Some(false));
        assert_eq!(d2.bg, Some(Rgb::from_channels(0x1e, 0x1e, 0x2e)));

        let (d3, done3) = parse_terminal_probe(b"\x1b]11;rgb:eff/f1f/f5f\x1b\\");
        assert!(!done3);
        assert_eq!(d3.light, Some(true));
        assert_eq!(d3.bg, Some(Rgb::from_channels(0xef, 0xf1, 0xf5)));

        // DEC 997 takes precedence over OSC 11 luminance.
        let (override_dark, done_dark) =
            parse_terminal_probe(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?997;1n\x1b[?62;22c");
        assert!(done_dark);
        assert_eq!(override_dark.light, Some(false));
        assert_eq!(override_dark.bg, Some(Rgb::from_channels(0xff, 0xff, 0xff)));

        let (override_light, done_light) =
            parse_terminal_probe(b"\x1b]11;rgb:0000/0000/0000\x07\x1b[?997;2n\x1b[?62;22c");
        assert!(done_light);
        assert_eq!(override_light.light, Some(true));
        assert_eq!(
            override_light.bg,
            Some(Rgb::from_channels(0x00, 0x00, 0x00))
        );

        // Partial and malformed sequences do not complete the fence or fabricate colors.
        for partial in [
            &b"\x1b]11;rgb:efef/f1f1/f5f5"[..],
            b"\x1b[?62;22",
            b"\x1b[?c",
            b"\x1b[?62;c",
            b"\x1b[?;62c",
            b"\x1b[?62;;22c",
            b"\x1b[?62;22n",
            b"\x1b]11;rgb:12345/00/00\x07",
            b"\x1b]11;rgb:zz/00/00\x07",
            b"\x1b]11;rgb:ff/ff\x07",
            b"\x1b]11;rgb:ff/ff/ff/ff\x07",
        ] {
            let (detected, done) = parse_terminal_probe(partial);
            assert!(!done, "{partial:?}");
            assert_eq!(detected, DetectedTerminal::default(), "{partial:?}");
        }

        let latte_bg = Rgb::from_channels(0xef, 0xf1, 0xf5);
        assert!(latte_bg.is_light());
        assert!(!Rgb::from_channels(0x1e, 0x1e, 0x2e).is_light());
        assert_eq!(latte_bg.tint(0x00, 5), Rgb::from_channels(0xe3, 0xe5, 0xe9));
        assert_eq!(
            Rgb::from_channels(0xff, 0xff, 0xff).tint(0x00, 5),
            Rgb::from_channels(0xf2, 0xf2, 0xf2)
        );
    }

    #[test]
    fn choose_with_detected_light_terminal_switches_to_latte_truecolor_and_tinted_prompt() {
        let theme = Theme::default();
        let detected = DetectedTerminal {
            light: Some(true),
            bg: Some(Rgb::from_channels(0xef, 0xf1, 0xf5)),
        };
        let p = Palette::choose_with(&theme, "xterm-256color", "", "", "xt", false, detected);
        assert_eq!(p.style(Tone::Prompt), "38;2;76;79;105;48;2;227;229;233");
        assert_eq!(p.style(Tone::Accent), "1;38;2;30;102;245");
        assert_eq!(p.style(Tone::Thinking), "3;38;2;92;95;119");
        assert_eq!(p.style(Tone::Footer), "38;2;92;95;119");
        assert_eq!(p.style(Tone::Muted), "38;2;108;111;133");
        assert_eq!(p.style(Tone::Rule), "38;2;156;160;176");

        // Apple_Terminal and plain TERM=xterm do not infer 24-bit truecolor from OSC 11.
        let apple = Palette::choose_with(
            &theme,
            "xterm-256color",
            "",
            "",
            "Apple_Terminal",
            false,
            detected,
        );
        assert!(apple.style(Tone::Prompt).starts_with("38;5;"));
        assert!(apple.style(Tone::Prompt).contains(";48;5;"));
        let xterm = Palette::choose_with(&theme, "xterm", "", "", "", false, detected);
        assert_eq!(xterm.style(Tone::Prompt), "1");

        // Forced dark mode always emits explicit prompt foreground even without overrides.
        let forced_dark = Theme::resolve(Some(Mode::Dark), None, None, None, None);
        let dark_true = Palette::choose_with(
            &forced_dark,
            "xterm-256color",
            "",
            "",
            "xt",
            false,
            detected,
        );
        assert_eq!(
            dark_true.style(Tone::Prompt),
            "38;2;205;214;244;48;2;49;50;68"
        );
        let dark_256 = Palette::choose(&forced_dark, "xterm-256color", "", "", false);
        assert!(dark_256.style(Tone::Prompt).starts_with("38;5;"));
        assert!(dark_256.style(Tone::Prompt).contains(";48;5;"));
    }
}
