//! One turn keeps its private tool traffic in memory. The session actor
//! acknowledges each start on disk before this worker can run its effect.
use super::{Output, Remote, magpie, wire::Call};
use crate::{
    protocol::{MAX_TOOLS_PER_TURN, Status, ToolStatus, ToolStep, Turn, Workspace},
    tools::Toolbox,
};
use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    task::JoinSet,
};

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

#[derive(Clone)]
struct Progress {
    tx: mpsc::Sender<Output>,
    next: Arc<Mutex<usize>>,
}

impl Progress {
    async fn detail(&self, kind: crate::detail::Kind, text: &str) -> Result<(), String> {
        let mut preview = text[..text.floor_char_boundary(64 * 1024)].to_owned();
        if preview.len() < text.len() {
            preview.push_str("\n[truncated]");
        }
        self.tx
            .send(Output::Detail(kind, preview))
            .await
            .map_err(|_| "Session closed".into())
    }
    async fn record(&self, step: ToolStep) -> Result<(), String> {
        let (committed, rx) = oneshot::channel();
        self.tx
            .send(Output::Tool { step, committed })
            .await
            .map_err(|_| "Session closed")?;
        rx.await
            .map_err(|_| "Tool step was not committed".to_owned())
    }

    async fn begin(&self, name: &str) -> Result<ToolStep, String> {
        let mut next = self.next.lock().await;
        if *next >= MAX_TOOLS_PER_TURN {
            return Err("Tool call limit reached".into());
        }
        let step = ToolStep {
            index: *next,
            name: name.into(),
            status: ToolStatus::Running,
        };
        *next += 1;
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
        let index = step.index;
        self.record(step).await?;
        let mut content = result.unwrap_or_else(|error| format!("Tool error: {error}"));
        if content.len() > 64 * 1024 {
            content.truncate(content.floor_char_boundary(64 * 1024));
            content.push_str("\n[tool output truncated]");
        }
        self.detail(crate::detail::Kind::Result(index), &content)
            .await?;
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
        let prompt = history
            .last()
            .and_then(|m| m["content"].as_str())
            .unwrap_or_default();
        let mut words = prompt.trim().splitn(2, char::is_whitespace);
        let command = words.next().unwrap_or_default();
        let mut rest = words
            .next()
            .unwrap_or_default()
            .trim()
            .splitn(2, char::is_whitespace);
        let name = rest.next().unwrap_or_default();
        let task = rest.next().unwrap_or_default().trim();
        // Direct delegation cannot start an MCP server or acquire the parent shell.
        let workspace = workspace.map(|mut ws| {
            if command == "/agent" {
                ws.mode = crate::protocol::ToolMode::Read;
            }
            ws
        });
        let mut tools = Toolbox::open(workspace, &self.profile, self.route.model == magpie::MODEL)
            .await
            .map_err(|e| e.to_string())?;
        let progress = Progress {
            tx: tx.clone(),
            next: Arc::default(),
        };
        let mut instructions = tools.instructions();
        match command {
            "/skill" => {
                let doc = tools
                    .catalog
                    .skills
                    .get(name)
                    .ok_or("unknown skill, run 'xh skills' and enable tools")?;
                let step = progress.begin("load_skill").await?;
                let body = progress.finish(step, Ok(doc.body.clone())).await?;
                instructions
                    .get_or_insert_default()
                    .push_str(&format!("\n\nRequested skill {name}\n{body}"));
            }
            "/agent" => {
                if name.is_empty() || task.is_empty() {
                    return Err("usage: /agent NAME TASK".into());
                }
                let scope = tools.child().map_err(|e| e.to_string())?;
                let args = json!({"agent":name,"task":task}).to_string();
                let step = progress.begin("subagent").await?;
                let mut child = self.clone();
                child.effort = Some(magpie::EFFORT.into());
                let result = child.delegate(scope, &args, &progress, step.index).await;
                let failed = result.is_err();
                let content = progress.finish(step, result).await?;
                if failed {
                    return Err(content);
                }
                return tx
                    .send(Output::Text(content))
                    .await
                    .map_err(|_| "Session closed".into());
            }
            _ => (),
        }
        if let Some(prompt) = instructions {
            history.insert(0, json!({"role":"system","content":prompt}));
        }
        let mut delegated = 0;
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
            let mut calls = reply.calls.into_iter().peekable();
            while let Some(call) = calls.next() {
                if call.name == "subagent" && tools.enabled("subagent") {
                    // Only adjacent read-only investigations may overlap. Calls
                    // that could write to the workspace retain model order.
                    let mut group = JoinSet::new();
                    let mut batch = vec![call];
                    while batch.len() < 4 && calls.peek().is_some_and(|c| c.name == "subagent") {
                        batch.push(calls.next().unwrap());
                    }
                    if delegated + batch.len() > 8 {
                        return Err("Subagent limit reached".into());
                    }
                    delegated += batch.len();
                    for (position, call) in batch.into_iter().enumerate() {
                        let step = progress.begin("subagent").await?;
                        let mut child = self.clone();
                        child.effort = Some(magpie::EFFORT.into());
                        let child_tools = tools.child().map_err(|e| e.to_string())?;
                        let progress = progress.clone();
                        group.spawn(async move {
                            let result = child
                                .delegate(child_tools, &call.arguments, &progress, step.index)
                                .await;
                            let content = progress.finish(step, result).await?;
                            Ok::<_, String>((position, tool_message(&call.id, content)))
                        });
                    }
                    let mut answers = Vec::new();
                    while let Some(done) = group.join_next().await {
                        answers.push(done.map_err(|_| "Subagent stopped")??);
                    }
                    answers.sort_by_key(|(position, _)| *position);
                    history.extend(answers.into_iter().map(|(_, msg)| msg));
                } else {
                    history.push(progress.execute(&mut tools, call, "").await?);
                }
            }
        }
        Err("Model round limit reached".into())
    }
}

fn tool_message(id: &str, content: String) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":content})
}

impl Progress {
    async fn execute(
        &self,
        tools: &mut Toolbox,
        call: Call,
        prefix: &str,
    ) -> Result<Value, String> {
        let step = self.begin(&format!("{prefix}{}", call.name)).await?;
        self.detail(crate::detail::Kind::Call(step.index), &call.arguments)
            .await?;
        let args = serde_json::from_str(&call.arguments).map_err(|_| "Invalid tool arguments")?;
        let result = tools.execute(&call.name, args).await;
        Ok(tool_message(&call.id, self.finish(step, result).await?))
    }
}

impl Remote {
    async fn delegate(
        &self,
        mut tools: Toolbox,
        arguments: &str,
        progress: &Progress,
        index: usize,
    ) -> anyhow::Result<String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            agent: Option<String>,
            task: String,
        }
        let args: Args = serde_json::from_str(arguments)
            .context("expected a subagent task and optional agent name")?;
        ensure!(
            !args.task.trim().is_empty() && args.task.len() <= 8192,
            "subagent task must be 1 to 8192 bytes"
        );
        let name = args.agent.as_deref().unwrap_or("default");
        let role = match name {
            "default" => "Investigate the assigned question and report concise evidence.",
            _ => tools
                .catalog
                .agents
                .get(name)
                .context("unknown agent profile")?
                .body
                .as_str(),
        };
        let system = format!(
            "{}\nYou are a read-only subagent. Do not delegate. Return your findings to the main agent.\n{role}",
            tools.instructions().unwrap_or_default()
        );
        let mut history = vec![
            json!({"role":"system","content":system}),
            json!({"role":"user","content":args.task}),
        ];
        let mut budget = MAX_OUTPUT / 2;
        let mut seen = HashSet::new();
        for _ in 0..8 {
            let response = self
                .request(&history, &tools.definitions, None, &mut budget)
                .await
                .map_err(anyhow::Error::msg)?;
            if response.calls.is_empty() {
                return Ok(response.assistant["content"]
                    .as_str()
                    .context("no subagent reply")?
                    .to_owned());
            }
            history.push(response.assistant);
            for call in response.calls {
                ensure!(seen.insert(call.id.clone()), "duplicate subagent call");
                let msg = progress
                    .execute(&mut tools, call, &format!("agent{index}/"))
                    .await
                    .map_err(anyhow::Error::msg)?;
                history.push(msg);
            }
        }
        anyhow::bail!("Subagent round limit reached")
    }
}
