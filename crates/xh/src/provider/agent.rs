//! One turn keeps its private tool traffic in memory. The session actor
//! acknowledges each start on disk before this worker can run its effect.
use super::{Output, Remote, wire::Call};
use crate::{
    protocol::{MAX_TOOLS_PER_TURN, Status, ToolStatus, ToolStep, Turn, Workspace},
    tools::Toolbox,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use tokio::sync::{mpsc, oneshot};

const MAX_CONTEXT: usize = 128 * 1024;
const MAX_OUTPUT: usize = 64 * 1024;
const MAX_ROUNDS: usize = 16;

pub(super) fn messages(previous: &[Turn], current: &Turn) -> Vec<Value> {
    let mut budget = MAX_CONTEXT.saturating_sub(current.prompt.len());
    let mut messages = vec![json!({"role":"user","content":current.prompt})];
    for turn in previous
        .iter()
        .rev()
        .filter(|t| t.status == Status::Completed)
    {
        let Some(left) = budget.checked_sub(turn.prompt.len() + turn.output.len()) else {
            break;
        };
        budget = left;
        messages.push(json!({"role":"assistant","content":turn.output}));
        messages.push(json!({"role":"user","content":turn.prompt}));
    }
    messages.reverse();
    messages
}

struct Progress<'a> {
    tx: &'a mpsc::Sender<Output>,
    next: usize,
}

impl Progress<'_> {
    async fn record(&self, step: ToolStep) -> Result<(), String> {
        let (committed, rx) = oneshot::channel();
        self.tx
            .send(Output::Tool { step, committed })
            .await
            .map_err(|_| "Session closed")?;
        rx.await
            .map_err(|_| "Tool step was not committed".to_owned())
    }

    async fn begin(&mut self, name: &str) -> Result<ToolStep, String> {
        if self.next >= MAX_TOOLS_PER_TURN {
            return Err("Tool call limit reached".into());
        }
        let step = ToolStep {
            index: self.next,
            name: name.into(),
            status: ToolStatus::Running,
        };
        self.next += 1;
        self.record(step.clone()).await?;
        Ok(step)
    }

    async fn finish(
        &self,
        mut step: ToolStep,
        result: anyhow::Result<String>,
    ) -> Result<String, String> {
        step.status = if result.is_ok() {
            ToolStatus::Done
        } else {
            ToolStatus::Failed
        };
        self.record(step).await?;
        let mut content = result.unwrap_or_else(|error| format!("Tool error: {error}"));
        if content.len() > 64 * 1024 {
            content.truncate(content.floor_char_boundary(64 * 1024));
            content.push_str("\n[tool output truncated]");
        }
        Ok(content)
    }
}

impl Remote {
    pub(super) async fn complete(
        &self,
        mut history: Vec<Value>,
        workspace: Option<Workspace>,
        tx: &mpsc::Sender<Output>,
    ) -> Result<(), String> {
        let mut tools = Toolbox::open(workspace, &self.profile)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(prompt) = tools.instructions() {
            history.insert(0, json!({"role":"system","content":prompt}));
        }
        let mut progress = Progress { tx, next: 0 };
        let mut remaining = MAX_OUTPUT;
        let mut seen = HashSet::new();
        for _ in 0..MAX_ROUNDS {
            let reply = self
                .request(&history, &tools.definitions, Some(tx), &mut remaining)
                .await?;
            if reply.calls.is_empty() {
                return Ok(());
            }
            if reply.calls.iter().any(|c| !seen.insert(c.id.clone())) {
                return Err("Duplicate tool call ID".into());
            }
            history.push(reply.assistant);
            for Call {
                id,
                name,
                arguments,
            } in reply.calls
            {
                let step = progress.begin(&name).await?;
                let args =
                    serde_json::from_str(&arguments).map_err(|_| "Invalid tool arguments")?;
                let result = tools.execute(&name, args).await;
                let content = progress.finish(step, result).await?;
                history.push(json!({"role":"tool","tool_call_id":id,"content":content}));
            }
        }
        Err("Model round limit reached".into())
    }
}
