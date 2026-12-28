//! The shared banner follows the service's progress and freezes elapsed time on completion.
use super::{ACTIVITY_DOT, Line, Tone, sanitize_inline, truncate_line};
use crate::protocol::{CompactionPhase, CompactionState};
use unicode_width::UnicodeWidthStr;

/// Active progress lives on the rule. The outcome is a separate notice so
/// an idle composer never looks like it still has work in flight.
pub(super) fn feedback(width: usize, state: &CompactionState) -> Option<Line> {
    let percent = state.percent.min(100);
    let (tone, text) = match state.phase {
        CompactionPhase::Completed => {
            let mut label = format!("Compaction complete · {percent}%");
            if let Some(ms) = state.elapsed_ms {
                label.push_str(&format!(" ({})", super::agents::elapsed_label(0, ms)));
            }
            if let (Some(before), Some(after)) = (state.before_tokens, state.after_tokens) {
                label.push_str(&format!(
                    " · {} → ~{} tokens",
                    super::chat::token_count(before),
                    super::chat::token_count(after)
                ));
                if before > after {
                    label.push_str(&format!(
                        " · ~{} freed",
                        super::chat::token_count(before - after)
                    ));
                }
            }
            (Tone::Success, label)
        }
        CompactionPhase::Cancelled => (Tone::Muted, format!("Compaction cancelled at {percent}%")),
        CompactionPhase::Failed => {
            let mut text = format!("Compaction failed at {percent}%");
            if let Some(detail) = state.message.as_deref().filter(|s| !s.is_empty()) {
                text.push_str(" · ");
                text.push_str(&sanitize_inline(detail));
            }
            (Tone::Error, text)
        }
        _ => return None,
    };
    Some(Line::new(tone, truncate_line(&text, width)))
}

pub(super) fn top_rule(
    width: usize,
    border: Tone,
    state: &CompactionState,
) -> Option<(Line, Option<usize>)> {
    if !state.is_active() {
        return None;
    }
    if width < 14 {
        return Some(super::chat::dot_only(width, border));
    }
    let detail = state
        .message
        .as_deref()
        .map(sanitize_inline)
        .unwrap_or_default();
    let active_name = if state.automatic {
        "Auto-compacting"
    } else {
        "Compacting"
    };
    let percent = state.percent.min(100);
    let phase = state.phase.label();
    let mut with_parts = if detail.is_empty() {
        format!("{active_name} · {phase} {percent}%")
    } else {
        format!("{active_name} · {phase} {percent}% · {detail}")
    };
    let elapsed = state
        .started_at_ms
        .map(|start| super::agents::elapsed_label(start, super::agents::now_ms()));
    if let Some(age) = elapsed.as_deref() {
        with_parts.push_str(&format!(" · {age}"));
    }
    let short = elapsed.map_or_else(
        || format!("{active_name} {percent}% · {phase} · Esc"),
        |age| format!("{active_name} {percent}% ({age}) · Esc"),
    );
    let candidates = [
        format!("{with_parts} · Esc to cancel"),
        short,
        format!("{active_name} {percent}% · Esc"),
        format!("{percent}% · Esc"),
        format!("{active_name} {percent}%"),
    ];
    let available = width.saturating_sub(6);
    let text = candidates
        .iter()
        .find(|text| text.width() <= available)
        .or_else(|| candidates.last())
        .map(|text| truncate_line(text, available))
        .unwrap_or_default();
    let mut line = Line::default();
    line.push(border, "── ");
    let dot = Some(line.width());
    line.push(Tone::Working, ACTIVITY_DOT);
    line.push(Tone::Working, " ");
    line.push(Tone::Working, &text);
    line.push(border, " ");
    line.push(border, &"─".repeat(width.saturating_sub(line.width())));
    Some((line, dot))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_text(state: &CompactionState, width: usize) -> (String, Option<usize>) {
        let (line, dot) = top_rule(width, Tone::Rule, state).unwrap();
        assert!(line.width() <= width, "{} > {width}", line.width());
        (line.text, dot)
    }

    #[test]
    fn active_banner_shows_real_phase_percent_parts_and_cancel_hint() {
        let state = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Summarizing,
            percent: 35,
            automatic: false,
            message: Some("1/4 parts".into()),
            ..Default::default()
        };
        let (text, dot) = frame_text(&state, 100);
        assert!(dot.is_some());
        assert!(text.contains("Compacting · Summarizing 35% · 1/4 parts · Esc to cancel"));
        let state = CompactionState {
            automatic: true,
            ..state
        };
        let (text, _) = frame_text(&state, 100);
        assert!(text.contains("Auto-compacting"));
        let (text, _) = frame_text(&state, 26);
        assert!(text.contains("Esc") && text.contains("35%"));
    }

    #[test]
    fn completed_failed_and_cancelled_banners_are_honest_and_safe() {
        let completed = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Completed,
            percent: 100,
            automatic: false,
            message: None,
            ..Default::default()
        };
        let text = feedback(80, &completed).unwrap().text;
        assert!(text.contains("Compaction complete · 100%"));
        let failed = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Failed,
            percent: 50,
            automatic: false,
            message: Some("bad\x1b[2J output".into()),
            ..Default::default()
        };
        let text = feedback(80, &failed).unwrap().text;
        assert!(text.contains("Compaction failed at 50%"));
        assert!(!text.chars().any(|c| c.is_control()));
        let cancelled = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Cancelled,
            percent: 50,
            automatic: false,
            message: None,
            ..Default::default()
        };
        let text = feedback(80, &cancelled).unwrap().text;
        assert!(text.contains("Compaction cancelled at 50%"));
        for width in 1..40 {
            for state in [&completed, &cancelled, &failed] {
                assert!(top_rule(width, Tone::Rule, state).is_none());
                assert!(feedback(width, state).unwrap().width() <= width);
            }
        }
    }
}
