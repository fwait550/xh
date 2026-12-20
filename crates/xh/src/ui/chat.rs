//! Session chrome and composer. Short conversations flow down from the title.
use super::{
    Frame, Line, MAX_COMPOSER_LINES, MAX_PROMPT_BYTES, Snapshot, State, Status, Tone, layout_draft,
    sanitize_inline, transcript_lines, truncate_line,
};
use unicode_width::UnicodeWidthStr;

// A session sequence advances on every transcript mutation. Drafts, presence,
// scroll position and viewport height only affect the visible slice.
#[derive(Debug, Default)]
pub(super) struct Transcript {
    session: String,
    seq: u64,
    width: usize,
    pub(super) rows: Vec<Line>,
}

impl Transcript {
    fn layout(&mut self, session: &Snapshot, width: usize) -> &[Line] {
        if self.width != width || self.seq != session.seq || self.session != session.id {
            self.width = width;
            self.seq = session.seq;
            self.session.clone_from(&session.id);
            self.rows = transcript_lines(session, width);
        }
        &self.rows
    }
}

impl State {
    pub(super) fn frame(
        &mut self,
        session: &Snapshot,
        connected: usize,
        notice: &str,
        width: usize,
        height: usize,
    ) -> Frame {
        let (width, height) = (width.max(1), height.max(1));
        let editor = &self.editor;
        let notice = if editor.limit_hit {
            format!(
                "Input clipped at {MAX_PROMPT_BYTES} bytes. Edit before sending or Ctrl+U to clear."
            )
        } else {
            sanitize_inline(notice)
        };
        let show_notice = !notice.is_empty() && height >= 2;
        let show_status = self.show_status && height > 1 + usize::from(show_notice);
        let available = height - usize::from(show_notice) - usize::from(show_status);
        let prefix = if width >= 8 { " › " } else { "" };
        let indent = prefix.width();
        let draft = layout_draft(&editor.text, editor.cursor, width - indent);
        let has_rules = available >= 6;
        let has_footer = available >= 3;
        let mut lines = Vec::with_capacity(height);
        let space = available - usize::from(has_footer) - 2 * usize::from(has_rules);
        let composer_h = draft
            .lines
            .len()
            .clamp(1, MAX_COMPOSER_LINES)
            .min(space.saturating_sub(1).max(1));
        let page = space - composer_h;
        let body = self.transcript.layout(session, width);
        let max_scroll = if page == 0 {
            0
        } else {
            body.len().saturating_sub(page)
        };
        if self.scroll_back > 0 {
            // Keep the top row anchored while other terminals add messages.
            self.scroll_back =
                max_scroll.saturating_sub(self.max_scroll.saturating_sub(self.scroll_back));
        }
        self.max_scroll = max_scroll;
        self.page = page.max(1);
        let start = max_scroll - self.scroll_back;
        lines.extend(body.iter().skip(start).take(page).cloned());
        if session.turns.is_empty() && page >= 4 && width >= 30 {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line("  Join from another terminal with xh resume.", width),
            ));
        }
        if lines.len() < page {
            lines.push(Line::default());
        }
        if show_status {
            let presence = if connected == 0 {
                "Connecting…".to_owned()
            } else {
                format!("{connected} connected")
            };
            let mut line = Line::new(Tone::Accent, truncate_line(&format!("  {presence}"), width));
            let details = format!(
                "  ·  {}  ·  {}",
                sanitize_inline(&session.title),
                sanitize_inline(&session.id)
            );
            line.push(
                Tone::Muted,
                &truncate_line(&details, width.saturating_sub(line.width())),
            );
            lines.push(line);
        }
        let running = session.running().is_some();
        let queued = session
            .turns
            .iter()
            .filter(|t| t.status == Status::Queued)
            .count();
        if show_notice {
            lines.push(Line::new(
                Tone::Warning,
                truncate_line(&format!("  {notice}"), width),
            ));
        }
        if has_rules {
            lines.push(top_rule(
                width,
                session.seq,
                running,
                queued,
                self.scroll_back,
                max_scroll,
            ));
        }
        let window = draft
            .cursor_line
            .saturating_sub(composer_h - 1)
            .min(draft.lines.len() - composer_h);
        let cursor = (
            (indent + draft.cursor_col).min(width - 1) as u16,
            (lines.len() + draft.cursor_line - window) as u16,
        );
        for (i, text) in draft.lines.iter().skip(window).take(composer_h).enumerate() {
            let marker = match i {
                _ if indent == 0 => "",
                0 if window > 0 => " ↑ ",
                0 => prefix,
                _ if i + 1 == composer_h && window + composer_h < draft.lines.len() => " ↓ ",
                _ => "   ",
            };
            let mut line = Line::new(Tone::Accent, marker);
            if editor.text.is_empty() && width >= 22 {
                line.push(
                    Tone::Muted,
                    if running {
                        "Queue a message…"
                    } else {
                        "Type a message…"
                    },
                );
            } else {
                line.push(Tone::Text, text);
            }
            lines.push(line);
        }
        if has_rules {
            lines.push(Line::new(Tone::Rule, "─".repeat(width)));
        }
        if has_footer {
            lines.push(footer(
                width,
                running,
                session.turns.len(),
                self.model.as_deref(),
            ));
        }
        debug_assert!(lines.len() <= height);
        lines.resize_with(height, Line::default);
        Frame {
            lines,
            cursor: Some(cursor),
        }
    }
}

fn top_rule(
    width: usize,
    seq: u64,
    running: bool,
    queued: usize,
    scroll: usize,
    max_scroll: usize,
) -> Line {
    let mut parts = Vec::new();
    if running {
        // Advance with the stream, without an idle animation timer.
        let dots = ["•··", "·•·", "··•", "·•·"];
        parts.push(format!("{} Running", dots[seq as usize % dots.len()]));
    }
    if queued != 0 {
        parts.push(format!("{queued} queued"));
    }
    if scroll != 0 {
        parts.push(format!("↑ {scroll}/{max_scroll}"));
    }
    if parts.is_empty() || width < 10 {
        return Line::new(Tone::Rule, "─".repeat(width));
    }
    let mut line = Line::new(Tone::Rule, "── ");
    line.push(Tone::Violet, &truncate_line(&parts.join(" · "), width - 5));
    line.push(Tone::Text, " ");
    line.push(Tone::Rule, &"─".repeat(width - line.width()));
    line
}

fn footer(width: usize, running: bool, turns: usize, model: Option<&str>) -> Line {
    let label = sanitize_inline(model.unwrap_or("Simulated"));
    let mut line = Line::new(Tone::Muted, truncate_line(&format!("  {label}"), width));
    let hints: &[&str] = if running {
        &[
            "Enter queue   Ctrl+C cancel   Ctrl+D detach",
            "Ctrl+C cancel   Ctrl+D detach",
            "Ctrl+C cancel",
        ]
    } else {
        &["Enter send   Ctrl+D detach", "Enter send"]
    };
    let hint = hints
        .iter()
        .copied()
        .find(|h| h.width() + line.width() + 4 <= width)
        .unwrap_or("");
    let count = format!("  ·  {turns} turn{}", if turns == 1 { "" } else { "s" });
    if turns > 0 && line.width() + count.width() + hint.width() + 5 <= width {
        line.push(Tone::Muted, &count);
    }
    if !hint.is_empty() {
        line.right(Tone::Muted, hint, width - 1);
    }
    line
}
