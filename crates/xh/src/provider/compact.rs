//! Dedicated summarization requests. They use the session's current model and
//! reasoning level, never pass tools, never write to the transcript, and roll
//! a summary through bounded transcript parts when history exceeds 128 KiB.
use super::{Provider, Remote, chat::Destination};
use crate::compaction::{MAX_SUMMARY_BYTES, chunk_messages, trim_summary};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinHandle};

const RESPONSE_LIMIT: usize = 64 * 1024;

pub(crate) enum CompactOutput {
    Started { total: usize },
    Chunk { completed: usize, total: usize },
    Finished(Result<String, String>),
}

pub(crate) struct CompactStream {
    rx: mpsc::Receiver<CompactOutput>,
    task: JoinHandle<()>,
}

impl CompactStream {
    pub async fn recv(&mut self) -> CompactOutput {
        self.rx
            .recv()
            .await
            .unwrap_or_else(|| CompactOutput::Finished(Err("Compaction worker stopped".into())))
    }

    pub async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for CompactStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Provider {
    pub(crate) fn start_compaction(
        &self,
        saved: Option<&crate::protocol::Route>,
        choice: Option<&crate::protocol::Choice>,
        previous: Option<String>,
        chunks: Vec<String>,
    ) -> CompactStream {
        let (tx, rx) = mpsc::channel(8);
        let task = if saved != self.route() {
            tokio::spawn(async move {
                let _ = tx
                    .send(CompactOutput::Finished(Err(
                        "Session provider changed. Restore its settings or start a new session"
                            .into(),
                    )))
                    .await;
            })
        } else if let Some(remote) = self.0.clone() {
            let selected = choice
                .map(|choice| {
                    self.validate_choice(choice)?;
                    let mut selected = (*remote).clone();
                    selected.route.model.clone_from(&choice.model);
                    selected.effort.clone_from(&choice.effort);
                    Ok::<_, anyhow::Error>(Arc::new(selected))
                })
                .transpose();
            tokio::spawn(async move {
                let result = match selected {
                    Ok(target) => {
                        summarize_chunks(target.unwrap_or(remote), previous, &chunks, &tx).await
                    }
                    Err(error) => Err(error.to_string()),
                };
                let _ = tx.send(CompactOutput::Finished(result)).await;
            })
        } else {
            tokio::spawn(async move {
                let _ = tx
                    .send(CompactOutput::Finished(Err(
                        "No model configured for compaction".into(),
                    )))
                    .await;
            })
        };
        CompactStream { rx, task }
    }
}

async fn summarize_chunks(
    target: Arc<Remote>,
    previous: Option<String>,
    chunks: &[String],
    tx: &mpsc::Sender<CompactOutput>,
) -> Result<String, String> {
    if chunks.is_empty() {
        return Err("No conversation to compact".into());
    }
    let total = chunks.len();
    let _ = tx.send(CompactOutput::Started { total }).await;
    let mut rolling = previous;
    for (index, chunk) in chunks.iter().enumerate() {
        let messages = chunk_messages(rolling.as_deref(), chunk, index + 1, total);
        let summary = target.summarize(&messages).await?;
        rolling = Some(summary);
        let _ = tx
            .send(CompactOutput::Chunk {
                completed: index + 1,
                total,
            })
            .await;
    }
    rolling.ok_or_else(|| "Model returned no summary".into())
}

impl Remote {
    async fn summarize(&self, messages: &[serde_json::Value]) -> Result<String, String> {
        let mut budget = RESPONSE_LIMIT.max(MAX_SUMMARY_BYTES);
        let completion = self
            .request(messages, &[], Destination::Silent, &mut budget)
            .await?;
        if !completion.calls.is_empty() {
            return Err("Compaction request returned tool calls".into());
        }
        let content = completion
            .assistant
            .get("content")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        trim_summary(content)
    }
}
