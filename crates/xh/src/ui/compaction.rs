//! Shared compaction progress banner. Percentages are real phase and chunk
//! milestones, never elapsed-time guesses.
use super::{Line, SPINNER, Tone, sanitize_inline, truncate_line};
use crate::protocol::{CompactionPhase, CompactionState};
use unicode_width::UnicodeWidthStr;

pub(super) fn top_rule(
    width: usize,
    border: Tone,
    state: &CompactionState,
) -> Option<(Line, Option<usize>)> {
    if state.phase == CompactionPhase::Idle {
        return None;
    }
    let (tone, animate) = match state.phase {
        CompactionPhase::Preparing | CompactionPhase::Summarizing | CompactionPhase::Saving => {
            (Tone::Working, true)
        }
        CompactionPhase::Completed => (Tone::Success, false),
        CompactionPhase::Failed => (Tone::Error, false),
        CompactionPhase::Cancelled => (Tone::Muted, false),
        CompactionPhase::Idle => unreachable!(),
    };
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
    let candidates: Vec<String> = match state.phase {
        CompactionPhase::Preparing | CompactionPhase::Summarizing | CompactionPhase::Saving => {
            let phase = state.phase.label();
            let mut with_parts = if detail.is_empty() {
                format!("{active_name} · {phase} {percent}%")
            } else {
                format!("{active_name} · {phase} {percent}% · {detail}")
            };
            if let Some(started) = state.started_at_ms {
                with_parts.push_str(&format!(
                    " · {}",
                    super::agents::elapsed_label(started, super::agents::now_ms())
                ));
            }
            vec![
                format!("{with_parts} · Esc or Ctrl+C to cancel"),
                format!("{active_name} {percent}% · {phase} · Ctrl+C"),
                format!("{active_name} {percent}% · Ctrl+C"),
                format!("{percent}% · Ctrl+C"),
                format!("{active_name} {percent}%"),
            ]
        }
        CompactionPhase::Completed => vec![
            format!("Compaction complete · {percent}%"),
            format!("Compacted · {percent}%"),
            format!("{percent}%"),
        ],
        CompactionPhase::Failed => {
            let mut candidates = vec![
                format!("Compaction failed at {percent}% · {detail}"),
                format!("Compaction failed · {detail}"),
                "Compaction failed".to_owned(),
                "Failed".to_owned(),
            ];
            if detail.is_empty() {
                candidates[0] = format!("Compaction failed at {percent}%");
                candidates[1] = "Compaction failed".to_owned();
                candidates.dedup();
            }
            candidates
        }
        CompactionPhase::Cancelled => vec![
            format!("Compaction cancelled at {percent}%"),
            "Compaction cancelled".to_owned(),
            "Cancelled".to_owned(),
        ],
        CompactionPhase::Idle => unreachable!(),
    };
    let lead = 3 + if animate { 2 } else { 0 };
    let available = width.saturating_sub(lead + 1);
    let text = candidates
        .iter()
        .find(|text| text.width() <= available)
        .or_else(|| candidates.last())
        .map(|text| truncate_line(text, available))
        .unwrap_or_default();
    let mut line = Line::default();
    if animate && width < 14 {
        let col = 3.min(width.saturating_sub(1));
        line.push(border, &"─".repeat(col));
        let spinner = Some(line.width());
        line.push(Tone::Working, SPINNER[0]);
        line.push(border, &"─".repeat(width.saturating_sub(line.width())));
        return Some((line, spinner));
    }
    if width < 8 {
        let text = candidates
            .last()
            .map(|text| truncate_line(text, width))
            .unwrap_or_default();
        return Some((Line::new(tone, text), None));
    }
    line.push(border, "── ");
    let spinner = if animate {
        let col = Some(line.width());
        line.push(Tone::Working, SPINNER[0]);
        line.push(Tone::Working, " ");
        col
    } else {
        None
    };
    line.push(tone, &text);
    line.push(border, " ");
    line.push(border, &"─".repeat(width.saturating_sub(line.width())));
    Some((line, spinner))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_text(state: &CompactionState, width: usize) -> (String, Option<usize>) {
        let (line, spinner) = top_rule(width, Tone::Rule, state).unwrap();
        assert!(line.width() <= width, "{} > {width}", line.width());
        (line.text, spinner)
    }

    #[test]
    fn active_banner_shows_real_phase_percent_parts_and_cancel_hint() {
        let state = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Summarizing,
            percent: 35,
            automatic: false,
            message: Some("1/4 parts".into()),
        };
        let (text, spinner) = frame_text(&state, 100);
        assert!(spinner.is_some());
        assert!(
            text.contains("Compacting · Summarizing 35% · 1/4 parts · Esc or Ctrl+C to cancel")
        );
        let state = CompactionState {
            automatic: true,
            ..state
        };
        let (text, _) = frame_text(&state, 100);
        assert!(text.contains("Auto-compacting"));
        let (text, _) = frame_text(&state, 26);
        assert!(text.contains("Ctrl+C") && text.contains("35%"));
    }

    #[test]
    fn completed_failed_and_cancelled_banners_are_honest_and_safe() {
        let completed = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Completed,
            percent: 100,
            automatic: false,
            message: None,
        };
        let (text, spinner) = frame_text(&completed, 80);
        assert!(text.contains("Compaction complete · 100%"));
        assert!(spinner.is_none());
        let failed = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Failed,
            percent: 50,
            automatic: false,
            message: Some("bad\x1b[2J output".into()),
        };
        let (text, _) = frame_text(&failed, 80);
        assert!(text.contains("Compaction failed at 50%"));
        assert!(!text.chars().any(|c| c.is_control()));
        let cancelled = CompactionState {
            started_at_ms: None,
            phase: CompactionPhase::Cancelled,
            percent: 50,
            automatic: false,
            message: None,
        };
        let (text, spinner) = frame_text(&cancelled, 80);
        assert!(text.contains("Compaction cancelled at 50%"));
        assert!(spinner.is_none());
        for width in 1..40 {
            let _ = top_rule(width, Tone::Rule, &failed).unwrap();
            let _ = top_rule(width, Tone::Rule, &completed).unwrap();
        }
    }
}
