//! Compact only completed exchanges in the active turn. History indices and
//! persisted step indices differ for parallel tool calls and returned images.
use super::{Message, Output, Part, Progress, Remote, TurnExecution, projection};
use crate::compaction::{COMPACT_CHUNK_BYTES, should_auto_compact};
use crate::protocol::{CompactionPhase, CompactionState};
use crate::provider::CompactOutput;
use std::{fmt::Write as _, sync::Arc};
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
struct Boundary {
    start: usize,
    end: usize,
    steps: usize,
}

pub(super) struct Rolling {
    window: Option<u64>,
    start: usize,
    batches: Vec<Boundary>,
    summary: Option<String>,
    usage: Option<u64>,
}

impl Rolling {
    pub fn new(start: usize, window: Option<u64>) -> Self {
        Self {
            window: window.filter(|n| *n > 0),
            start,
            batches: vec![],
            summary: None,
            usage: None,
        }
    }

    /// Only called after all proposed operations and their results are paired.
    pub fn finished(&mut self, start: usize, end: usize, steps: usize, usage: Option<u64>) {
        self.batches.push(Boundary { start, end, steps });
        self.usage = usage;
    }

    fn plan(&self, history: &[Message]) -> Option<(Boundary, u64)> {
        let window = self.window?;
        let last = *self.batches.last()?;
        let added = estimate(&history[last.start..]);
        let before = self
            .usage
            .map_or_else(|| estimate(history), |n| n.saturating_add(added));
        if !should_auto_compact(Some(before), Some(window)) {
            return None;
        }
        // Keep the latest complete batch when possible. Never summarize a newly
        // returned image before the model has had a chance to inspect it.
        let keep_last = history[last.start..last.end].iter().any(Message::has_image)
            || (added < window / 5
                && (self.batches.len() > 1 || before < window.saturating_mul(9) / 10));
        let cut = if keep_last {
            *self.batches.iter().rev().nth(1)?
        } else {
            last
        };
        let size = estimate(&history[self.start..cut.end]);
        // High fixed costs alone cannot be relieved by repeated summarization.
        if size < (window / 20).clamp(512, 8192) {
            return None;
        }
        Some((cut, before))
    }

    pub async fn compact(
        &mut self,
        remote: &Arc<Remote>,
        progress: &Progress,
        history: &mut Vec<Message>,
        projection: &mut projection::Projection,
    ) -> Result<(), String> {
        let Some((cut, before)) = self.plan(history) else {
            return Ok(());
        };
        let chunk_limit =
            (self.window.unwrap_or_default() as usize / 2).clamp(2048, COMPACT_CHUNK_BYTES);
        let chunks = transcript(&history[self.start..cut.end], chunk_limit);
        if chunks.is_empty()
            || progress
                .meter
                .remaining()
                .is_some_and(|left| left as usize <= chunks.len())
        {
            return Ok(());
        }
        let super::Sink::Main(tx) = &progress.sink else {
            return Ok(());
        };
        let mut state = CompactionState {
            phase: CompactionPhase::Preparing,
            automatic: true,
            before_tokens: Some(before),
            ..Default::default()
        };
        let (cancel, mut cancelled) = oneshot::channel();
        tx.send(Output::BeginRolling { before, cancel })
            .await
            .map_err(|_| "Session closed")?;
        let mut stream = Arc::clone(remote).start_metered_compaction(
            self.summary.clone(),
            chunks,
            Some(progress.meter.clone()),
        );
        let result = loop {
            let output = tokio::select! {
                biased;
                _ = &mut cancelled => {
                    stream.stop().await;
                    self.window = None;
                    return Ok(());
                }
                output = stream.recv() => output,
            };
            match output {
                CompactOutput::Progress {
                    percent,
                    completed,
                    total,
                } => {
                    state.phase = CompactionPhase::Summarizing;
                    state.percent = percent.min(99);
                    state.message = Some(format!("{completed}/{total} parts"));
                    tx.send(Output::Compact(state.clone()))
                        .await
                        .map_err(|_| "Session closed")?;
                }
                CompactOutput::Finished(result) => break result,
            }
        };
        let summary = match result {
            Ok(summary) => summary,
            Err(error) => {
                state.phase = CompactionPhase::Failed;
                state.message = Some(error);
                tx.send(Output::Compact(state))
                    .await
                    .map_err(|_| "Session closed")?;
                // Keep the unchanged request usable when a summary cannot be obtained.
                self.window = None;
                return Ok(());
            }
        };
        let index = self.start - usize::from(self.summary.is_some());
        let replacement = TurnExecution::checkpoint_message(&summary);
        let removed = estimate(&history[index..cut.end]);
        let added = estimate(std::slice::from_ref(&replacement));
        let after_tokens = before
            .saturating_sub(removed)
            .saturating_add(added)
            .max(estimate(&history[..index]) + added);
        if after_tokens >= before {
            state.phase = CompactionPhase::Failed;
            state.message = Some("Summary did not reduce the active context".into());
            tx.send(Output::Compact(state))
                .await
                .map_err(|_| "Session closed")?;
            self.window = None;
            return Ok(());
        }
        let (committed, ack) = oneshot::channel();
        tx.send(Output::Checkpoint {
            summary: summary.clone(),
            covered_steps: cut.steps,
            after_tokens,
            committed,
        })
        .await
        .map_err(|_| "Session closed")?;
        if ack.await.map_err(|_| "Session closed")?.is_err() {
            self.window = None;
            return Ok(());
        }
        history.splice(index..cut.end, [replacement]);
        self.start = index + 1;
        self.summary = Some(summary);
        self.batches.retain(|b| b.steps > cut.steps);
        for batch in &mut self.batches {
            batch.start -= cut.end - self.start;
            batch.end -= cut.end - self.start;
        }
        *projection = projection::Projection::resume(self.window, history);
        self.usage = None;
        Ok(())
    }
}

fn estimate(messages: &[Message]) -> u64 {
    let mut bytes = 0usize;
    for msg in messages {
        bytes += 32;
        match msg {
            Message::Assistant { text, calls, .. } => {
                bytes += text.len();
                for call in calls {
                    bytes += call.name.len() + call.arguments.len();
                }
            }
            Message::User(parts) => {
                for part in parts {
                    if let Part::Text(s) = part {
                        bytes += s.len();
                    }
                }
            }
            Message::System(text) => bytes += text.len(),
            Message::Tool { content, .. } => bytes += content.len(),
        }
    }
    bytes.div_ceil(4) as u64
}

fn transcript(history: &[Message], limit: usize) -> Vec<String> {
    let mut text = String::new();
    for msg in history {
        match msg {
            Message::User(parts) => {
                for part in parts {
                    if let Part::Text(s) = part {
                        let _ = writeln!(text, "User: {s}");
                    }
                }
            }
            Message::Assistant {
                text: body, calls, ..
            } => {
                let _ = writeln!(text, "Assistant: {body}");
                for c in calls {
                    let _ = writeln!(text, "Tool call {} {}: {}", c.id, c.name, c.arguments);
                }
            }
            Message::Tool { id, content, .. } => {
                let _ = writeln!(text, "Tool result {id}: {content}");
            }
            Message::System(_) => {}
        }
    }
    let mut chunks = Vec::new();
    let mut tail = text.as_str();
    while !tail.is_empty() {
        let (piece, rest) = tail.split_at(tail.floor_char_boundary(limit));
        chunks.push(piece.to_owned());
        tail = rest;
    }
    chunks
}
