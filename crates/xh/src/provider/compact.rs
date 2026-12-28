//! Dedicated summarization requests. They use the session's current model and
//! reasoning level, never pass tools, never write to the transcript, and roll
//! a summary through bounded transcript parts when history exceeds 128 KiB.
mod progress;
#[cfg(test)]
mod tests;

use super::{Remote, message::Message, transport::Destination};
use crate::{
    compaction::{MAX_SUMMARY_BYTES, chunk_messages, trim_summary},
    metrics::Meter,
};
use progress::Progress;
use std::sync::{Arc, atomic::AtomicUsize};
use tokio::{sync::mpsc, task::JoinHandle};

const RESPONSE_LIMIT: usize = 64 * 1024;

pub(crate) enum CompactOutput {
    Progress {
        percent: u8,
        completed: usize,
        total: usize,
    },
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

impl Remote {
    pub(crate) fn start_compaction(
        self: Arc<Self>,
        previous: Option<String>,
        chunks: Vec<String>,
    ) -> CompactStream {
        self.start_metered_compaction(previous, chunks, None)
    }

    pub(crate) fn start_metered_compaction(
        self: Arc<Self>,
        previous: Option<String>,
        chunks: Vec<String>,
        meter: Option<Meter>,
    ) -> CompactStream {
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let result = summarize_chunks(self, previous, &chunks, &tx, meter.as_ref()).await;
            let _ = tx.send(CompactOutput::Finished(result)).await;
        });
        CompactStream { rx, task }
    }
}

async fn summarize_chunks(
    target: Arc<Remote>,
    previous: Option<String>,
    chunks: &[String],
    tx: &mpsc::Sender<CompactOutput>,
    meter: Option<&Meter>,
) -> Result<String, String> {
    if chunks.is_empty() {
        return Err("No conversation to compact".into());
    }
    let total = chunks.len();
    let mut progress = Progress::new(tx, total);
    let mut rolling = previous;
    for (index, chunk) in chunks.iter().enumerate() {
        if meter
            .and_then(Meter::remaining)
            .is_some_and(|left| left <= 1)
        {
            return Err("Compaction would leave no model request for the reply".into());
        }
        let messages = chunk_messages(rolling.as_deref(), chunk, index + 1, total);
        rolling = Some(target.summarize(&messages, meter, &mut progress).await?);
        progress.complete_part();
    }
    rolling.ok_or_else(|| "Model returned no summary".into())
}

impl Remote {
    async fn summarize(
        &self,
        messages: &[Message],
        meter: Option<&Meter>,
        progress: &mut Progress<'_>,
    ) -> Result<String, String> {
        let mut budget = RESPONSE_LIMIT.max(MAX_SUMMARY_BYTES);
        let received = AtomicUsize::new(0);
        let request = self.request(
            messages,
            &[],
            Destination::Compact(&received),
            &mut budget,
            meter,
        );
        let completion = progress.follow(request, &received).await?;
        if !completion.calls.is_empty() {
            return Err("Compaction request returned tool calls".into());
        }
        trim_summary(completion.assistant.text())
    }
}
