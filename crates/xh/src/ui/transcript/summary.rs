//! A summary is local presentation state, never part of the assistant output.
use super::{Block, Line, Row, Tone, Transcript, safe_text, truncate_line};
use crate::protocol::{CompactionKind, CompactionMarker};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Default)]
pub(super) struct Summaries {
    markers: Vec<CompactionMarker>,
    // Keep at most one expanded/cached summary, even on long-running sessions.
    selected: Option<Selection>,
}

#[derive(Debug)]
struct Selection {
    id: String,
    open: bool,
    content: Content,
}

#[derive(Debug)]
enum Content {
    Requested,
    Loading,
    Loaded(String),
    Failed,
}

impl Transcript {
    pub(in crate::ui) fn summaries(&mut self, markers: Vec<CompactionMarker>) {
        if markers == self.summaries.markers {
            return;
        }
        let old = &self.summaries.markers;
        let added = markers.strip_prefix(old.as_slice()).unwrap_or_else(|| {
            self.changed.extend(old.iter().map(|m| m.turn.clone()));
            &markers
        });
        self.changed.extend(added.iter().map(|m| m.turn.clone()));
        if self
            .summaries
            .selected
            .as_ref()
            .is_some_and(|s| !markers.iter().any(|m| m.id == s.id))
        {
            self.summaries.selected = None;
        }
        self.summaries.markers = markers;
    }

    pub(in crate::ui) fn take_summary(&mut self) -> Option<String> {
        let selected = self.summaries.selected.as_mut()?;
        if selected.open && matches!(selected.content, Content::Requested) {
            selected.content = Content::Loading;
            return Some(selected.id.clone());
        }
        None
    }

    pub(in crate::ui) fn finish_summary(&mut self, id: &str, text: Option<String>) {
        let Some(selected) = self.summaries.selected.as_mut().filter(|s| s.id == id) else {
            return;
        };
        selected.content = text.map_or(Content::Failed, Content::Loaded);
        if !selected.open {
            return;
        }
        let Some(index) = self.summaries.markers.iter().position(|m| m.id == id) else {
            return;
        };
        let turn = &self.summaries.markers[index].turn;
        self.changed.insert(turn.clone());
        // Re-anchor only if the user is still looking at the loading row.
        let mut start = 2;
        for block in &self.turns {
            if &block.id == turn {
                if let Some(row) = block
                    .rows
                    .iter()
                    .position(|(_, row)| matches!(row, Row::Summary(i) if *i == index))
                {
                    let top = self.viewport.start;
                    if (top..top + self.viewport.height).contains(&(start + row)) {
                        self.clicked_start = Some(start + row);
                    }
                }
                break;
            }
            start += block.len() + 1;
        }
    }

    pub(in crate::ui) fn reset_summary(&mut self) {
        if let Some(selected) = self.summaries.selected.take()
            && let Some(marker) = self.summaries.markers.iter().find(|m| m.id == selected.id)
        {
            self.changed.insert(marker.turn.clone());
        }
    }
}

impl Summaries {
    pub(super) fn toggle(&mut self, index: usize, turn: &str) -> Option<String> {
        let marker = self.markers.get(index).filter(|m| m.turn == turn)?;
        if let Some(selected) = &mut self.selected
            && selected.id == marker.id
        {
            if matches!(selected.content, Content::Failed) {
                selected.content = Content::Requested;
                selected.open = true;
            } else {
                selected.open = !selected.open;
            }
            return Some(marker.turn.clone());
        }
        let prior = self.selected.replace(Selection {
            id: marker.id.clone(),
            open: true,
            content: Content::Requested,
        });
        Some(
            prior
                .and_then(|s| self.markers.iter().find(|m| m.id == s.id))
                .unwrap_or(marker)
                .turn
                .clone(),
        )
    }

    pub(super) fn append(&self, block: &mut Block, width: usize) {
        for (index, marker) in self.markers.iter().enumerate() {
            if marker.turn != block.id {
                continue;
            }
            let active = self
                .selected
                .as_ref()
                .filter(|s| s.open && s.id == marker.id);
            block.spacer();
            block.push(&title(marker, active.is_some(), width), Row::Summary(index));
            if let Some(s) = active {
                match &s.content {
                    Content::Loaded(summary) => {
                        let text = safe_text(summary).replace('\t', "    ");
                        for line in crate::ui::text::wrap_line(&Line::new(Tone::Text, text), width)
                        {
                            block.push_styled(&line);
                        }
                    }
                    Content::Failed => block.push(
                        "Summary unavailable · click the divider to retry",
                        Row::Status(Tone::Muted),
                    ),
                    _ => block.push("Loading summary…", Row::Status(Tone::Muted)),
                }
            }
        }
    }
}

fn title(marker: &CompactionMarker, open: bool, width: usize) -> String {
    use crate::ui::chat::token_count;
    let arrow = if open { "▾" } else { "▸" };
    let label = match marker.kind {
        CompactionKind::Manual => "Manual",
        CompactionKind::Auto => "Auto",
        CompactionKind::Rolling => "Rolling",
        CompactionKind::Legacy => "",
    };
    let mut text = format!("{arrow} Context compacted");
    if !label.is_empty() {
        text.push_str(&format!(" · {label}"));
    }
    if let Some(count) = marker.covered_turns.or(marker.covered_steps) {
        let unit = if marker.covered_steps.is_some() {
            "step"
        } else {
            "turn"
        };
        text.push_str(&format!(
            " · {count} {unit}{}",
            if count == 1 { "" } else { "s" }
        ));
    }
    if let (Some(before), Some(after)) = (marker.before_tokens, marker.after_tokens) {
        let tokens = format!(
            " · {} → ~{} tokens",
            token_count(before),
            token_count(after)
        );
        if text.width() + tokens.width() <= width {
            text.push_str(&tokens);
            let delta = 100.0 * before.abs_diff(after) as f64 / before.max(1) as f64;
            let pct = delta.round();
            if before > 0 && pct > 0.0 && (pct != 100.0 || delta == 100.0) {
                let sign = if after < before { '−' } else { '+' };
                let change = format!(" ({sign}{pct}%)");
                if text.width() + change.width() <= width {
                    text.push_str(&change);
                }
            }
        }
    }
    let free = width.saturating_sub(text.width());
    if free < 6 {
        return truncate_line(&text, width);
    }
    format!("── {text} {}", "─".repeat(free - 4))
}
