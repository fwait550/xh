//! Chat viewport, transient session details and local composer.
use super::{
    Frame, Line, MAX_COMPOSER_LINES, MAX_PROMPT_BYTES, Snapshot, State, Status, Tone, layout_draft,
    sanitize_inline, truncate_line,
};
use unicode_width::UnicodeWidthStr;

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
            sanitize_inline(if self.menu.hint.is_empty() {
                notice
            } else {
                &self.menu.hint
            })
        };
        let show_notice = !notice.is_empty() && height >= 2;
        let show_status = self.show_status && height > 1 + usize::from(show_notice);
        let available = height - usize::from(show_notice) - usize::from(show_status);
        let prefix = if width >= 8 { " › " } else { "" };
        let indent = prefix.width();
        let draft = layout_draft(&editor.text, editor.cursor, width - indent);
        let has_rules = available >= 6;
        let has_footer = available >= 3;
        let space = available - usize::from(has_footer) - 2 * usize::from(has_rules);
        let composer_h = draft
            .lines
            .len()
            .clamp(1, MAX_COMPOSER_LINES)
            .min(space.saturating_sub(1).max(1));
        let menu = self.menu_lines(width, (space - composer_h).saturating_sub(1));
        let page = space - composer_h - menu.len();
        let border = Tone::level(self.effort.as_deref());
        let body_height = self.transcript.layout(session, width);
        let max_scroll = if page == 0 {
            0
        } else {
            body_height.saturating_sub(page)
        };
        if self.scroll_back > 0 {
            // Keep the top row anchored while other terminals add messages.
            self.scroll_back =
                max_scroll.saturating_sub(self.max_scroll.saturating_sub(self.scroll_back));
        }
        self.max_scroll = max_scroll;
        self.page = page.max(1);
        let start = max_scroll - self.scroll_back;
        let mut lines = self.transcript.visible(start, page);
        if session.turns.is_empty() && page >= 5 && width >= 44 {
            let mut intro = Line::new(Tone::Accent, "  /");
            intro.push(Tone::Muted, " commands    ");
            intro.push(Tone::Code, "Ctrl+P");
            intro.push(Tone::Muted, " model");
            if width >= 62 {
                intro.push(Tone::Code, "    Shift+Tab");
                intro.push(Tone::Muted, " thinking level");
            }
            lines.push(intro);
            if width >= 54 {
                lines.push(Line::new(
                    Tone::Muted,
                    "  Join from another terminal with xh resume.",
                ));
            }
        }
        lines.resize_with(page, Line::default);
        if show_status {
            let presence = if connected == 0 {
                "Connecting…".to_owned()
            } else {
                format!("{connected} connected")
            };
            let mut line = Line::new(Tone::Accent, truncate_line(&format!("  {presence}"), width));
            let scope = self
                .workspace
                .as_ref()
                .map(|ws| {
                    format!(
                        "  ·  {}  ·  {}",
                        ws.mode.label(),
                        sanitize_inline(&ws.root.to_string_lossy())
                    )
                })
                .unwrap_or_default();
            let details = format!(
                "{scope}  ·  {}  ·  {}",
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
                border,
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
            lines.push(Line::new(border, "─".repeat(width)));
        }
        let has_menu = !menu.is_empty();
        lines.extend(menu);
        if has_footer {
            lines.push(self.footer(width, running, has_menu));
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
    border: Tone,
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
        return Line::new(border, "─".repeat(width));
    }
    let mut line = Line::new(border, "── ");
    line.push(Tone::Violet, &truncate_line(&parts.join(" · "), width - 5));
    line.push(Tone::Text, " ");
    line.push(border, &"─".repeat(width - line.width()));
    line
}

impl State {
    fn footer(&self, width: usize, running: bool, menu: bool) -> Line {
        let label = sanitize_inline(self.model.as_deref().unwrap_or("Simulated"));
        let effort = self.effort.as_deref().unwrap_or_default();
        let level_width = if effort.is_empty() {
            0
        } else {
            effort.width() + 3
        };
        let name_width = if width > level_width + 9 {
            width - level_width
        } else {
            width
        };
        let mut line = Line::new(
            Tone::Muted,
            truncate_line(&format!("  {label}"), name_width),
        );
        if level_width != 0 && line.width() + level_width <= width {
            line.push(Tone::Muted, " · ");
            line.push(Tone::level(self.effort.as_deref()), effort);
        }
        if !menu && let Some(ws) = &self.workspace {
            let name = ws
                .root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let place = format!(" · {}", sanitize_inline(name));
            if line.width() + place.width() + 20 <= width {
                line.push(Tone::Muted, &place);
            }
        }
        let room = width.saturating_sub(line.width() + 4);
        if !running && !menu {
            let mut hints = Line::new(Tone::Muted, "/ commands");
            let tools = "   Ctrl+O tools";
            let thinking = "   Ctrl+T thinking";
            if hints.width() + thinking.width() + tools.width() <= room {
                hints.push(
                    if self.transcript.thinking {
                        Tone::Violet
                    } else {
                        Tone::Muted
                    },
                    thinking,
                );
            }
            if hints.width() + tools.width() <= room {
                hints.push(
                    if self.transcript.expanded {
                        Tone::Accent
                    } else {
                        Tone::Muted
                    },
                    tools,
                );
            }
            if hints.width() <= room {
                line.fill(Tone::Text, width - 1 - hints.width());
                line.append(&hints);
            }
        } else {
            let hints = if menu {
                [
                    "↑↓ move   Tab complete   Enter select   Esc close",
                    "↑↓ move   Tab complete   Esc close",
                    "Tab complete",
                ]
            } else {
                [
                    "Enter queue   Ctrl+C cancel   Ctrl+D detach",
                    "Enter queue   Ctrl+C cancel",
                    "Ctrl+C cancel",
                ]
            };
            if let Some(hint) = hints.into_iter().find(|h| h.width() <= room) {
                line.right(Tone::Muted, hint, width - 1);
            }
        }
        line
    }
}
