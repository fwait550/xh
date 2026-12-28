//! One turn keeps its private tool traffic in memory. The session actor
//! acknowledges each start on disk before this worker can run its effect.
mod children;
mod handoff;
mod mail;
mod projection;
mod rolling;
mod steer;
use super::{
    DirectAgent, DirectOutcome, Output, Remote, SteeredInput,
    message::{Call, Message, Part},
    transport::Destination,
};
use crate::{
    detail::{Kind, Preview},
    metrics::{Meter, ToolGuard},
    protocol::{AgentStep, ImageData, Status, ToolStatus, ToolStep, Turn, Workspace},
    store::execution::{
        LiveExecution, Producer, RecordedTool, TurnExecution, append_incomplete_note,
    },
    tools::{ToolOutput, Toolbox},
};
use anyhow::{Context, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use handoff::Handoff;
pub(crate) use projection::{
    compact_call, ensure_not_compacted_placeholder, is_compacted_placeholder,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{Mutex, mpsc, oneshot};

const ANSWER_FIRST: &str = "The user sent a message. Answer the user in text first, then continue the original task or wait again if needed. The child is still running.";
const MAX_OUTPUT: usize = 64 * 1024;

fn parse_skill_command(prompt: &str) -> Option<&str> {
    let trimmed = crate::protocol::strip_leading_image_labels(prompt).trim_start();
    let rest = trimmed.strip_prefix("/skill")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.split_whitespace().next().unwrap_or(""))
}

fn fallback_turn_messages(
    turn: &Turn,
    details: &crate::detail::Details,
    messages: &mut Vec<Message>,
) {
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
    let start = messages.len();
    let mut end = output.len();
    for input in turn.guidance.iter().rev() {
        if let Some(part) = output.get(input.at.offset..end) {
            if !part.is_empty() {
                messages.push(Message::assistant(part));
            }
            messages.push(Message::user(&input.prompt));
            end = input.at.offset;
        }
    }
    if end > 0 {
        messages.push(Message::assistant(&output[..end]));
    }
    messages.push(Message::user(&turn.prompt));
    messages[start..].reverse();
    append_incomplete_note(messages, turn);
}

pub(super) fn messages(
    previous: &[Turn],
    current: &Turn,
    details: &crate::detail::Details,
    summary: Option<&str>,
    images: &[ImageData],
    target: &Producer,
    executions: &HashMap<String, TurnExecution>,
) -> Vec<Message> {
    let mut messages = Vec::new();
    if let Some(summary) = summary {
        messages.push(Message::assistant(crate::compaction::summary_message(
            summary,
        )));
    }
    for turn in previous.iter().filter(|t| {
        t.status == Status::Completed
            || (matches!(t.status, Status::Cancelled | Status::Interrupted)
                && (executions.contains_key(&t.id) || !t.output.is_empty() || !t.tools.is_empty()))
    }) {
        if let Some(execution) = executions.get(&turn.id) {
            messages.extend(execution.messages(turn, target));
        } else {
            fallback_turn_messages(turn, details, &mut messages);
        }
    }
    let mut content = vec![Part::Text(current.prompt.clone())];
    content.extend(images.iter().map(|image| Part::Image {
        mime: image.mime.clone(),
        data: image.data.clone(),
    }));
    messages.push(Message::User(content));
    messages
}

#[derive(Clone)]
pub(super) struct Progress {
    sink: Sink,
    next: Arc<Mutex<usize>>,
    meter: Meter,
    notes: Handoff,
}

// Local to one agent invocation. Rolling the history must not replenish either limit.
struct ReplyBudget {
    output: usize,
    corrections: u8,
}

impl ReplyBudget {
    fn new(output: usize) -> Self {
        Self {
            output,
            corrections: 0,
        }
    }

    fn consume(&mut self, bytes: usize) -> Result<(), &'static str> {
        self.output = self
            .output
            .checked_sub(bytes)
            .ok_or("Model output limit reached")?;
        Ok(())
    }
}

struct RunningTool {
    step: ToolStep,
    guard: ToolGuard,
}

impl RunningTool {
    fn index(&self) -> usize {
        self.step.index
    }
}

#[derive(Clone)]
enum Sink {
    Main(mpsc::Sender<Output>),
    Worker(Option<Arc<crate::store::feed::Run>>),
}

impl Progress {
    pub(super) fn parent(tx: mpsc::Sender<Output>, meter: Meter) -> Self {
        Self {
            sink: Sink::Main(tx),
            next: Arc::default(),
            meter,
            notes: Handoff::default(),
        }
    }

    fn worker(view: Option<Arc<crate::store::feed::Run>>, meter: Meter, notes: Handoff) -> Self {
        Self {
            sink: Sink::Worker(view),
            next: Arc::default(),
            meter,
            notes,
        }
    }

    async fn request(
        &self,
        remote: &Remote,
        history: &mut Vec<Message>,
        tools: &Toolbox,
        destination: Destination<'_>,
        budget: &mut ReplyBudget,
        projection: &mut projection::Projection,
    ) -> Result<super::stream::Completion, String> {
        let mut invalid = false;
        let result = remote
            .request_once(
                history,
                &tools.definitions,
                destination,
                &mut budget.output,
                Some(&self.meter),
                Some(&mut invalid),
            )
            .await;
        // One regeneration per invalid batch. Only a later request after a
        // successful reply can spend the second allowance for this agent.
        if !invalid || budget.corrections >= 2 || self.meter.remaining() == Some(0) {
            return result;
        }
        budget.corrections += 1;
        projection.break_reuse_chain();
        history.push(Message::user(concat!(
            "[xh tool correction] No calls in that batch ran. Regenerate only the needed calls. ",
            "Each tool's arguments must be one JSON object. Split large edits if needed."
        )));
        remote
            .request(
                history,
                &tools.definitions,
                destination,
                &mut budget.output,
                Some(&self.meter),
            )
            .await
    }

    fn prepare_request(&self, history: &mut Vec<Message>, projection: &mut projection::Projection) {
        let (bytes, duplicates) = projection.compact(history);
        if bytes != 0 {
            self.meter.compact(bytes, duplicates);
        }
        // Keep the system prompt stable even when workers share a small budget.
        if let Some(left @ 1..=4) = self.meter.remaining() {
            let reminder = if left == 1 {
                "Last shared model request. Give a final answer now. State any remaining work and do not start new tools.".to_owned()
            } else {
                format!(
                    "At most {left} requests remain including this one and all workers. Finish outstanding work and reserve a request for the final answer."
                )
            };
            history.push(Message::user(format!("[xh request budget] {reminder}")));
        }
    }

    fn instructions(&self, system: &mut String) {
        if let Some(left) = self.meter.remaining() {
            system.push_str(&format!("\nShared model request allowance at task start: {left}, including all workers. Batch independent tools, reuse recent results and reserve a request for the final answer."));
        }
    }
    async fn call_detail(&self, index: usize, text: &str) -> Result<(), String> {
        self.detail(Kind::Call(index), text, None).await
    }
    async fn detail(&self, kind: Kind, text: &str, meta: Option<Preview>) -> Result<(), String> {
        // The UI and a selected tool boundary need the original result even
        // after older copies in the model's request history have been shortened.
        let preview = if matches!(&kind, Kind::Result(_)) {
            text.to_owned()
        } else {
            let mut preview = text[..text.floor_char_boundary(64 * 1024)].to_owned();
            if preview.len() < text.len() {
                preview.push_str("\n[truncated]");
            }
            preview
        };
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
            // tools inside a delegated task belong to that worker.
            Sink::Worker(view) => {
                if let Some(run) = view {
                    run.tool(&step);
                }
                Ok(())
            }
        }
    }

    async fn begin(&self, name: &str, agent: Option<AgentStep>) -> Result<RunningTool, String> {
        let mut next = self.next.lock().await;
        let step = ToolStep {
            agent,
            at: Default::default(),
            index: *next,
            name: name.into(),
            status: ToolStatus::Running,
        };
        let guard = self
            .meter
            .tool(matches!(self.sink, Sink::Worker(_)), name)?;
        *next += 1;
        self.record(step.clone()).await?;
        Ok(RunningTool { step, guard })
    }

    async fn finish(
        &self,
        RunningTool { mut step, guard }: RunningTool,
        result: anyhow::Result<String>,
        preview: Option<Preview>,
    ) -> Result<String, String> {
        guard.finish(result.is_ok());
        step.status = if result.is_ok() {
            ToolStatus::Done
        } else {
            ToolStatus::Failed
        };
        let index = step.index;
        self.record(step).await?;
        let content = result.unwrap_or_else(|error| format!("Tool error: {error}"));
        self.detail(Kind::Result(index), &content, preview).await?;
        Ok(content)
    }
}

impl Remote {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn complete(
        self: &Arc<Self>,
        execution: Arc<std::sync::Mutex<LiveExecution>>,
        target_agent: Option<String>,
        mut history: Vec<Message>,
        workspace: Option<Workspace>,
        shell: Option<Arc<crate::tools::shell::Shell>>,
        roster: crate::store::roster::Roster,
        progress: Progress,
        mut updates: tokio::sync::watch::Receiver<bool>,
        direct_rx: mpsc::Receiver<DirectAgent>,
        auto_compact: bool,
    ) -> Result<TurnExecution, String> {
        let prompt = history.last().map(Message::text).unwrap_or_default();
        let mut words = crate::protocol::strip_leading_image_labels(prompt)
            .trim()
            .splitn(2, char::is_whitespace);
        let command = words.next().unwrap_or_default();
        let mut rest = words
            .next()
            .unwrap_or_default()
            .trim()
            .splitn(2, char::is_whitespace);
        let name = rest.next().unwrap_or_default();
        let task = rest.next().unwrap_or_default().trim();
        let mut tools = Toolbox::open(
            workspace,
            shell,
            &self.profile,
            self.metadata().supports_tool_use,
        )
        .await
        .map_err(|e| e.to_string())?;
        let Sink::Main(tx) = &progress.sink else {
            return Err("Missing session output".into());
        };
        let child_scope = tools.child_scope().map_err(|e| e.to_string());
        let mut children = children::Children::new(
            roster,
            self,
            &progress,
            updates.clone(),
            child_scope,
            direct_rx,
        );
        let mut requested_skill = None;
        let mut direct_pending = false;
        let mut direct_written = 0usize;
        let direct_target = if let Some(agent_name) = target_agent.as_deref() {
            let trimmed = prompt.trim();
            if trimmed.is_empty() {
                return Err("prompt cannot be empty".into());
            }
            Some((agent_name, trimmed))
        } else {
            match command {
                "/skill" => {
                    let doc = tools
                        .catalog
                        .skills
                        .get(name)
                        .ok_or("unknown skill, run 'xh skills' and enable tools")?;
                    let step = progress.begin("skill", None).await?;
                    progress
                        .call_detail(step.index(), &json!({"name":name}).to_string())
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
                    requested_skill = Some(format!("\n\nRequested skill {name}\n{body}"));
                    None
                }
                "/agent" => {
                    if name.is_empty() || task.is_empty() {
                        return Err("usage: /agent NAME TASK".into());
                    }
                    Some((name, task))
                }
                _ => None,
            }
        };
        if let Some((name, task)) = direct_target {
            let step = progress
                .begin("subagent", Some(AgentStep::Delegate))
                .await?;
            progress
                .call_detail(
                    step.index(),
                    &json!({"action":"message","name":name,"message":task}).to_string(),
                )
                .await?;
            match children.direct(&tools, name, task).await {
                Ok(None) => {
                    let note = format!(
                        "Agent {name} is still working. Its report will arrive automatically. Answer the user first."
                    );
                    progress.finish(step, Ok(note.clone()), None).await?;
                    execution
                        .lock()
                        .unwrap()
                        .push_assistant_text(note.clone(), 0);
                    history.push(Message::assistant(note));
                }
                result => {
                    let failed = result.is_err();
                    let content = progress
                        .finish(step, result.map(Option::unwrap_or_default), None)
                        .await?;
                    if failed {
                        return Err(content);
                    }
                    let offset_end = content.len();
                    execution
                        .lock()
                        .unwrap()
                        .push_assistant_text(content.clone(), offset_end);
                    tx.send(Output::Text(content.clone()))
                        .await
                        .map_err(|_| "Session closed")?;
                    if children.try_finish_idle() {
                        return Ok(execution.lock().unwrap().clone_completed());
                    }
                    history.push(Message::assistant(content));
                    direct_pending = true;
                    direct_written = offset_end;
                }
            }
        }
        // A direct /agent request only needs the worker's allowed servers.
        tools.activate(None).await.map_err(|e| e.to_string())?;
        let mut instructions = tools.instructions();
        if let Some(body) = requested_skill {
            instructions.get_or_insert_default().push_str(&body);
        }
        progress.instructions(instructions.get_or_insert_default());
        if let Some(prompt) = instructions.filter(|prompt| !prompt.is_empty()) {
            history.insert(0, Message::System(prompt));
        }
        if tools.delegate {
            children
                .recover(&tools, &mut history)
                .await
                .map_err(|e| e.to_string())?;
        }
        let mut budget = ReplyBudget::new(MAX_OUTPUT);
        let mut seen = HashSet::new();
        let window = self.metadata().context_window;
        let mut projection = projection::Projection::resume(window, &mut history);
        let mut rolling = rolling::Rolling::new(history.len(), window.filter(|_| auto_compact));
        let mut written = direct_written;
        let mut answer_first = false;
        if direct_pending {
            let (reports, arrived) = children.reports(true, &mut history).await?;
            for text in arrived {
                execution.lock().unwrap().push_user(text, written, None);
            }
            if !reports {
                return Ok(execution.lock().unwrap().clone_completed());
            }
            if !*updates.borrow() {
                written += 1;
                budget.consume(2)?;
                tx.send(Output::Text("\n".into()))
                    .await
                    .map_err(|_| "Session closed")?;
            }
        }
        loop {
            // A model request can be interrupted safely before any of its
            // proposed tools are admitted. An executing tool always finishes.
            let reply = {
                progress.prepare_request(&mut history, &mut projection);
                if !*updates.borrow() {
                    rolling
                        .compact(self, &progress, &mut history, &mut projection)
                        .await?;
                }
                let request = progress.request(
                    self,
                    &mut history,
                    &tools,
                    Destination::Parent(tx),
                    &mut budget,
                    &mut projection,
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
                    projection.break_reuse_chain();
                    let partial = output.get(written..).ok_or("invalid output boundary")?;
                    if !partial.is_empty() {
                        let used = serde_json::to_vec(partial)
                            .map_err(|_| "invalid output")?
                            .len()
                            - 2;
                        budget.consume(used)?;
                        execution
                            .lock()
                            .unwrap()
                            .push_assistant_text(partial.to_owned(), output.len());
                        history.push(Message::assistant(partial));
                    }
                    written = output.len();
                    for SteeredInput {
                        guidance: input,
                        images,
                    } in inputs
                    {
                        execution.lock().unwrap().push_user(
                            input.prompt.clone(),
                            input.at.offset,
                            Some(input.id),
                        );
                        let mut message_text = input.prompt;
                        if let Some(skill_name) =
                            parse_skill_command(&message_text).map(str::to_owned)
                        {
                            let step = progress.begin("skill", None).await?;
                            progress
                                .call_detail(step.index(), &json!({"name": skill_name}).to_string())
                                .await?;
                            if !skill_name.is_empty()
                                && let Some(doc) = tools.catalog.skills.get(&skill_name)
                            {
                                let body = progress
                                    .finish(
                                        step,
                                        Ok(doc.body.clone()),
                                        Some(Preview::Skill {
                                            description: doc.description.clone(),
                                        }),
                                    )
                                    .await?;
                                message_text
                                    .push_str(&format!("\n\nRequested skill {skill_name}\n{body}"));
                            } else {
                                let err = if skill_name.is_empty() {
                                    anyhow::anyhow!("usage: /skill NAME [TASK]")
                                } else {
                                    anyhow::anyhow!(
                                        "unknown skill, run 'xh skills' and enable tools"
                                    )
                                };
                                let note = progress.finish(step, Err(err), None).await?;
                                message_text.push_str(&format!("\n\n{note}"));
                            }
                        }
                        if images.is_empty() {
                            history.push(Message::user(message_text));
                        } else {
                            let mut content = vec![Part::Text(message_text)];
                            content.extend(images.into_iter().map(|image| Part::Image {
                                mime: image.mime,
                                data: image.data,
                            }));
                            history.push(Message::User(content));
                        }
                    }
                    answer_first = true;
                    continue;
                }
            };
            let visible = reply.assistant.text().to_owned();
            written += visible.len();
            let round_offset_end = written;
            let round_replay = match &reply.assistant {
                Message::Assistant { replay, .. } => replay.clone(),
                _ => None,
            };
            children.answer_first = answer_first && visible.trim().is_empty();
            answer_first = false;
            projection.observe_reply(&reply, &progress.meter);
            tx.send(Output::Usage(reply.context_tokens))
                .await
                .map_err(|_| "Session closed")?;
            let idle = reply.calls.is_empty();
            if reply.calls.iter().any(|c| !seen.insert(c.id.clone())) {
                return Err("Duplicate tool call ID".into());
            }
            let batch_start = history.len();
            history.push(reply.assistant);
            let mut images = vec![];
            execution
                .lock()
                .unwrap()
                .begin_round(visible, round_replay, round_offset_end);
            let mut calls = reply.calls.into_iter().peekable();
            while let Some(call) = calls.next() {
                if *updates.borrow() {
                    let message = tool_message(
                        &call,
                        "Not started. The user sent an update. Reconsider after reading it.".into(),
                        true,
                    );
                    execution
                        .lock()
                        .unwrap()
                        .record_tool(record_tool(call, None, &message));
                    history.push(message);
                    continue;
                }
                if call.name == "shell" {
                    let (index, message) = children.shell(&tools, call.clone()).await?;
                    execution
                        .lock()
                        .unwrap()
                        .record_tool(record_tool(call, Some(index), &message));
                    history.push(message);
                } else if tools.delegate && is_agent_call(&call) {
                    let mut group = vec![call];
                    while let Some(next) = calls.next_if(is_agent_call) {
                        group.push(next);
                    }
                    for (call, index, message) in children.dispatch(&tools, group).await? {
                        execution
                            .lock()
                            .unwrap()
                            .record_tool(record_tool(call, index, &message));
                        history.push(message);
                    }
                } else {
                    let (index, message) = progress
                        .execute(&mut tools, call.clone(), &mut images, None)
                        .await?;
                    execution
                        .lock()
                        .unwrap()
                        .record_tool(record_tool(call, Some(index), &message));
                    history.push(message);
                }
            }
            execution.lock().unwrap().finish_round();
            attach_images(&mut history, images);
            if !idle {
                rolling.finished(
                    batch_start,
                    history.len(),
                    execution.lock().unwrap().completed_len(),
                    reply.context_tokens,
                );
            }
            let (reports, arrived) = children.reports(idle, &mut history).await?;
            for text in arrived {
                execution.lock().unwrap().push_user(text, written, None);
            }
            if idle {
                if !reports {
                    return Ok(execution.lock().unwrap().clone_completed());
                }
                if *updates.borrow() {
                    continue;
                }
                written += 1;
                budget.consume(2)?;
                tx.send(Output::Text("\n".into()))
                    .await
                    .map_err(|_| "Session closed")?;
            }
        }
    }
}

fn record_tool(call: Call, step_index: Option<usize>, message: &Message) -> RecordedTool {
    let (content, is_error) = match message {
        Message::Tool {
            content, is_error, ..
        } => (content.clone(), *is_error),
        _ => (String::new(), true),
    };
    RecordedTool {
        call,
        step_index,
        content,
        is_error,
    }
}

fn is_agent_call(call: &Call) -> bool {
    call.name == "subagent"
}

// Keep the tool result batch contiguous before appending image parts.
fn attach_images(history: &mut Vec<Message>, images: Vec<Part>) {
    if !images.is_empty() {
        history.push(Message::User(images));
    }
}

fn tool_message(call: &Call, content: String, is_error: bool) -> Message {
    Message::Tool {
        id: call.id.clone(),
        name: call.name.clone(),
        is_error,
        content,
    }
}

impl Progress {
    async fn finish_call(
        &self,
        call: &Call,
        step: RunningTool,
        result: anyhow::Result<String>,
        preview: Option<Preview>,
    ) -> Result<(usize, Message), String> {
        let index = step.index();
        let failed = result.is_err();
        let content = self.finish(step, result, preview).await?;
        Ok((index, tool_message(call, content, failed)))
    }

    async fn execute(
        &self,
        tools: &mut Toolbox,
        call: Call,
        images: &mut Vec<Part>,
        worker: Option<&ChildRuntime>,
    ) -> Result<(usize, Message), String> {
        let step = self.begin(&call.name, None).await?;
        self.call_detail(step.index(), &call.arguments).await?;
        let args = serde_json::from_str(&call.arguments).map_err(|_| "Invalid tool arguments")?;
        let mut preview = None;
        let result = async {
            if let Some(worker) = worker
                && tools.enabled(&call.name)
            {
                worker.authorize(&call).await?;
            }
            let note = self
                .notes
                .observe(&call.name, &args, tools.workspace_root());
            let result = if let Some(worker) = worker {
                tools
                    .execute_for_worker(&call.name, args, worker.view.clone())
                    .await
            } else {
                tools.execute(&call.name, args).await
            };
            if tools.enabled(&call.name) {
                note.finish(result.is_ok());
            }
            result
        }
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
                images.push(Part::Text(label.clone()));
                images.push(Part::Image {
                    mime: mime.into(),
                    data: BASE64_STANDARD.encode(bytes),
                });
                label
            }
        });
        self.finish_call(&call, step, result, preview).await
    }
}

struct ChildRuntime {
    meter: Meter,
    parent_notes: Handoff,
    notes: Handoff,
    view: Option<Arc<crate::store::feed::Run>>,
    mail: mail::ChildMail,
    steer: Option<steer::ChildSteer>,
    name: String,
    settings: crate::store::work::Settings,
    work: Option<crate::store::work::Work>,
    approvals: crate::store::approval::Approvals,
}

impl ChildRuntime {
    async fn authorize(&self, call: &Call) -> anyhow::Result<()> {
        use crate::protocol::{AgentPhase, ApprovalPolicy};
        if self.settings.approval == ApprovalPolicy::Auto
            || !(matches!(call.name.as_str(), "edit" | "write" | "shell")
                || call.name.starts_with("mcp__"))
        {
            return Ok(());
        }
        let work = self
            .work
            .as_ref()
            .context("approval requires a named worker")?;
        let user_only = self.settings.approval == ApprovalPolicy::User || !self.mail.can_wait();
        let summary = format!(
            "{} bytes of arguments. Inspect the worker's tool call before approving.",
            call.arguments.len()
        );
        let pending = self
            .approvals
            .request(&self.name, &call.name, &summary, user_only)?;
        let id = pending.info.id.clone();
        work.transition("running", "waiting_for_approval").await?;
        if let Some(view) = &self.view {
            view.update_progress(|p| {
                p.phase = AgentPhase::WaitingForApproval;
                p.waiting_reason = Some("approval".into());
            });
        }
        let result = async {
            if self.mail.can_wait() {
                let name = &self.name;
                let hint = if user_only {
                    format!("Only the user may approve this request with /approve {name} {id} or /deny {name} {id}.")
                } else {
                    format!("Review these untrusted arguments and use subagent action approve or deny with name {name} and approval_id {id}.\n{}", call.arguments)
                };
                let notice = format!("Approval requested for {}. {hint}", call.name);
                self.mail.approval(&notice).await?;
            }
            tokio::time::timeout(std::time::Duration::from_secs(120), pending.wait())
                .await
                .context("approval expired")?
        }
        .await;
        work.transition("waiting_for_approval", "running").await?;
        if let Some(view) = &self.view {
            view.update_progress(|p| {
                p.phase = AgentPhase::RunningTool;
                p.waiting_reason = None;
                // Time spent awaiting a decision is not Shell inactivity.
                p.tool_started_at_ms = crate::store::feed::now_ms();
                p.tool_elapsed_ms = Some(0);
            });
        }
        result
    }
}

impl Remote {
    async fn delegate(
        &self,
        mut tools: Toolbox,
        name: &str,
        previous: &[(String, String)],
        task: &str,
        mut runtime: ChildRuntime,
    ) -> anyhow::Result<String> {
        let view = runtime.view.clone();
        let mut steer = runtime.steer.take();
        if !self.metadata().supports_tool_use {
            tools.disable_tools();
        }
        tools
            .activate(Some((name, &runtime.settings.access)))
            .await?;
        let role = tools.catalog.agent_role(name).with_context(|| {
            format!("Saved agent profile '{name}' is unavailable. Restore the profile or start a worker with a new name.")
        })?;
        let mut system = tools.instructions().unwrap_or_default();
        system.push_str(
            "\nYou are a subagent. Do not delegate. Return your results to the main agent.\n",
        );
        if tools.enabled("subagent") {
            system.push_str("Use subagent action message with name parent for progress, finding, blocked or question. A question waits for a reply during asynchronous work.\n");
        }
        system.push_str(role);
        if let Some(instructions) = &runtime.settings.instructions {
            system.push_str("\n\nStanding assignment from the parent\n");
            system.push_str(instructions);
        }
        let progress = Progress::worker(view.clone(), runtime.meter.clone(), runtime.notes.clone());
        progress.instructions(&mut system);
        let mut history = vec![Message::System(system)];
        for (question, answer) in previous {
            history.push(Message::user(question));
            history.push(Message::assistant(answer));
        }
        // File locations are past observations, kept out of the trusted system prompt.
        for summary in [
            runtime.notes.summary(&tools, None),
            runtime.parent_notes.summary(&tools, Some(task)),
        ]
        .into_iter()
        .flatten()
        {
            history.push(Message::assistant(summary));
        }
        history.push(Message::user(task));
        let mut projection =
            projection::Projection::resume(self.metadata().context_window, &mut history);
        let mut budget = ReplyBudget::new(MAX_OUTPUT / 2);
        let mut seen = HashSet::new();
        let mut written = 0usize;
        loop {
            if let Some(steer) = steer.as_mut() {
                append_steer(&mut history, steer.take());
            }
            progress.prepare_request(&mut history, &mut projection);
            let reply = {
                let request = progress.request(
                    self,
                    &mut history,
                    &tools,
                    Destination::Child(view.as_deref()),
                    &mut budget,
                    &mut projection,
                );
                tokio::pin!(request);
                loop {
                    tokio::select! {
                        biased;
                        _ = async {
                            match steer.as_mut() {
                                Some(steer) => steer.wait().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            if let Some(s) = steer.as_mut() {
                                let messages = s.take();
                                if !messages.is_empty() {
                                    break Err(messages);
                                }
                            }
                        }
                        response = &mut request => break Ok(response.map_err(anyhow::Error::msg)?),
                    }
                }
            };
            let response = match reply {
                Ok(response) => response,
                Err(messages) => {
                    projection.break_reuse_chain();
                    if let Some(run) = &view {
                        let output = run.output();
                        if let Some(partial) = output.get(written..)
                            && !partial.is_empty()
                        {
                            let used = serde_json::to_vec(partial)
                                .map_err(|_| anyhow::anyhow!("invalid output"))?
                                .len()
                                - 2;
                            budget.consume(used).map_err(anyhow::Error::msg)?;
                            history.push(Message::assistant(partial));
                        }
                        written = output.len();
                    }
                    append_steer(&mut history, messages);
                    continue;
                }
            };
            written = view
                .as_ref()
                .map_or(written + response.assistant.text().len(), |v| {
                    v.output().len()
                });
            projection.observe_reply(&response, &progress.meter);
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
                return Ok(response.assistant.text().to_owned());
            }
            ensure!(
                response
                    .calls
                    .iter()
                    .all(|call| seen.insert(call.id.clone())),
                "duplicate subagent call"
            );
            history.push(response.assistant);
            let mut images = vec![];
            for call in response.calls {
                if steer.as_ref().is_some_and(steer::ChildSteer::has_pending) {
                    history.push(tool_message(
                        &call,
                        "Not started. Received a steering update. Reconsider after reading it."
                            .into(),
                        true,
                    ));
                    continue;
                }
                let msg = if tools.enabled("subagent") && is_agent_call(&call) {
                    progress
                        .mail(&runtime, call)
                        .await
                        .map_err(anyhow::Error::msg)?
                } else {
                    progress
                        .execute(&mut tools, call, &mut images, Some(&runtime))
                        .await
                        .map_err(anyhow::Error::msg)?
                        .1
                };
                history.push(msg);
            }
            attach_images(&mut history, images);
        }
    }
}

fn append_steer(history: &mut Vec<Message>, messages: Vec<steer::SteerMessage>) {
    for message in messages {
        match message {
            steer::SteerMessage::Parent(m) => history.push(Message::user(steer::text(&m))),
            steer::SteerMessage::User(m) => history.push(Message::user(m)),
        }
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
    async fn mail(&self, runtime: &ChildRuntime, call: Call) -> Result<Message, String> {
        let step = self.begin(&call.name, None).await?;
        self.call_detail(step.index(), &call.arguments).await?;
        let result = async {
            let request: MailRequest = serde_json::from_str(&call.arguments)
                .context("invalid subagent message arguments")?;
            ensure!(
                request.action == "message",
                "subagent can only use action message"
            );
            ensure!(
                request.name == "parent",
                "messages can only be sent to parent"
            );
            ensure_not_compacted_placeholder("message", &request.message)?;
            if let Sink::Worker(Some(view)) = &self.sink
                && !request.message.trim().is_empty()
                && request.message.len() <= mail::MAX_MESSAGE
            {
                view.update_progress(|p| {
                    p.note = crate::store::feed::summarize_task(&request.message);
                    p.kind = Some(request.kind.label().into());
                    if request.kind.waits_for_reply() {
                        p.phase = crate::protocol::AgentPhase::WaitingForReply;
                        p.waiting_reason = Some("question".into());
                    }
                });
            }
            let waiting = runtime
                .work
                .as_ref()
                .filter(|_| request.kind.waits_for_reply());
            if let Some(work) = waiting {
                work.transition("running", "waiting_for_reply").await?;
            }
            let sent = runtime.mail.send(request.kind, &request.message).await;
            if let Some(work) = waiting {
                work.transition("waiting_for_reply", "running").await?;
            }
            match sent? {
                mail::Sent::Progress => Ok("Progress recorded.".into()),
                mail::Sent::Notice(kind) => Ok(format!("Sent {} to parent.", kind.label())),
                mail::Sent::Reply(reply) => Ok(mail::reply_text(&reply)),
            }
        }
        .await;
        self.finish_call(&call, step, result, None)
            .await
            .map(|(_, message)| message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Protocol;

    fn producer() -> Producer {
        Producer {
            provider: "test".into(),
            protocol: Protocol::Completion,
            model: "demo".into(),
        }
    }

    fn turn(id: &str, prompt: &str, output: &str, status: Status) -> Turn {
        Turn {
            guidance: vec![],
            context_tokens: None,
            max_requests: None,
            stats: None,
            boundary: None,
            choice: None,
            id: id.into(),
            agent: None,
            prompt: prompt.into(),
            output: output.into(),
            status,
            steering: false,
            tools: vec![],
            error: None,
        }
    }

    #[test]
    fn messages_attach_images_only_to_the_current_user_turn() {
        let image = ImageData::from_bytes(&crate::raster::test_png()).unwrap();
        let previous = vec![turn("old", "[Image #1] old", "answer", Status::Completed)];
        let current = turn("new", "[Image #1] new", "", Status::Running);
        let details = crate::detail::Details::default();
        let target = producer();
        let executions = HashMap::new();
        let history = messages(
            &previous,
            &current,
            &details,
            None,
            std::slice::from_ref(&image),
            &target,
            &executions,
        );
        let Message::User(parts) = history.last().unwrap() else {
            panic!("expected user")
        };
        assert!(
            matches!(parts.as_slice(), [Part::Text(text), Part::Image { mime, data }]
                if text == "[Image #1] new" && *mime == image.mime && *data == image.data)
        );
        assert_eq!(history[0].text(), "[Image #1] old");
        let text_only = messages(
            &previous,
            &current,
            &details,
            None,
            &[],
            &target,
            &executions,
        );
        assert_eq!(text_only.last().unwrap().text(), current.prompt);
    }

    #[test]
    fn messages_use_execution_history_and_fall_back_for_legacy_turns() {
        let target = producer();
        let mut exec = TurnExecution::new(target.clone(), "with tools".into());
        let call = Call {
            id: "c1".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.txt"}"#.into(),
        };
        exec.push_round(
            String::new(),
            Some(json!("thought-1")),
            0,
            vec![RecordedTool {
                call: call.clone(),
                step_index: Some(0),
                content: "alpha".into(),
                is_error: false,
            }],
        );
        exec.push_round("tool answer".into(), None, 11, vec![]);

        let previous = vec![
            turn(
                "legacy",
                "legacy prompt",
                "legacy answer",
                Status::Completed,
            ),
            turn("formal", "with tools", "tool answer", Status::Completed),
        ];
        let current = turn("now", "next question", "", Status::Running);
        let details = crate::detail::Details::default();
        let mut executions = HashMap::new();
        executions.insert("formal".into(), exec);

        let built = messages(
            &previous,
            &current,
            &details,
            Some("prior summary"),
            &[],
            &target,
            &executions,
        );
        assert_eq!(
            built,
            vec![
                Message::assistant(crate::compaction::summary_message("prior summary")),
                Message::user("legacy prompt"),
                Message::assistant("legacy answer"),
                Message::user("with tools"),
                Message::Assistant {
                    text: String::new(),
                    calls: vec![call],
                    replay: Some(json!("thought-1")),
                },
                Message::Tool {
                    id: "c1".into(),
                    name: "read".into(),
                    content: "alpha".into(),
                    is_error: false,
                },
                Message::assistant("tool answer"),
                Message::user("next question"),
            ]
        );
    }

    #[test]
    fn messages_preserve_started_cancelled_and_interrupted_turns_and_skip_unstarted_cancelled() {
        let target = producer();
        let mut cancel_exec = TurnExecution::new(target.clone(), "read project".into());
        let call = Call {
            id: "c-cancel".into(),
            name: "read".into(),
            arguments: r#"{"path":"README.md"}"#.into(),
        };
        cancel_exec.push_round(
            String::new(),
            None,
            0,
            vec![RecordedTool {
                call: call.clone(),
                step_index: Some(0),
                content: "readme".into(),
                is_error: false,
            }],
        );
        let mut int_turn = turn(
            "interrupted",
            "[Image #1] check screenshot",
            "",
            Status::Interrupted,
        );
        int_turn.error = Some("Connection to model provider was interrupted".into());
        let int_exec = TurnExecution::new(target.clone(), int_turn.prompt.clone());

        let previous = vec![
            turn("unstarted-cancel", "never ran", "", Status::Cancelled),
            turn("started-cancel", "read project", "", Status::Cancelled),
            int_turn,
        ];
        let current = turn("now", "continue", "", Status::Running);
        let details = crate::detail::Details::default();
        let mut executions = HashMap::new();
        executions.insert("started-cancel".into(), cancel_exec);
        executions.insert("interrupted".into(), int_exec);

        let built = messages(
            &previous,
            &current,
            &details,
            None,
            &[],
            &target,
            &executions,
        );
        assert_eq!(
            built,
            vec![
                Message::user("read project"),
                Message::Assistant {
                    text: String::new(),
                    calls: vec![call],
                    replay: None,
                },
                Message::Tool {
                    id: "c-cancel".into(),
                    name: "read".into(),
                    content: "readme".into(),
                    is_error: false,
                },
                Message::assistant("[Turn cancelled by user before completion.]"),
                Message::user("[Image #1] check screenshot"),
                Message::assistant(
                    "[Turn interrupted before completion: Connection to model provider was interrupted]"
                ),
                Message::user("continue"),
            ]
        );
    }
}
