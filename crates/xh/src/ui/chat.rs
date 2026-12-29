//! Chat viewport, transient session details and local composer.
use super::agents;
use super::{
    ACTIVITY_DOT, Frame, Line, MAX_COMPOSER_LINES, MAX_PROMPT_BYTES, Snapshot, State, Status, Tone,
    layout_draft, sanitize_inline, truncate_line,
};
use crate::protocol::ToolMode;
use crate::theme::Level;
use unicode_width::UnicodeWidthStr;

pub(super) const JUMP_HINT: &str = " ↓ Jump to latest message · Ctrl+End ";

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
        if let Some(frame) = self.pictures.frame(width, height) {
            return frame;
        }
        let padding = self.horizontal_padding(width);
        let width = width - 2 * padding;
        let empty = Snapshot {
            id: String::new(),
            title: String::new(),
            seq: 0,
            choice: None,
            turns: vec![],
        };
        self.just_created &= session.turns.is_empty();
        self.jump_hit = None;
        self.queue.refresh(session);
        let main_session = session;
        self.record_stats(main_session);
        let session = if self.focus.is_some() {
            self.child.as_ref().unwrap_or(&empty)
        } else {
            session
        };
        // Cache decoded pixels with this draft. Layout changes only resample them.
        for image in self.images.iter().skip(self.editor.thumbnails.len()) {
            self.editor.thumbnails.push(
                image
                    .decode()
                    .ok()
                    .and_then(|(_, raw)| crate::raster::Raster::decode(&raw)),
            );
        }
        let editor = &self.editor;
        let notice = if self.exit_until.is_some() {
            "Press Ctrl+C again to exit".to_owned()
        } else if editor.limit_hit {
            format!(
                "Input clipped at {} KiB · Enter to send or Ctrl+U to clear",
                MAX_PROMPT_BYTES / 1024
            )
        } else {
            let hint = if !self.menu.hint.is_empty() {
                self.menu.hint.as_str()
            } else if !self.approval_hint.is_empty() {
                self.approval_hint.as_str()
            } else {
                notice
            };
            sanitize_inline(hint)
        };
        let notice = if !notice.is_empty() {
            Some(Line::new(Tone::Warning, truncate_line(&notice, width)))
        } else {
            super::compaction::feedback(width, &self.compaction)
        }
        .filter(|_| height >= 2);
        let show_notice = notice.is_some();
        let show_status = self.show_status && height > 1 + usize::from(show_notice);
        let available = height - usize::from(show_notice) - usize::from(show_status);
        let draft = layout_draft(&editor.text, editor.cursor, width);
        let has_rules = available >= 6;
        let has_footer = available >= 3;
        let directory = self
            .workspace
            .as_ref()
            .map(|ws| ws.root.as_path())
            .or(self.directory.as_deref())
            .filter(|_| available >= 10);
        let steering = session
            .turns
            .iter()
            .filter(|t| t.status == Status::Queued && t.steering)
            .count();
        let queued = session
            .turns
            .iter()
            .filter(|t| t.status == Status::Queued && !t.steering)
            .count();
        let space = available
            - usize::from(has_footer)
            - 2 * usize::from(has_rules)
            - usize::from(directory.is_some());
        let composer_h = draft
            .lines
            .len()
            .clamp(1, MAX_COMPOSER_LINES)
            .min(space.saturating_sub(1).max(1));
        let max_menu = (space - composer_h).saturating_sub(1);
        let mut auth_cursor = None;
        let menu = if let Some(auth) = &mut self.auth {
            let height = max_menu.min(auth.preferred_height());
            let (lines, cur) = auth.page(width, height);
            auth_cursor = cur;
            lines
        } else if let Some(usage) = &mut self.usage {
            let height = max_menu.min(usage.preferred_height());
            usage.page(width, height)
        } else if let Some(tree) = &mut self.tree {
            let height = max_menu
                .min(agents::MAX_MENU_HEIGHT)
                .min(tree.row_count() + 4);
            tree.page(width, height)
        } else if self.queue.is_open() {
            self.queue.lines(width, max_menu)
        } else if self.switcher.is_open() {
            let main_turn = agents::main_turn(main_session);
            let main = agents::Main {
                task: main_turn.and_then(agents::turn_task),
                running: main_session.running().is_some(),
                started_at_ms: self.main_started_at_ms,
                queued: main_session
                    .turns
                    .iter()
                    .filter(|turn| turn.status == Status::Queued && !turn.steering)
                    .count(),
                status: main_turn.map(|turn| turn.status),
                elapsed_ms: main_turn
                    .filter(|turn| turn.status != Status::Running)
                    .and_then(|turn| turn.stats.as_ref())
                    .map(|stats| stats.elapsed_ms),
                model: Some(self.model.as_deref().unwrap_or(crate::provider::NO_MODEL)),
                effort: self.effort.as_deref(),
                provider: self.provider.as_deref(),
            };
            let height = max_menu
                .min(agents::MAX_MENU_HEIGHT)
                .min(self.roster.len() + 4);
            self.switcher
                .page(&self.roster, main, width, height, agents::now_ms())
        } else {
            self.menu_lines(width, max_menu)
        };
        let room = space - composer_h - menu.len();
        let thumbnails = self.pictures.layout(height).strip(
            &editor.thumbnails,
            width,
            room.saturating_sub(2).min(available / 3 + 1),
        );
        let body = room - thumbnails.len();
        let border = self
            .display_effort()
            .and_then(Level::from_name)
            .map_or(Tone::Rule, Tone::Border);
        let transcript = if self.focus.is_some() {
            &mut self.child_view
        } else {
            &mut self.transcript
        };
        transcript.set_picture_layout(self.pictures.layout(body));
        let body_height = transcript.layout(session, width);
        let prepended = std::mem::take(&mut transcript.prepended);
        // A compact window borrows one transcript row for the jump control.
        // PageUp must use this smaller step even on the first jump from the end.
        let gap = usize::from(body >= 6 && !session.turns.is_empty());
        let page = body - gap;
        let step = if gap == 0 && body >= 2 {
            body - 1
        } else {
            page
        };
        let max_scroll = if page == 0 {
            0
        } else {
            body_height.saturating_sub(page)
        };
        if self.scroll_back > 0 {
            // Keep the top row anchored while other terminals add messages.
            self.scroll_back =
                max_scroll.saturating_sub(self.max_scroll.saturating_sub(self.scroll_back));
            // Older pages insert above the current view without moving it.
            self.scroll_back = self.scroll_back.saturating_sub(prepended);
        }
        // Keep the start of a clicked section visible when following the tail
        // would land the reader in the middle of its newly expanded contents.
        if let Some(first) = transcript.clicked_start.take() {
            self.scroll_back = self.scroll_back.max(max_scroll.saturating_sub(first));
        }
        self.max_scroll = max_scroll;
        self.page = step.max(1);
        let page = if self.scroll_back > 0 { step } else { page };
        let start = max_scroll - self.scroll_back;
        let mut lines = transcript.page(start, page, padding);
        let viewport = transcript.selection_view(max_scroll, prepended);
        if self.just_created && self.focus.is_none() && page >= 3 {
            lines.resize_with((page - 2).max(2), Line::default);
            lines.push(Line::new(
                Tone::Accent,
                truncate_line("✓ New session started", width),
            ));
        } else if self.focus.is_none() && session.turns.is_empty() && page >= 5 && width >= 44 {
            let mut intro = Line::new(Tone::Accent, "/");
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
                    "Share with /status and xh attach ID",
                ));
            }
        }
        lines.resize_with(body, Line::default);
        if page < body
            && self.scroll_back > 0
            && !self.switcher.is_open()
            && self.tree.is_none()
            && self.auth.is_none()
            && self.usage.is_none()
        {
            let label = [
                JUMP_HINT,
                " ↓ Jump to latest · Ctrl+End ",
                " ↓ Latest · Ctrl+End ",
                " ↓ Latest ",
                "↓",
            ]
            .into_iter()
            .find(|label| label.width() <= width)
            .unwrap_or("↓");
            let offset = (width - label.width()) / 2;
            let mut line = Line::new(Tone::Jump, label);
            line.inset(offset);
            let start = padding + offset;
            self.jump_hit = Some((body - 1, start..start + label.width()));
            lines[body - 1] = line;
        }
        if show_status {
            let presence = if connected == 0 {
                "Connecting…".to_owned()
            } else {
                format!("{connected} connected")
            };
            let mut line = Line::new(Tone::Accent, truncate_line(&presence, width));
            let mode = self.workspace.as_ref().map_or(ToolMode::Off, |ws| ws.mode);
            let profile = self
                .focus
                .as_ref()
                .and_then(|name| self.roster.iter().find(|agent| &agent.name == name))
                .map(|agent| agent.profile.as_str())
                .filter(|profile| {
                    !profile.is_empty() && *profile != crate::tools::DEFAULT_AGENT_PROFILE
                });
            let provider = self
                .provider
                .as_deref()
                .filter(|provider| !provider.is_empty())
                .map(sanitize_inline);
            let scope = if let Some(profile) = profile {
                let prefix = provider
                    .as_deref()
                    .map(|provider| format!("  ·  {provider}"))
                    .unwrap_or_default();
                format!(
                    "{prefix}  ·  session {} · {}",
                    mode.label(),
                    sanitize_inline(profile)
                )
            } else {
                let mut parts = Vec::new();
                if let Some(provider) = provider {
                    parts.push(provider);
                }
                if self.workspace.is_some() || self.model.is_some() {
                    parts.push(mode.label().to_owned());
                }
                if parts.is_empty() {
                    String::new()
                } else {
                    format!("  ·  {}", parts.join("  ·  "))
                }
            };
            // Only the main session ID can be used with xh attach.
            let id = sanitize_inline(&main_session.id);
            let title = sanitize_inline(&main_session.title);
            let remaining = width.saturating_sub(line.width());
            let mut details = scope.clone();
            if directory.is_none()
                && let Some(ws) = &self.workspace
            {
                details.push_str("  ·  ");
                details.push_str(&sanitize_inline(&ws.root.to_string_lossy()));
            }
            details.push_str(&format!("  ·  {title}  ·  {id}"));
            if details.width() > remaining && remaining >= id.width() + 3 {
                if remaining >= scope.width() + id.width() + 3 {
                    line.push(Tone::Muted, &scope);
                } else if profile.is_some() {
                    let short = format!(" · session {}", mode.label());
                    if remaining >= short.width() + id.width() + 3 {
                        line.push(Tone::Muted, &short);
                    }
                }
                line.push(Tone::Muted, " · ");
                line.push(Tone::Muted, &id);
            } else {
                line.push(Tone::Muted, &truncate_line(&details, remaining));
            }
            lines.push(line);
        }
        if let Some(notice) = notice {
            lines.push(notice);
        }
        lines.extend(thumbnails);
        let mut dot = None;
        if has_rules {
            let retry_label = session.running().and_then(|_| {
                self.retry.as_ref().map(|r| {
                    let delay = crate::provider::retry::format_delay(r.delay_ms);
                    let base = format!("Retrying {}/{} in {}", r.attempt, r.max_attempts, delay);
                    if r.reason.is_empty() {
                        base
                    } else {
                        format!("{base} · {}", r.reason)
                    }
                })
            });
            let activity = retry_label.as_deref().or_else(|| {
                session.running().map(|turn| {
                    if self.focus.is_none() && self.parent_waiting {
                        "Waiting"
                    } else {
                        transcript.activity_label(turn)
                    }
                })
            });
            let (rule, column) =
                top_rule(width, border, activity, steering, queued, &self.compaction);
            dot = column.map(|x| ((padding + x) as u16, lines.len() as u16));
            lines.push(rule);
        }
        let cursor_line = draft.cursor_line;
        let window = cursor_line
            .saturating_sub(composer_h - 1)
            .min(draft.lines.len() - composer_h);
        let cursor = (
            (padding + draft.cursor_col.min(width - 1)) as u16,
            (lines.len() + cursor_line - window) as u16,
        );
        for text in draft.lines.iter().skip(window).take(composer_h) {
            lines.push(Line::new(Tone::Text, text.as_str()));
        }
        if has_rules {
            lines.push(Line::new(border, "─".repeat(width)));
        }
        let has_menu = !menu.is_empty()
            && !self.switcher.is_open()
            && !self.queue.is_open()
            && self.tree.is_none()
            && self.auth.is_none()
            && self.usage.is_none();
        let menu_top = lines.len();
        lines.extend(menu);
        if let Some(auth) = &mut self.auth {
            auth.set_origin(menu_top, padding);
        }
        if let Some(tree) = &mut self.tree {
            tree.set_origin(menu_top, padding);
        }
        if let Some(directory) = directory {
            lines.push(Line::new(
                Tone::Footer,
                super::text::path_tail(&directory.to_string_lossy(), width),
            ));
        }
        if has_footer {
            lines.push(self.footer(session, width, has_menu));
        }
        debug_assert!(lines.len() <= height);
        lines.resize_with(height, Line::default);
        for line in &mut lines {
            line.inset(padding);
        }
        let frame_cursor = if self.auth.is_some() {
            auth_cursor.map(|(col, row)| ((padding + col) as u16, (menu_top + row) as u16))
        } else if !self.switcher.is_open()
            && !self.queue.is_open()
            && self.tree.is_none()
            && self.usage.is_none()
        {
            Some(cursor)
        } else {
            None
        };
        Frame {
            lines,
            dot,
            viewport,
            cursor: frame_cursor,
        }
    }
}

pub(super) fn dot_only(width: usize, border: Tone) -> (Line, Option<usize>) {
    let col = 3.min(width - 1);
    let mut line = Line::new(border, "─".repeat(col));
    line.push(Tone::Working, ACTIVITY_DOT);
    line.push(border, &"─".repeat(width - col - 1));
    (line, Some(col))
}

fn top_rule(
    width: usize,
    border: Tone,
    activity: Option<&str>,
    steering: usize,
    queued: usize,
    compaction: &crate::protocol::CompactionState,
) -> (Line, Option<usize>) {
    if let Some(rule) = super::compaction::top_rule(width, border, compaction) {
        return rule;
    }
    if activity.is_none() && steering == 0 && queued == 0 {
        return (Line::new(border, "─".repeat(width)), None);
    }
    let mut line = Line::default();
    let mut dot = None;
    if let Some(label) = activity {
        if width < 12 {
            return dot_only(width, border);
        }
        let max_label = width.saturating_sub(7);
        let fitted = if label.width() > max_label {
            truncate_line(label, max_label)
        } else {
            label.to_owned()
        };
        if fitted.is_empty() {
            return dot_only(width, border);
        }
        line.push(border, "── ");
        dot = Some(line.width());
        line.push(Tone::Working, ACTIVITY_DOT);
        line.push(Tone::Working, " ");
        line.push(Tone::Working, &fitted);
    }
    if steering != 0 && width >= line.width() + 10 {
        line.push(
            border,
            if line.text.is_empty() {
                "── "
            } else {
                " · "
            },
        );
        line.push(
            Tone::Working,
            &truncate_line(&format!("{steering} steering"), width - line.width() - 2),
        );
    }
    if queued != 0 && width >= line.width() + 10 {
        line.push(
            border,
            if line.text.is_empty() {
                "── "
            } else {
                " · "
            },
        );
        line.push(
            Tone::Muted,
            &truncate_line(&format!("{queued} queued"), width - line.width() - 2),
        );
    }
    if !line.text.is_empty() {
        line.push(border, " ");
    }
    line.push(border, &"─".repeat(width - line.width()));
    (line, dot)
}

impl State {
    fn focused_agent(&self) -> Option<&crate::protocol::AgentInfo> {
        let name = self.focus.as_deref()?;
        self.roster.iter().find(|agent| agent.name == name)
    }
    pub(super) fn focus_archived(&self) -> bool {
        let Some(name) = self.focus.as_deref() else {
            return false;
        };
        self.roster
            .iter()
            .any(|agent| agent.name == name && agents::is_archived(agent))
    }
    pub(super) fn archived_target(&self, name: &str) -> bool {
        self.roster
            .iter()
            .any(|agent| agents::is_archived(agent) && agent.name == name)
    }
    fn display_effort(&self) -> Option<&str> {
        if self.focus.is_some() {
            agents::model_effort(self.focused_agent()).1
        } else {
            self.effort.as_deref()
        }
    }
    fn context_label(&self, session: &Snapshot) -> Option<String> {
        let worker = self.focus.is_some();
        let agent = worker.then(|| self.focused_agent()).flatten();
        let model = if worker {
            agents::model_effort(agent).0
        } else {
            Some(self.model.as_deref()?)
        };
        let window = if worker {
            agent
                .and_then(|agent| agent.context_window)
                .filter(|&window| window > 0)
                .or_else(|| {
                    let cross = agent
                        .and_then(|agent| agent.provider.as_deref())
                        .is_some_and(|provider| self.provider.as_deref() != Some(provider));
                    if cross {
                        return None;
                    }
                    let model = model?;
                    self.menu
                        .models
                        .iter()
                        .find(|m| m.id == model)?
                        .context_window
                })
        } else {
            let model = model?;
            self.menu
                .models
                .iter()
                .find(|m| {
                    m.id == model
                        && (m.provider.is_empty()
                            || self.provider.is_none()
                            || self.provider.as_deref() == Some(m.provider.as_str()))
                })?
                .context_window
        }
        .filter(|&window| window > 0)?;
        let previous = session.turns.iter().rev().find(|turn| {
            (turn.status == Status::Completed
                || turn.context_tokens.is_some()
                || (!worker && self.compaction.estimated_for.as_deref() == Some(turn.id.as_str())))
                && (worker || turn.prompt.split_whitespace().next() != Some("/agent"))
        });
        let mut estimated = false;
        let tokens = match previous {
            None => Some(0),
            Some(turn) => {
                let used_model = turn.choice.as_ref().map(|c| c.model.as_str()).or(model);
                let used_provider = turn
                    .choice
                    .as_ref()
                    .and_then(|c| c.provider.as_deref())
                    .or(self.provider.as_deref());
                if !worker
                    && self.compaction.estimated_for.as_deref() == Some(turn.id.as_str())
                    && self.compaction.after_tokens.is_some()
                {
                    estimated = true;
                    self.compaction.after_tokens
                } else if worker
                    || (used_model == model && used_provider == self.provider.as_deref())
                {
                    turn.context_tokens
                } else {
                    None
                }
            }
        };
        let capacity = token_count(window);
        let Some(used) = tokens else {
            return Some(format!("— / {capacity}"));
        };
        let pct = used as f64 * 100.0 / window as f64;
        let percent = if used != 0 && pct < 0.1 {
            "<0.1".into()
        } else {
            format!("{pct:.1}").trim_end_matches(".0").to_owned()
        };
        let mark = if estimated { "~" } else { "" };
        Some(format!(
            "{mark}{} / {capacity} ({percent}%)",
            token_count(used)
        ))
    }
    fn footer(&self, session: &Snapshot, width: usize, menu: bool) -> Line {
        let label = if let Some(name) = &self.focus {
            let agent = self.focused_agent();
            let model = agents::agent_model(agent, self.provider.as_deref());
            format!("@{} · {}", agents::focus_label(agent, name), model)
        } else {
            let model = sanitize_inline(self.model.as_deref().unwrap_or(
                if self.menu.models.is_empty() {
                    crate::provider::NO_MODEL
                } else {
                    "Select a model with /model"
                },
            ));
            match self
                .provider
                .as_deref()
                .filter(|provider| !provider.is_empty())
            {
                Some(provider) => format!("{} · {model}", sanitize_inline(provider)),
                None => model,
            }
        };
        let effort = self.display_effort().unwrap_or_default();
        let level_width = if effort.is_empty() {
            0
        } else {
            effort.width() + 3
        };
        let context = self
            .context_label(session)
            .filter(|label| !menu && label.width() + level_width + 12 <= width);
        let mut line = Line::default();
        if let Some(context) = context {
            line.push(Tone::Footer, &context);
        }
        let gap = if line.text.is_empty() { 0 } else { 2 };
        let available = width - line.width() - gap;
        let level_width = if available >= level_width + 10 {
            level_width
        } else {
            0
        };
        let name = truncate_line(&label, available - level_width);
        if menu {
            line.push(Tone::Footer, &name);
        } else {
            line.right(Tone::Footer, &name, width - level_width);
        }
        if level_width != 0 {
            line.push(Tone::Footer, " · ");
            line.push(
                Level::from_name(effort).map_or(Tone::Footer, Tone::Label),
                effort,
            );
        }
        if menu {
            let room = width.saturating_sub(line.width() + 4);
            let hints = [
                "↑↓ move   Tab complete   Enter select   Esc close",
                "↑↓ move   Tab complete   Esc close",
                "Tab complete",
            ];
            if let Some(hint) = hints.into_iter().find(|h| h.width() <= room) {
                line.right(Tone::Muted, hint, width - 1);
            }
        }
        line
    }
}

pub(super) fn token_count(n: u64) -> String {
    let mut text = n.to_string();
    for index in (1..text.len()).rev().skip(2).step_by(3) {
        text.insert(index, ',');
    }
    text
}
