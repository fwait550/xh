//! Interactive TUI `/usage [provider-id]` quota overlay.
use super::{Line, Tone, plain_ctrl_c, plain_key, sanitize_inline, truncate_line};
use crate::auth::usage::{format_bar, format_percent, format_reset_relative, now_ms};
use crossterm::event::{Event, KeyCode, KeyEventKind, MouseEventKind};
use xh_protocol::usage::{ProviderUsage, UsageReport};

pub(super) const MAX_MODAL_HEIGHT: usize = 18;

const HINTS_LOADED: &str = "↑↓ scroll   r refresh   Esc close";
const HINTS_LOADING: &str = "Fetching remote quota…   Esc close";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Close,
    Redraw,
    Refresh(Option<String>),
}

#[derive(Debug)]
pub(crate) struct UsageModal {
    filter: Option<String>,
    loading: bool,
    report: Option<UsageReport>,
    error: Option<String>,
    scroll: usize,
    last_max_scroll: usize,
    last_page: usize,
}

impl UsageModal {
    pub(crate) fn loading(filter: Option<String>) -> Self {
        Self {
            filter,
            loading: true,
            report: None,
            error: None,
            scroll: 0,
            last_max_scroll: 0,
            last_page: 1,
        }
    }

    pub(crate) fn set_loading(&mut self, filter: Option<String>) {
        self.filter = filter;
        self.loading = true;
        self.error = None;
    }

    pub(crate) fn apply_report(&mut self, report: UsageReport) {
        self.loading = false;
        self.error = None;
        self.report = Some(report);
        self.scroll = 0;
    }

    pub(crate) fn apply_error(&mut self, error: String) {
        self.loading = false;
        self.error = Some(error);
    }

    pub(crate) fn preferred_height(&self) -> usize {
        if self.loading && self.report.is_none() {
            return 6;
        }
        let body_rows = self.body_lines(100).len();
        (body_rows + 4).clamp(6, MAX_MODAL_HEIGHT)
    }

    pub(super) fn handle(&mut self, event: Event) -> Option<Outcome> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if plain_ctrl_c(key) {
                    return Some(Outcome::Close);
                }
                if !plain_key(key) {
                    return None;
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => Some(Outcome::Close),
                    KeyCode::Char('r') | KeyCode::Char('R') => {
                        if !self.loading {
                            self.loading = true;
                            self.error = None;
                            Some(Outcome::Refresh(self.filter.clone()))
                        } else {
                            Some(Outcome::Redraw)
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.scroll = (self.scroll + 1).min(self.last_max_scroll);
                        Some(Outcome::Redraw)
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.scroll = self.scroll.saturating_sub(1);
                        Some(Outcome::Redraw)
                    }
                    KeyCode::PageDown => {
                        let step = self.last_page.max(1);
                        self.scroll = (self.scroll + step).min(self.last_max_scroll);
                        Some(Outcome::Redraw)
                    }
                    KeyCode::PageUp => {
                        let step = self.last_page.max(1);
                        self.scroll = self.scroll.saturating_sub(step);
                        Some(Outcome::Redraw)
                    }
                    KeyCode::Home => {
                        self.scroll = 0;
                        Some(Outcome::Redraw)
                    }
                    KeyCode::End => {
                        self.scroll = self.last_max_scroll;
                        Some(Outcome::Redraw)
                    }
                    _ => None,
                }
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollDown => {
                    self.scroll = (self.scroll + 2).min(self.last_max_scroll);
                    Some(Outcome::Redraw)
                }
                MouseEventKind::ScrollUp => {
                    self.scroll = self.scroll.saturating_sub(2);
                    Some(Outcome::Redraw)
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn page(&mut self, width: usize, height: usize) -> Vec<Line> {
        if width == 0 || height == 0 {
            return vec![];
        }
        let mut out = Vec::with_capacity(height);
        let title = match &self.filter {
            Some(provider) => format!("Usage · {}", sanitize_inline(provider)),
            None => "Usage · Connected Accounts".into(),
        };
        let mut header = Line::new(Tone::Bold, truncate_line(&title, width));
        if self.loading && self.report.is_some() {
            let tag = " · refreshing…";
            if header.width() + tag.len() <= width {
                header.push(Tone::Muted, tag);
            }
        }
        out.push(header);
        if height == 1 {
            return out;
        }
        out.push(Line::default());
        if height == 2 {
            return out;
        }
        let body_budget = height.saturating_sub(3);
        let body = self.body_lines(width);
        self.last_page = body_budget.max(1);
        self.last_max_scroll = body.len().saturating_sub(body_budget);
        self.scroll = self.scroll.min(self.last_max_scroll);
        for line in body.into_iter().skip(self.scroll).take(body_budget) {
            out.push(line);
        }
        while out.len() + 1 < height {
            out.push(Line::default());
        }
        let hint = if self.loading {
            HINTS_LOADING
        } else {
            HINTS_LOADED
        };
        out.push(Line::new(Tone::Muted, truncate_line(hint, width)));
        out
    }

    fn body_lines(&self, width: usize) -> Vec<Line> {
        let mut lines = Vec::new();
        if let Some(err) = &self.error {
            lines.push(Line::new(
                Tone::Error,
                truncate_line(&format!("! {}", sanitize_inline(err)), width),
            ));
            return lines;
        }
        if self.loading && self.report.is_none() {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line("Loading remote quota from signed-in accounts…", width),
            ));
            return lines;
        }
        let Some(report) = &self.report else {
            return lines;
        };
        if report.providers.is_empty() {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line(
                    "No signed-in accounts with remote quota reporting. Use /login account to sign in.",
                    width,
                ),
            ));
            return lines;
        }
        let now = now_ms();
        for (idx, provider) in report.providers.iter().enumerate() {
            if idx > 0 {
                lines.push(Line::default());
            }
            render_provider(provider, width, now, &mut lines);
        }
        lines
    }
}

fn render_provider(provider: &ProviderUsage, width: usize, now: i64, lines: &mut Vec<Line>) {
    let mut title = Line::new(
        Tone::Accent,
        truncate_line(&format!("[{}]", sanitize_inline(&provider.provider)), width),
    );
    let mut rest = format!(" {}", sanitize_inline(&provider.provider_name));
    if let Some(plan) = &provider.plan {
        rest.push_str(&format!(" · {}", sanitize_inline(plan)));
    }
    if let Some(account) = &provider.account {
        rest.push_str(&format!(" · {}", sanitize_inline(account)));
    }
    if width > title.width() {
        title.push(Tone::Bold, &truncate_line(&rest, width - title.width()));
    }
    lines.push(title);

    if provider.status != "ok" {
        let msg = provider.error.as_deref().unwrap_or(&provider.status);
        let tone = if provider.status == "error" {
            Tone::Error
        } else {
            Tone::Warning
        };
        lines.push(Line::new(
            tone,
            truncate_line(&format!("  ! {}", sanitize_inline(msg)), width),
        ));
        return;
    }

    if let Some(credits) = &provider.credits {
        lines.push(Line::new(
            Tone::Text,
            truncate_line(&format!("  Credits: {}", sanitize_inline(credits)), width),
        ));
    }
    if provider.windows.is_empty() && provider.credits.is_none() {
        lines.push(Line::new(
            Tone::Muted,
            truncate_line("  No active quota windows reported.", width),
        ));
    }

    for window in &provider.windows {
        let mut row = Line::new(
            Tone::Text,
            truncate_line(&format!("  {:<18} ", sanitize_inline(&window.label)), width),
        );
        if let Some(used) = window.used_percent {
            let rem = window
                .remaining_percent
                .unwrap_or_else(|| (100.0 - used).clamp(0.0, 100.0));
            let bar_tone = if window.limit_reached || used >= 95.0 {
                Tone::Error
            } else if used >= 80.0 {
                Tone::Warning
            } else {
                Tone::Accent
            };
            let bar = format_bar(used, 10);
            if width > row.width() {
                row.push(bar_tone, &truncate_line(&bar, width - row.width()));
            }
            let stats = format!(
                " {} used ({} left)",
                format_percent(used),
                format_percent(rem)
            );
            if width > row.width() {
                row.push(Tone::Text, &truncate_line(&stats, width - row.width()));
            }
        }
        let mut tail = String::new();
        if let Some(detail) = &window.detail {
            tail.push_str(&format!(" · {}", sanitize_inline(detail)));
        }
        if let Some(reset) = window.resets_at_ms {
            tail.push_str(&format!(" · {}", format_reset_relative(reset, now)));
        }
        if window.limit_reached {
            tail.push_str(" · limit reached");
        }
        if !tail.is_empty() && width > row.width() {
            row.push(
                if window.limit_reached {
                    Tone::Error
                } else {
                    Tone::Muted
                },
                &truncate_line(&tail, width - row.width()),
            );
        }
        lines.push(row);
    }

    if !provider.breakdown.is_empty() {
        let parts: Vec<String> = provider
            .breakdown
            .iter()
            .map(|b| {
                format!(
                    "{} {}",
                    sanitize_inline(&b.label),
                    sanitize_inline(&b.value)
                )
            })
            .collect();
        lines.push(Line::new(
            Tone::Muted,
            truncate_line(&format!("  Models: {}", parts.join(" · ")), width),
        ));
    }
}
