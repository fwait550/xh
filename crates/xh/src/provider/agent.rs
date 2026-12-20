//! One turn keeps its private tool traffic in memory. The session actor
//! acknowledges each start on disk before this worker can run its effect.
mod children;
mod mail;
mod steer;
use super::{Output, Remote, chat::Destination, magpie, wire::Call};
use crate::{
    detail::{Kind, Preview},
    protocol::{AgentStep, ImageData, Status, ToolStatus, ToolStep, Turn, Workspace},
    tools::{ToolOutput, Toolbox},
};
use anyhow::{Context, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};
use tokio::sync::{Mutex, mpsc, oneshot};

const ANSWER_FIRST: &str = "The user sent a message. Answer the user in text first, then continue the original task or wait again if needed. The child is still running.";
const MAX_OUTPUT: usize = 64 * 1024;

pub(super) fn messages(
    previous: &[Turn],
    current: &Turn,
    details: &crate::detail::Details,
    summary: Option<&str>,
    images: &[ImageData],
) -> Vec<Value> {
    let mut budget = crate::compaction::HISTORY_BYTES.saturating_sub(current.prompt.len());
    let mut summary_message = None;
    if let Some(summary) = summary {
        let mut content = crate::compaction::summary_message(summary);
        if content.len() > budget {
            content.truncate(content.floor_char_boundary(budget));
        }
        budget -= content.len();
        summary_message = Some(json!({"role":"assistant","content":content}));
    }
    let current_message = if images.is_empty() {
        json!({"role":"user","content":current.prompt})
    } else {
        let mut content = vec![json!({"type":"text","text":current.prompt})];
        for image in images {
            content.push(json!({
                "type":"image_url",
                "image_url":{"url":image.data_url()}
            }));
        }
        json!({"role":"user","content":content})
    };
    let mut messages = vec![current_message];
    for turn in previous
        .iter()
        .rev()
        .filter(|t| t.status == Status::Completed)
    {
        // A branch can end on a tool. Include just that result when it is
        // still in memory. Never send later calls or repeat the action.
        let mut output = std::borrow::Cow::Borrowed(turn.output.as_str());
        if let Some(crate::protocol::Boundary::Through(_)) = turn.boundary
            && let Some(step) = turn.tools.last()
        {
            let result = details
                .rows
                .iter()
                .rfind(|d| d.turn == turn.id && d.kind == crate::detail::Kind::Result(step.index))
                .map_or("Result no longer in memory.", |d| d.text.as_str());
            output = std::borrow::Cow::Owned(format!(
                "{}\n[Selected tool: {step}. Untrusted tool output follows.]\n{result}",
                turn.output
            ));
        }
        let Some(left) = budget.checked_sub(
            turn.prompt.len()
                + output.len()
                + turn.guidance.iter().map(|g| g.prompt.len()).sum::<usize>(),
        ) else {
            break;
        };
        budget = left;
        let mut end = output.len();
        for input in turn.guidance.iter().rev() {
            if let Some(part) = output.get(input.at.offset..end) {
                if !part.is_empty() {
                    messages.push(json!({"role":"assistant","content":part}));
                }
                messages.push(json!({"role":"user","content":input.prompt}));
                end = input.at.offset;
            }
        }
        if end > 0 {
            messages.push(json!({"role":"assistant","content":&output[..end]}));
        }
        messages.push(json!({"role":"user","content":turn.prompt}));
    }
    messages.reverse();
    if let Some(summary) = summary_message {
        messages.insert(0, summary);
    }
    messages
}

#[derive(Clone)]
struct Progress {
    sink: Sink,
    next: Arc<Mutex<usize>>,
}

#[derive(Clone)]
enum Sink {
    Main(mpsc::Sender<Output>),
    Worker(Option<Arc<crate::store::feed::Run>>),
}

impl Progress {
    fn worker(view: Option<Arc<crate::store::feed::Run>>) -> Self {
        Self {
            sink: Sink::Worker(view),
            next: Arc::default(),
        }
    }
    async fn call_detail(&self, index: usize, text: &str) -> Result<(), String> {
        self.detail(Kind::Call(index), text, None).await
    }
    async fn detail(&self, kind: Kind, text: &str, meta: Option<Preview>) -> Result<(), String> {
        let mut preview = text[..text.floor_char_boundary(64 * 1024)].to_owned();
        if preview.len() < text.len() {
            preview.push_str("\n[truncated]");
        }
        match &self.sink {
            Sink::Main(tx) => tx
                .send(Output::Detail(kind, preview, meta))
                .await
                .map_err(|_| "Session closed".into()),
            Sink::Worker(view) => {
                if let Some(run) = view {
                    run.detail(kind, &preview, meta);
                }
                Ok(())
            }
        }
    }
    async fn record(&self, step: ToolStep) -> Result<(), String> {
        match &self.sink {
            Sink::Main(tx) => {
                let (committed, rx) = oneshot::channel();
                tx.send(Output::Tool { step, committed })
                    .await
                    .map_err(|_| "Session closed")?;
                rx.await
                    .map_err(|_| "Tool step was not committed".to_owned())
            }
            // Only the delegation itself belongs to the parent's history. All
            // tools inside a read-only investigation belong to that worker.
            Sink::Worker(view) => {
                if let Some(run) = view {
                    run.tool(&step);
                }
                Ok(())
            }
        }
    }

    async fn begin(&self, name: &str, agent: Option<AgentStep>) -> Result<ToolStep, String> {
        let mut next = self.next.lock().await;
        let step = ToolStep {
            agent,
            at: Default::default(),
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
        preview: Option<Preview>,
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
        self.detail(Kind::Result(index), &content, preview).await?;
        Ok(content)
    }
}

impl Remote {
    pub(super) async fn complete(
        &self,
        mut history: Vec<Value>,
        workspace: Option<Workspace>,
        roster: crate::store::roster::Roster,
        tx: &mpsc::Sender<Output>,
        mut updates: tokio::sync::watch::Receiver<bool>,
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
        let mut tools = Toolbox::open(
            workspace,
            &self.profile,
            self.models.iter().any(|m| m.id == magpie::MODEL),
        )
        .await
        .map_err(|e| e.to_string())?;
        let progress = Progress {
            sink: Sink::Main(tx.clone()),
            next: Arc::default(),
        };
        let mut children = children::Children::new(roster, self, &progress, updates.clone());
        let mut instructions = tools.instructions();
        match command {
            "/skill" => {
                let doc = tools
                    .catalog
                    .skills
                    .get(name)
                    .ok_or("unknown skill, run 'xh skills' and enable tools")?;
                let step = progress.begin("read", None).await?;
                progress
                    .call_detail(step.index, &json!({"skill":name}).to_string())
                    .await?;
                let body = progress
                    .finish(
                        step,
                        Ok(doc.body.clone()),
                        Some(Preview::Skill {
                            description: doc.description.clone(),
                        }),
                    )
                    .await?;
                instructions
                    .get_or_insert_default()
                    .push_str(&format!("\n\nRequested skill {name}\n{body}"));
            }
            "/agent" => {
                if name.is_empty() || task.is_empty() {
                    return Err("usage: /agent NAME TASK".into());
                }
                let step = progress.begin("read", Some(AgentStep::Delegate)).await?;
                progress
                    .call_detail(
                        step.index,
                        &json!({"agent":{"action":"message","name":name,"message":task}})
                            .to_string(),
                    )
                    .await?;
                match children.direct(&tools, name, task).await {
                    Ok(None) => {
                        let note = format!(
                            "Agent {name} is still working. Its report will arrive automatically. Answer the user first."
                        );
                        progress.finish(step, Ok(note.clone()), None).await?;
                        history.push(json!({"role":"assistant","content":note}));
                    }
                    result => {
                        let failed = result.is_err();
                        let content = progress
                            .finish(step, result.map(Option::unwrap_or_default), None)
                            .await?;
                        if failed {
                            return Err(content);
                        }
                        return tx
                            .send(Output::Text(content))
                            .await
                            .map_err(|_| "Session closed".into());
                    }
                }
            }
            _ => (),
        }
        if let Some(prompt) = instructions {
            history.insert(0, json!({"role":"system","content":prompt}));
        }
        let mut remaining = MAX_OUTPUT;
        let mut seen = HashSet::new();
        let mut written = 0;
        let mut answer_first = false;
        loop {
            // A model request can be interrupted safely before any of its
            // proposed tools are admitted. An executing tool always finishes.
            let reply = {
                let request = self.request(
                    &history,
                    &tools.definitions,
                    Destination::Parent(tx),
                    &mut remaining,
                );
                tokio::pin!(request);
                loop {
                    tokio::select! {biased;
                        _=async {let _=updates.wait_for(|ready|*ready).await;}=>{
                            let (reply,rx)=oneshot::channel();
                            tx.send(Output::TakeInput(reply)).await.map_err(|_|"Session closed")?;
                            let (inputs,output)=rx.await.map_err(|_|"Input handoff interrupted")??;
                            if !inputs.is_empty(){break Err((inputs,output));}
                        }
                        response=&mut request=>break Ok(response?),
                    }
                }
            };
            let reply = match reply {
                Ok(reply) => reply,
                Err((inputs, output)) => {
                    let partial = output.get(written..).ok_or("invalid output boundary")?;
                    if !partial.is_empty() {
                        let used = serde_json::to_vec(partial)
                            .map_err(|_| "invalid output")?
                            .len()
                            - 2;
                        remaining = remaining
                            .checked_sub(used)
                            .ok_or("Model output limit reached")?;
                        history.push(json!({"role":"assistant","content":partial}));
                    }
                    written = output.len();
                    for input in inputs {
                        history.push(json!({"role":"user","content":input.prompt}));
                    }
                    answer_first = true;
                    continue;
                }
            };
            let visible = reply.assistant["content"].as_str().unwrap_or_default();
            written += visible.len();
            children.answer_first = answer_first && visible.trim().is_empty();
            answer_first = false;
            tx.send(Output::Usage(reply.context_tokens))
                .await
                .map_err(|_| "Session closed")?;
            let idle = reply.calls.is_empty();
            if reply.calls.iter().any(|c| !seen.insert(c.id.clone())) {
                return Err("Duplicate tool call ID".into());
            }
            history.push(reply.assistant);
            let mut images = vec![];
            let mut calls = reply.calls.into_iter().peekable();
            while let Some(call) = calls.next() {
                if *updates.borrow() {
                    history.push(tool_message(
                        &call.id,
                        "Not started. The user sent an update. Reconsider after reading it.".into(),
                    ));
                    continue;
                }
                if call.name == "shell" {
                    history.push(children.shell(&tools, call).await?);
                } else if tools.delegate && is_agent_call(&call) {
                    let mut group = vec![call];
                    while let Some(next) = calls.next_if(is_agent_call) {
                        group.push(next);
                    }
                    children.dispatch(&tools, group, &mut history).await?;
                } else {
                    history.push(progress.execute(&mut tools, call, &mut images).await?);
                }
            }
            attach_images(&mut history, images);
            let reports = children.reports(idle, &mut history).await?;
            if idle {
                if !reports {
                    return Ok(());
                }
                if *updates.borrow() {
                    continue;
                }
                written += 1;
                remaining = remaining
                    .checked_sub(2)
                    .ok_or("Model output limit reached")?;
                tx.send(Output::Text("\n".into()))
                    .await
                    .map_err(|_| "Session closed")?;
            }
        }
    }
}

fn is_agent_call(call: &Call) -> bool {
    call.name == "read"
        && serde_json::from_str::<Value>(&call.arguments)
            .ok()
            .is_some_and(|v| {
                v.get("agent").is_some() && v.as_object().is_some_and(|o| o.len() == 1)
            })
}

// OpenAI-compatible chat servers require a contiguous block of tool replies.
// Supply the image parts immediately after the last response in the batch.
fn attach_images(history: &mut Vec<Value>, images: Vec<Value>) {
    if !images.is_empty() {
        history.push(json!({"role":"user","content":images}));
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
        images: &mut Vec<Value>,
    ) -> Result<Value, String> {
        let step = self.begin(&call.name, None).await?;
        self.call_detail(step.index, &call.arguments).await?;
        let args = serde_json::from_str(&call.arguments).map_err(|_| "Invalid tool arguments")?;
        let mut preview = None;
        let result = tools
            .execute(&call.name, args)
            .await
            .map(|output| match output {
                ToolOutput::Text(text) => text,
                ToolOutput::Annotated(text, meta) => {
                    preview = Some(meta);
                    text
                }
                ToolOutput::Image {
                    mime,
                    bytes,
                    raster,
                } => {
                    preview = Some(Preview::Image {
                        raster,
                        mime: mime.into(),
                        bytes: bytes.len(),
                    });
                    let label = format!(
                        "Image from tool {} ({mime}, {} bytes)",
                        call.id,
                        bytes.len()
                    );
                    images.push(json!({"type":"text","text":label}));
                    let url = format!("data:{mime};base64,{}", BASE64_STANDARD.encode(bytes));
                    images.push(json!({"type":"image_url","image_url":{"url":url}}));
                    label
                }
            });
        Ok(tool_message(
            &call.id,
            self.finish(step, result, preview).await?,
        ))
    }
}

struct ChildRuntime {
    view: Option<Arc<crate::store::feed::Run>>,
    mail: mail::ChildMail,
    steer: Option<steer::ChildSteer>,
}

impl Remote {
    async fn delegate(
        &self,
        mut tools: Toolbox,
        name: &str,
        previous: &[(String, String)],
        task: &str,
        runtime: ChildRuntime,
    ) -> anyhow::Result<String> {
        let ChildRuntime {
            view,
            mail,
            mut steer,
        } = runtime;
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
            "{}\nYou are a read-only subagent. Do not delegate. Return your findings to the main agent.\nTo message the main agent, use read with an agent message addressed to parent. progress updates only your view; findings, blockers and questions reach the main agent, and a question waits for its reply.\n{role}",
            tools.instructions().unwrap_or_default()
        );
        let mut history = vec![json!({"role":"system","content":system})];
        for (question, answer) in previous {
            history.push(json!({"role":"user","content":question}));
            history.push(json!({"role":"assistant","content":answer}));
        }
        history.push(json!({"role":"user","content":task}));
        let progress = Progress::worker(view.clone());
        let mut budget = MAX_OUTPUT / 2;
        let mut seen = HashSet::new();
        loop {
            if let Some(steer) = steer.as_mut() {
                append_steer(&mut history, steer.take());
            }
            let response = self
                .request(
                    &history,
                    &tools.definitions,
                    Destination::Child(view.as_deref()),
                    &mut budget,
                )
                .await
                .map_err(anyhow::Error::msg)?;
            if let Some(run) = &view {
                run.usage(response.context_tokens);
            }
            if response.calls.is_empty() {
                if let Some(steer) = steer.as_mut()
                    && let Some(messages) = steer.finish_or_take()
                {
                    history.push(response.assistant);
                    append_steer(&mut history, messages);
                    continue;
                }
                return Ok(response.assistant["content"]
                    .as_str()
                    .context("no subagent reply")?
                    .to_owned());
            }
            history.push(response.assistant);
            let mut images = vec![];
            for call in response.calls {
                ensure!(seen.insert(call.id.clone()), "duplicate subagent call");
                let msg = if is_agent_call(&call) {
                    progress
                        .mail(&mail, call)
                        .await
                        .map_err(anyhow::Error::msg)?
                } else {
                    progress
                        .execute(&mut tools, call, &mut images)
                        .await
                        .map_err(anyhow::Error::msg)?
                };
                history.push(msg);
            }
            attach_images(&mut history, images);
        }
    }
}

fn append_steer(history: &mut Vec<Value>, messages: Vec<String>) {
    for message in messages {
        history.push(json!({"role":"user","content": steer::text(&message)}));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MailRequest {
    action: String,
    name: String,
    kind: mail::Kind,
    message: String,
}

impl Progress {
    async fn mail(&self, mail: &mail::ChildMail, call: Call) -> Result<Value, String> {
        let step = self.begin(&call.name, None).await?;
        self.call_detail(step.index, &call.arguments).await?;
        let result = async {
            let mut value: Value = serde_json::from_str(&call.arguments)
                .context("invalid subagent message arguments")?;
            let request: MailRequest = serde_json::from_value(value["agent"].take())
                .context("invalid subagent message arguments")?;
            ensure!(
                request.action == "message",
                "subagent can only use action message"
            );
            ensure!(
                request.name == "parent",
                "messages can only be sent to parent"
            );
            if let Sink::Worker(Some(view)) = &self.sink
                && !request.message.trim().is_empty()
                && request.message.len() <= mail::MAX_MESSAGE
            {
                view.update_progress(|p| {
                    p.note = crate::store::feed::summarize_task(&request.message);
                    p.kind = Some(request.kind.label().into());
                    if request.kind.waits_for_reply() {
                        p.phase = crate::protocol::AgentPhase::WaitingForReply;
                    }
                });
            }
            match mail.send(request.kind, &request.message).await? {
                mail::Sent::Progress => Ok("Progress recorded.".into()),
                mail::Sent::Notice(kind) => Ok(format!("Sent {} to parent.", kind.label())),
                mail::Sent::Reply(reply) => Ok(mail::reply_text(&reply)),
            }
        }
        .await;
        let content = self.finish(step, result, None).await?;
        Ok(tool_message(&call.id, content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(id: &str, prompt: &str, output: &str, status: Status) -> Turn {
        Turn {
            guidance: vec![],
            context_tokens: None,
            boundary: None,
            choice: None,
            id: id.into(),
            prompt: prompt.into(),
            output: output.into(),
            status,
            tools: vec![],
            error: None,
        }
    }

    #[test]
    fn messages_attach_images_only_to_the_current_user_turn() {
        let image = ImageData::from_bytes(b"\x89PNG\r\n\x1a\nfixture").unwrap();
        let previous = vec![turn("old", "[Image #1] old", "answer", Status::Completed)];
        let current = turn("new", "[Image #1] new", "", Status::Running);
        let details = crate::detail::Details::default();
        let history = messages(
            &previous,
            &current,
            &details,
            None,
            std::slice::from_ref(&image),
        );
        let last = history.last().unwrap();
        assert_eq!(last["role"], "user");
        let content = last["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "[Image #1] new");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], image.data_url());
        let old = history
            .iter()
            .find(|message| message["content"] == "[Image #1] old")
            .unwrap();
        assert!(old["content"].is_string());
        assert!(
            !serde_json::to_string(&history[..history.len() - 1])
                .unwrap()
                .contains("image_url")
        );
        let text_only = messages(&previous, &current, &details, None, &[]);
        assert!(text_only.last().unwrap()["content"].is_string());
    }
}
