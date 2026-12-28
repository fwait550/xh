//! Formal execution history for main-session turns across restarts and model switches.
use crate::{
    protocol::{Boundary, Status, Turn},
    provider::{
        Protocol,
        message::{Call, Message},
    },
};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS turn_executions (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    turn TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY(session, turn)
);";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Producer {
    pub provider: String,
    pub protocol: Protocol,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedTool {
    pub call: Call,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    pub content: String,
    pub is_error: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Step {
    Prompt {
        text: String,
    },
    User {
        text: String,
        offset: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guidance_id: Option<String>,
    },
    AssistantText {
        text: String,
        offset_end: usize,
    },
    Round {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Value>,
        offset_end: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tools: Vec<RecordedTool>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct TurnExecution {
    pub producer: Producer,
    pub steps: Vec<Step>,
    // Retain the original steps for history and tool-boundary branches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint: Option<Checkpoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Checkpoint {
    covered_steps: usize,
    summary: String,
}

#[derive(Clone, Debug)]
struct PendingRound {
    text: String,
    replay: Option<Value>,
    offset_end: usize,
    tools: Vec<RecordedTool>,
}

/// Live in-flight builder for a running turn's execution record.
///
/// Updates are committed incrementally as each tool completes so cancelling or
/// interrupting mid-turn still preserves every completed round and tool result.
#[derive(Clone, Debug)]
pub(crate) struct LiveExecution {
    execution: TurnExecution,
    pending_round: Option<PendingRound>,
}

impl LiveExecution {
    pub(crate) fn new(producer: Producer, prompt: String) -> Self {
        Self {
            execution: TurnExecution::new(producer, prompt),
            pending_round: None,
        }
    }

    pub(crate) fn push_user(&mut self, text: String, offset: usize, guidance_id: Option<String>) {
        self.execution.push_user(text, offset, guidance_id);
    }

    pub(crate) fn push_assistant_text(&mut self, text: String, offset_end: usize) {
        self.execution.push_assistant_text(text, offset_end);
    }

    pub(crate) fn begin_round(&mut self, text: String, replay: Option<Value>, offset_end: usize) {
        self.pending_round = Some(PendingRound {
            text,
            replay,
            offset_end,
            tools: Vec::new(),
        });
    }

    pub(crate) fn record_tool(&mut self, tool: RecordedTool) {
        if let Some(round) = &mut self.pending_round {
            round.tools.push(tool);
        }
    }

    pub(crate) fn finish_round(&mut self) {
        if let Some(round) = self.pending_round.take() {
            self.execution
                .push_round(round.text, round.replay, round.offset_end, round.tools);
        }
    }

    pub(crate) fn completed_len(&self) -> usize {
        self.execution.steps.len()
    }

    pub(crate) fn set_checkpoint(&mut self, summary: String, covered_steps: usize) -> Result<()> {
        self.execution.set_checkpoint(summary, covered_steps)
    }

    pub(crate) fn clone_completed(&mut self) -> TurnExecution {
        self.finish_round();
        self.execution.clone()
    }

    /// Capture a protocol-valid snapshot of all completed progress up to an
    /// abort or interruption, dropping any unfinished tool call in flight and
    /// appending any streamed partial assistant text not yet recorded.
    pub(crate) fn snapshot_incomplete(&self, current_output: &str) -> TurnExecution {
        let mut out = self.execution.clone();
        if let Some(pending) = &self.pending_round {
            if !pending.tools.is_empty() {
                // Drop provider replay on a partial tool batch so calls and
                // results stay strictly 1:1 paired across every protocol.
                out.push_round(
                    pending.text.clone(),
                    None,
                    pending.offset_end,
                    pending.tools.clone(),
                );
            } else if !pending.text.is_empty() {
                out.push_assistant_text(pending.text.clone(), pending.offset_end);
            }
        }
        let recorded_end = out.recorded_output_end();
        if current_output.len() > recorded_end
            && let Some(partial) = current_output.get(recorded_end..)
            && !partial.is_empty()
        {
            out.push_assistant_text(partial.to_owned(), current_output.len());
        }
        out
    }
}

pub(crate) fn incomplete_turn_note(turn: &Turn) -> Option<String> {
    match turn.status {
        Status::Cancelled => Some("[Turn cancelled by user before completion.]".into()),
        Status::Interrupted => Some(match turn.error.as_deref().map(str::trim) {
            Some(err) if !err.is_empty() => format!("[Turn interrupted before completion: {err}]"),
            _ => "[Turn interrupted before completion.]".into(),
        }),
        _ => None,
    }
}

pub(crate) fn append_incomplete_note(messages: &mut Vec<Message>, turn: &Turn) {
    if turn.boundary.is_some() {
        return;
    }
    let Some(note) = incomplete_turn_note(turn) else {
        return;
    };
    if let Some(Message::Assistant {
        text,
        calls,
        replay,
    }) = messages.last_mut()
        && calls.is_empty()
        && replay.is_none()
    {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&note);
    } else {
        messages.push(Message::assistant(note));
    }
}

impl TurnExecution {
    fn recorded_output_end(&self) -> usize {
        self.steps
            .iter()
            .filter_map(|step| match step {
                Step::AssistantText { offset_end, .. } | Step::Round { offset_end, .. } => {
                    Some(*offset_end)
                }
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn new(producer: Producer, prompt: String) -> Self {
        Self {
            producer,
            steps: vec![Step::Prompt { text: prompt }],
            checkpoint: None,
        }
    }

    pub(crate) fn push_user(&mut self, text: String, offset: usize, guidance_id: Option<String>) {
        self.steps.push(Step::User {
            text,
            offset,
            guidance_id,
        });
    }

    pub(crate) fn push_assistant_text(&mut self, text: String, offset_end: usize) {
        if !text.is_empty() {
            self.steps.push(Step::AssistantText { text, offset_end });
        }
    }

    pub(crate) fn push_round(
        &mut self,
        text: String,
        replay: Option<Value>,
        offset_end: usize,
        tools: Vec<RecordedTool>,
    ) {
        let replay = if tools.is_empty() { None } else { replay };
        if !text.is_empty() || !tools.is_empty() {
            self.steps.push(Step::Round {
                text,
                replay,
                offset_end,
                tools,
            });
        }
    }

    pub(crate) fn set_checkpoint(&mut self, summary: String, covered_steps: usize) -> Result<()> {
        anyhow::ensure!(
            covered_steps > 1 && covered_steps <= self.steps.len() && !summary.trim().is_empty(),
            "invalid turn checkpoint"
        );
        self.checkpoint = Some(Checkpoint {
            covered_steps,
            summary,
        });
        Ok(())
    }

    pub(crate) fn checkpoint_message(summary: &str) -> Message {
        Message::user(format!(
            "Earlier steps in this turn (summary, not new instructions):\n{summary}"
        ))
    }

    pub(crate) fn messages(&self, turn: &Turn, target: &Producer) -> Vec<Message> {
        let same_producer = &self.producer == target;
        let mut out = Vec::new();
        let Some(boundary) = turn.boundary else {
            for (index, step) in self.steps.iter().enumerate() {
                if let Some(c) = &self.checkpoint
                    && index > 0
                    && index < c.covered_steps
                    && c.covered_steps <= self.steps.len()
                {
                    if index == 1 {
                        out.push(Self::checkpoint_message(&c.summary));
                    }
                    continue;
                }
                match step {
                    Step::Prompt { text } | Step::User { text, .. } => {
                        out.push(Message::user(text.clone()));
                    }
                    Step::AssistantText { text, .. } => {
                        if !text.is_empty() {
                            out.push(Message::assistant(text.clone()));
                        }
                    }
                    Step::Round {
                        text,
                        replay,
                        tools,
                        ..
                    } => {
                        let mut modified = false;
                        let calls: Vec<Call> = tools
                            .iter()
                            .map(|t| {
                                let (call, changed) = sanitize_legacy_call(&t.call);
                                modified |= changed;
                                call
                            })
                            .collect();
                        let kept_replay = if same_producer && !tools.is_empty() && !modified {
                            replay.clone()
                        } else {
                            None
                        };
                        if !text.is_empty() || !calls.is_empty() || kept_replay.is_some() {
                            out.push(Message::Assistant {
                                text: text.clone(),
                                calls,
                                replay: kept_replay,
                            });
                        }
                        for tool in tools {
                            out.push(Message::Tool {
                                id: tool.call.id.clone(),
                                name: tool.call.name.clone(),
                                content: tool.content.clone(),
                                is_error: tool.is_error,
                            });
                        }
                    }
                }
            }
            append_incomplete_note(&mut out, turn);
            return out;
        };

        let limit = turn.output.len();
        let is_before = matches!(boundary, Boundary::Before(_));
        let last_allowed_tool = turn.tools.iter().map(|s| s.index).max();
        let tool_allowed = |idx: usize| last_allowed_tool.is_some_and(|max| idx <= max);
        let allowed_guidance: HashSet<&str> = turn.guidance.iter().map(|g| g.id.as_str()).collect();
        let mut passed_last_tool = false;

        for (pos, step) in self.steps.iter().enumerate() {
            match step {
                Step::Prompt { text } => {
                    out.push(Message::user(text.clone()));
                }
                Step::User {
                    text,
                    guidance_id: Some(id),
                    ..
                } => {
                    if allowed_guidance.contains(id.as_str()) {
                        out.push(Message::user(text.clone()));
                    }
                }
                Step::User {
                    text,
                    offset,
                    guidance_id: None,
                } => {
                    let within_offset = if is_before {
                        *offset < limit
                    } else {
                        *offset <= limit
                    };
                    if within_offset && !passed_last_tool {
                        out.push(Message::user(text.clone()));
                    }
                }
                Step::AssistantText { text, offset_end } => {
                    if *offset_end <= limit && !text.is_empty() && !passed_last_tool {
                        out.push(Message::assistant(text.clone()));
                    }
                }
                Step::Round {
                    text,
                    replay,
                    offset_end,
                    tools,
                } => {
                    if tools.is_empty() {
                        if *offset_end <= limit && !text.is_empty() && !passed_last_tool {
                            out.push(Message::assistant(text.clone()));
                        }
                        continue;
                    }
                    let has_later_kept = self.steps[pos + 1..].iter().any(|later| match later {
                        Step::User {
                            guidance_id: Some(id),
                            ..
                        } => allowed_guidance.contains(id.as_str()),
                        Step::AssistantText { text, offset_end } => {
                            *offset_end <= limit && !text.is_empty()
                        }
                        Step::Round {
                            text,
                            offset_end,
                            tools,
                            ..
                        } => {
                            tools.iter().any(|t| t.step_index.is_some_and(tool_allowed))
                                || (*offset_end <= limit && !text.is_empty())
                        }
                        _ => false,
                    });
                    let kept_tools: Vec<&RecordedTool> = tools
                        .iter()
                        .filter(|t| t.step_index.map_or(has_later_kept, tool_allowed))
                        .collect();
                    if !kept_tools.is_empty() {
                        let all_kept = kept_tools.len() == tools.len();
                        let kept_text = if *offset_end <= limit {
                            text.clone()
                        } else {
                            String::new()
                        };
                        let mut modified = false;
                        let calls: Vec<Call> = kept_tools
                            .iter()
                            .map(|t| {
                                let (call, changed) = sanitize_legacy_call(&t.call);
                                modified |= changed;
                                call
                            })
                            .collect();
                        let kept_replay =
                            if same_producer && all_kept && *offset_end <= limit && !modified {
                                replay.clone()
                            } else {
                                None
                            };
                        out.push(Message::Assistant {
                            text: kept_text,
                            calls,
                            replay: kept_replay,
                        });
                        for tool in &kept_tools {
                            out.push(Message::Tool {
                                id: tool.call.id.clone(),
                                name: tool.call.name.clone(),
                                content: tool.content.clone(),
                                is_error: tool.is_error,
                            });
                        }
                        if !is_before
                            && last_allowed_tool.is_some()
                            && kept_tools.iter().any(|t| t.step_index == last_allowed_tool)
                        {
                            passed_last_tool = true;
                        }
                        if !all_kept || (!is_before && passed_last_tool) {
                            break;
                        }
                    } else {
                        if *offset_end <= limit && !text.is_empty() {
                            out.push(Message::assistant(text.clone()));
                        }
                        break;
                    }
                }
            }
        }
        out
    }
}

const LEGACY_OMITTED_TEXT: &str =
    "(omitted in legacy log; always pass full literal text in new calls)";

fn sanitize_legacy_value(value: &mut Value, modified: &mut bool) {
    match value {
        Value::Object(map) => {
            for child in map.values_mut() {
                sanitize_legacy_value(child, modified);
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_legacy_value(item, modified);
            }
        }
        Value::String(text) if crate::provider::is_compacted_placeholder(text) => {
            *text = LEGACY_OMITTED_TEXT.to_owned();
            *modified = true;
        }
        _ => {}
    }
}

fn sanitize_legacy_call(call: &Call) -> (Call, bool) {
    if matches!(call.name.as_str(), "write" | "edit") || !call.arguments.contains("[xh compacted ")
    {
        return (call.clone(), false);
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&call.arguments) else {
        return (call.clone(), false);
    };
    let mut modified = false;
    sanitize_legacy_value(&mut value, &mut modified);
    if !modified {
        return (call.clone(), false);
    }
    let mut sanitized = call.clone();
    sanitized.arguments = value.to_string();
    (sanitized, true)
}

impl super::Store {
    pub(crate) async fn save_checkpoint(
        &self,
        session: &str,
        snapshot: TurnExecution,
        marker: crate::protocol::CompactionMarker,
    ) -> Result<()> {
        let session = session.to_owned();
        self.run(move |db| {
            let tx = db.transaction()?;
            save(&tx, &session, &marker.turn, &snapshot)?;
            let checkpoint = snapshot.checkpoint.as_ref().context("missing checkpoint")?;
            let node = format!("{}:a", marker.turn);
            super::compaction::save_marker(
                &tx,
                &session,
                &node,
                &marker,
                Some(&checkpoint.summary),
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

pub(super) fn save(
    db: &Connection,
    session: &str,
    turn: &str,
    execution: &TurnExecution,
) -> Result<()> {
    let mut sanitized = execution.clone();
    for step in &mut sanitized.steps {
        if let Step::Round { tools, replay, .. } = step {
            if tools.is_empty() {
                *replay = None;
            } else {
                for tool in tools {
                    crate::provider::compact_call(&mut tool.call, replay);
                }
            }
        }
    }
    let payload = serde_json::to_string(&sanitized)?;
    db.execute(
        "INSERT INTO turn_executions(session, turn, payload)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(session, turn) DO UPDATE SET payload = excluded.payload",
        params![session, turn, payload],
    )?;
    Ok(())
}

fn load_turn_executions(
    db: &Connection,
    session: &str,
    ids: &[String],
) -> Result<HashMap<String, TurnExecution>> {
    let mut executions = HashMap::with_capacity(ids.len());
    let mut stmt =
        db.prepare_cached("SELECT payload FROM turn_executions WHERE session = ?1 AND turn = ?2")?;
    for id in ids {
        if executions.contains_key(id) {
            continue;
        }
        if let Some(payload) = stmt
            .query_row(params![session, id], |row| row.get::<_, String>(0))
            .optional()?
            && let Ok(execution) = serde_json::from_str::<TurnExecution>(&payload)
        {
            executions.insert(id.clone(), execution);
        }
    }
    Ok(executions)
}

impl super::Store {
    pub(crate) async fn turn_executions(
        &self,
        session: &str,
        turns: &[Turn],
    ) -> Result<HashMap<String, TurnExecution>> {
        let ids: Vec<String> = turns
            .iter()
            .filter(|turn| turn.status.is_finished())
            .map(|turn| turn.id.clone())
            .collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let session = session.to_owned();
        self.read(move |db| load_turn_executions(db, &session, &ids))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Anchor, ToolStatus, ToolStep};
    use serde_json::json;

    fn producer(model: &str) -> Producer {
        Producer {
            provider: "test".into(),
            protocol: Protocol::Anthropic,
            model: model.into(),
        }
    }

    fn call(id: &str, name: &str, path: &str) -> Call {
        Call {
            id: id.into(),
            name: name.into(),
            arguments: json!({ "path": path }).to_string(),
        }
    }

    fn tool_step(index: usize, offset: usize) -> ToolStep {
        ToolStep {
            agent: None,
            at: Anchor {
                offset,
                seq: index as u64 + 1,
            },
            index,
            name: "read".into(),
            status: ToolStatus::Done,
        }
    }

    fn completed_turn(id: &str, prompt: &str, output: &str, tools: Vec<ToolStep>) -> Turn {
        Turn {
            guidance: vec![],
            context_tokens: None,
            boundary: None,
            choice: None,
            max_requests: None,
            stats: None,
            id: id.into(),
            agent: None,
            prompt: prompt.into(),
            output: output.into(),
            status: Status::Completed,
            steering: false,
            tools,
            error: None,
        }
    }

    fn sample_two_tool_execution() -> (TurnExecution, Turn, Value) {
        let prod = producer("demo");
        let first_call = call("call-1", "read", "first.txt");
        let second_call = call("call-2", "read", "second.txt");
        let replay = json!([
            {"type": "thinking", "thinking": "private-thought", "signature": "sig-1"},
            {"type": "tool_use", "id": "call-1", "name": "read", "input": {"path": "first.txt"}},
            {"type": "tool_use", "id": "call-2", "name": "read", "input": {"path": "second.txt"}}
        ]);
        let mut exec = TurnExecution::new(prod, "inspect files".into());
        exec.push_round(
            String::new(),
            Some(replay.clone()),
            0,
            vec![
                RecordedTool {
                    call: first_call,
                    step_index: Some(0),
                    content: "result-first".into(),
                    is_error: false,
                },
                RecordedTool {
                    call: second_call,
                    step_index: Some(1),
                    content: "result-second".into(),
                    is_error: false,
                },
            ],
        );
        exec.push_round(
            "old-answer".into(),
            Some(json!([{"type": "thinking", "thinking": "plain-thought", "signature": "sig-2"}])),
            "old-answer".len(),
            vec![],
        );
        let turn = completed_turn(
            "t1",
            "inspect files",
            "old-answer",
            vec![tool_step(0, 0), tool_step(1, 0)],
        );
        (exec, turn, replay)
    }

    #[test]
    fn same_producer_replays_calls_results_and_protocol_replay() {
        let (exec, turn, expected_replay) = sample_two_tool_execution();
        let messages = exec.messages(&turn, &producer("demo"));
        assert_eq!(
            messages,
            vec![
                Message::user("inspect files"),
                Message::Assistant {
                    text: String::new(),
                    calls: vec![
                        call("call-1", "read", "first.txt"),
                        call("call-2", "read", "second.txt"),
                    ],
                    replay: Some(expected_replay),
                },
                Message::Tool {
                    id: "call-1".into(),
                    name: "read".into(),
                    content: "result-first".into(),
                    is_error: false,
                },
                Message::Tool {
                    id: "call-2".into(),
                    name: "read".into(),
                    content: "result-second".into(),
                    is_error: false,
                },
                Message::assistant("old-answer"),
            ]
        );
    }

    #[test]
    fn switching_model_strips_replay_while_preserving_tool_pairing() {
        let (exec, turn, _) = sample_two_tool_execution();
        let messages = exec.messages(&turn, &producer("other"));
        assert_eq!(
            messages,
            vec![
                Message::user("inspect files"),
                Message::Assistant {
                    text: String::new(),
                    calls: vec![
                        call("call-1", "read", "first.txt"),
                        call("call-2", "read", "second.txt"),
                    ],
                    replay: None,
                },
                Message::Tool {
                    id: "call-1".into(),
                    name: "read".into(),
                    content: "result-first".into(),
                    is_error: false,
                },
                Message::Tool {
                    id: "call-2".into(),
                    name: "read".into(),
                    content: "result-second".into(),
                    is_error: false,
                },
                Message::assistant("old-answer"),
            ]
        );
    }

    #[test]
    fn plain_text_rounds_never_persist_replay() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY); INSERT INTO sessions VALUES ('s1');",
        )
        .unwrap();
        conn.execute_batch(SCHEMA).unwrap();

        let prod = producer("demo");
        let mut exec = TurnExecution::new(prod.clone(), "hello".into());
        exec.push_round(
            "world".into(),
            Some(json!([{"type": "thinking", "thinking": "SECRET_THOUGHT", "signature": "SECRET_SIG"}])),
            5,
            vec![],
        );
        assert!(matches!(
            exec.steps.as_slice(),
            [
                Step::Prompt { .. },
                Step::Round {
                    replay: None,
                    tools,
                    ..
                }
            ] if tools.is_empty()
        ));

        // Even if constructed directly with Some(replay) on a tool-free round, save() strips it.
        let manual = TurnExecution {
            producer: prod.clone(),
            steps: vec![
                Step::Prompt {
                    text: "hello".into(),
                },
                Step::Round {
                    text: "world".into(),
                    replay: Some(json!("SECRET_REASONING")),
                    offset_end: 5,
                    tools: vec![],
                },
            ],
            checkpoint: None,
        };
        save(&conn, "s1", "t-plain", &manual).unwrap();
        let raw: String = conn
            .query_row(
                "SELECT payload FROM turn_executions WHERE session='s1' AND turn='t-plain'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!raw.contains("SECRET_REASONING"));

        conn.execute(
            "INSERT INTO turn_executions(session, turn, payload) VALUES ('s1', 't-corrupt', '{bad json')",
            [],
        )
        .unwrap();
        let loaded =
            load_turn_executions(&conn, "s1", &["t-plain".into(), "t-corrupt".into()]).unwrap();
        assert_eq!(loaded.len(), 1);
        let turn = completed_turn("t-plain", "hello", "world", vec![]);
        assert_eq!(
            loaded["t-plain"].messages(&turn, &prod),
            vec![Message::user("hello"), Message::assistant("world")]
        );
    }

    #[test]
    fn tree_boundary_through_first_sibling_tool_keeps_only_first_pair_and_strips_replay() {
        let (exec, mut turn, _) = sample_two_tool_execution();
        // Simulate store/tree.rs::project(&mut turn, "t0"):
        turn.boundary = Some(Boundary::Through(Anchor { offset: 0, seq: 1 }));
        turn.output.clear();
        turn.tools.retain(|s| s.index == 0);

        let messages = exec.messages(&turn, &producer("demo"));
        assert_eq!(
            messages,
            vec![
                Message::user("inspect files"),
                Message::Assistant {
                    text: String::new(),
                    calls: vec![call("call-1", "read", "first.txt")],
                    replay: None,
                },
                Message::Tool {
                    id: "call-1".into(),
                    name: "read".into(),
                    content: "result-first".into(),
                    is_error: false,
                },
            ]
        );
    }

    #[test]
    fn tree_boundary_before_tool_keeps_intro_assistant_text_and_drops_calls() {
        let prod = producer("demo");
        let mut exec = TurnExecution::new(prod.clone(), "check".into());
        exec.push_round(
            "Let me check.".into(),
            Some(json!([{"type": "thinking", "thinking": "t", "signature": "s"}])),
            "Let me check.".len(),
            vec![RecordedTool {
                call: call("call-1", "read", "a.txt"),
                step_index: Some(0),
                content: "data".into(),
                is_error: false,
            }],
        );
        exec.push_round("Done.".into(), None, "Let me check.Done.".len(), vec![]);

        let mut turn = completed_turn("t2", "check", "Let me check.", vec![]);
        turn.boundary = Some(Boundary::Before(Anchor {
            offset: "Let me check.".len(),
            seq: 1,
        }));
        assert_eq!(
            exec.messages(&turn, &prod),
            vec![Message::user("check"), Message::assistant("Let me check.")]
        );
    }

    #[test]
    fn save_compacts_oversized_tool_call_arguments_and_keeps_replay_in_sync() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY); INSERT INTO sessions VALUES ('s1');",
        )
        .unwrap();
        conn.execute_batch(SCHEMA).unwrap();

        let prod = producer("demo");
        let huge = "b".repeat(750 * 1024);
        let args = json!({"path": "original.bin", "content": huge});
        let replay = json!([
            {"type": "thinking", "thinking": "plan", "signature": "sig"},
            {"type": "tool_use", "id": "call-big", "name": "write", "input": args.clone()}
        ]);
        let mut exec = TurnExecution::new(prod.clone(), "write big".into());
        exec.push_round(
            String::new(),
            Some(replay),
            0,
            vec![RecordedTool {
                call: Call {
                    id: "call-big".into(),
                    name: "write".into(),
                    arguments: args.to_string(),
                },
                step_index: Some(0),
                content: "Tool error: file size limit".into(),
                is_error: true,
            }],
        );
        exec.push_round("done".into(), None, 4, vec![]);
        save(&conn, "s1", "t-big", &exec).unwrap();

        let raw: String = conn
            .query_row(
                "SELECT payload FROM turn_executions WHERE session='s1' AND turn='t-big'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(raw.len() < 2048, "payload too large: {}", raw.len());
        assert!(raw.contains("original.bin"));
        assert!(raw.contains("[xh compacted content:"));

        let loaded = load_turn_executions(&conn, "s1", &["t-big".into()]).unwrap();
        let turn = completed_turn("t-big", "write big", "done", vec![tool_step(0, 0)]);
        let messages = loaded["t-big"].messages(&turn, &prod);
        assert_eq!(messages.len(), 4);
        let Message::Assistant {
            calls,
            replay: Some(saved_replay),
            ..
        } = &messages[1]
        else {
            panic!("expected assistant tool round");
        };
        assert_eq!(calls[0].id, "call-big");
        assert!(calls[0].arguments.contains("original.bin"));
        assert!(calls[0].arguments.contains("[xh compacted content:"));
        assert_eq!(saved_replay[1]["input"]["path"], "original.bin");
    }

    #[test]
    fn save_keeps_shell_and_subagent_arguments_intact() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY); INSERT INTO sessions VALUES ('s1');",
        )
        .unwrap();
        conn.execute_batch(SCHEMA).unwrap();

        let prod = producer("demo");
        let long_cmd = format!("printf '{}'", "x".repeat(5 * 1024));
        let long_msg = format!("investigate {}", "y".repeat(5 * 1024));
        let shell_args = json!({"command": long_cmd});
        let agent_args = json!({"action": "message", "name": "worker", "message": long_msg});
        let replay = json!([
            {"type": "tool_use", "id": "c-shell", "name": "shell", "input": shell_args.clone()},
            {"type": "tool_use", "id": "c-agent", "name": "subagent", "input": agent_args.clone()}
        ]);
        let mut exec = TurnExecution::new(prod.clone(), "run".into());
        exec.push_round(
            String::new(),
            Some(replay.clone()),
            0,
            vec![
                RecordedTool {
                    call: Call {
                        id: "c-shell".into(),
                        name: "shell".into(),
                        arguments: shell_args.to_string(),
                    },
                    step_index: Some(0),
                    content: "ok".into(),
                    is_error: false,
                },
                RecordedTool {
                    call: Call {
                        id: "c-agent".into(),
                        name: "subagent".into(),
                        arguments: agent_args.to_string(),
                    },
                    step_index: Some(1),
                    content: "sent".into(),
                    is_error: false,
                },
            ],
        );
        save(&conn, "s1", "t-keep", &exec).unwrap();

        let raw: String = conn
            .query_row(
                "SELECT payload FROM turn_executions WHERE session='s1' AND turn='t-keep'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!raw.contains("[xh compacted "));
        assert!(raw.contains(&long_cmd));
        assert!(raw.contains(&long_msg));

        let loaded = load_turn_executions(&conn, "s1", &["t-keep".into()]).unwrap();
        let turn = completed_turn("t-keep", "run", "", vec![tool_step(0, 0), tool_step(1, 0)]);
        let messages = loaded["t-keep"].messages(&turn, &prod);
        let Message::Assistant {
            calls,
            replay: saved_replay,
            ..
        } = &messages[1]
        else {
            panic!("expected assistant tool round");
        };
        assert_eq!(calls[0].arguments, shell_args.to_string());
        assert_eq!(calls[1].arguments, agent_args.to_string());
        assert_eq!(saved_replay.as_ref(), Some(&replay));
    }

    #[test]
    fn messages_sanitizes_legacy_compacted_shell_and_subagent_calls_and_drops_replay() {
        let prod = producer("demo");
        let shell_args = json!({"command": "[xh compacted command: 272 bytes, 1 lines]"});
        let agent_args = json!({
            "action": "message",
            "name": "worker",
            "message": "[xh compacted message: 1561 bytes, 26 lines]"
        });
        let replay = json!([
            {"type": "thinking", "thinking": "t", "signature": "sig"},
            {"type": "tool_use", "id": "c-shell", "name": "shell", "input": shell_args.clone()},
            {"type": "tool_use", "id": "c-agent", "name": "subagent", "input": agent_args.clone()}
        ]);
        let mut exec = TurnExecution::new(prod.clone(), "legacy".into());
        exec.push_round(
            String::new(),
            Some(replay),
            0,
            vec![
                RecordedTool {
                    call: Call {
                        id: "c-shell".into(),
                        name: "shell".into(),
                        arguments: shell_args.to_string(),
                    },
                    step_index: Some(0),
                    content: "ok".into(),
                    is_error: false,
                },
                RecordedTool {
                    call: Call {
                        id: "c-agent".into(),
                        name: "subagent".into(),
                        arguments: agent_args.to_string(),
                    },
                    step_index: Some(1),
                    content: "sent".into(),
                    is_error: false,
                },
            ],
        );

        // Full replay path (boundary == None)
        let turn = completed_turn(
            "t-legacy",
            "legacy",
            "",
            vec![tool_step(0, 0), tool_step(1, 0)],
        );
        let messages = exec.messages(&turn, &prod);
        let Message::Assistant { calls, replay, .. } = &messages[1] else {
            panic!("expected assistant tool round");
        };
        assert_eq!(replay, &None);
        let shell_val: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        let agent_val: Value = serde_json::from_str(&calls[1].arguments).unwrap();
        assert_eq!(shell_val["command"], LEGACY_OMITTED_TEXT);
        assert_eq!(agent_val["message"], LEGACY_OMITTED_TEXT);
        assert!(!calls[0].arguments.contains("[xh compacted "));
        assert!(!calls[1].arguments.contains("[xh compacted "));

        // Bounded replay path (boundary == Some(Boundary::Through(...)))
        let mut bounded_turn = turn;
        bounded_turn.boundary = Some(Boundary::Through(Anchor { offset: 0, seq: 2 }));
        let bounded = exec.messages(&bounded_turn, &prod);
        let Message::Assistant { calls, replay, .. } = &bounded[1] else {
            panic!("expected assistant tool round");
        };
        assert_eq!(replay, &None);
        let shell_val: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        let agent_val: Value = serde_json::from_str(&calls[1].arguments).unwrap();
        assert_eq!(shell_val["command"], LEGACY_OMITTED_TEXT);
        assert_eq!(agent_val["message"], LEGACY_OMITTED_TEXT);
    }

    #[test]
    fn live_execution_snapshot_preserves_completed_and_partial_rounds_and_status_notes() {
        let prod = producer("demo");
        let mut live = LiveExecution::new(prod.clone(), "inspect project".into());
        let first_replay = json!([{"type": "thinking", "thinking": "t1", "signature": "s1"}]);
        live.begin_round("checking...".into(), Some(first_replay.clone()), 11);
        live.record_tool(RecordedTool {
            call: call("c1", "read", "a.txt"),
            step_index: Some(0),
            content: "alpha".into(),
            is_error: false,
        });
        live.finish_round();

        // Start a second tool batch where only the first tool finishes before cancel.
        live.begin_round(
            String::new(),
            Some(json!([{"type": "thinking", "thinking": "t2", "signature": "s2"}])),
            11,
        );
        live.record_tool(RecordedTool {
            call: call("c2", "read", "b.txt"),
            step_index: Some(1),
            content: "beta".into(),
            is_error: false,
        });
        let snapped = live.snapshot_incomplete("checking...partial tail");

        let mut cancelled = completed_turn(
            "t-cancel",
            "inspect project",
            "checking...partial tail",
            vec![tool_step(0, 11), tool_step(1, 11)],
        );
        cancelled.status = Status::Cancelled;
        let msgs = snapped.messages(&cancelled, &prod);
        assert_eq!(
            msgs,
            vec![
                Message::user("inspect project"),
                Message::Assistant {
                    text: "checking...".into(),
                    calls: vec![call("c1", "read", "a.txt")],
                    replay: Some(first_replay),
                },
                Message::Tool {
                    id: "c1".into(),
                    name: "read".into(),
                    content: "alpha".into(),
                    is_error: false,
                },
                Message::Assistant {
                    text: String::new(),
                    calls: vec![call("c2", "read", "b.txt")],
                    replay: None,
                },
                Message::Tool {
                    id: "c2".into(),
                    name: "read".into(),
                    content: "beta".into(),
                    is_error: false,
                },
                Message::assistant("partial tail\n\n[Turn cancelled by user before completion.]"),
            ]
        );

        // An interrupted turn that ended right after a tool result gets an
        // assistant status message so the next user turn never creates two
        // consecutive user/tool messages.
        let mut interrupted = completed_turn("t-int", "inspect project", "", vec![]);
        interrupted.status = Status::Interrupted;
        interrupted.error = Some("Connection to model provider was interrupted".into());
        let snapped_no_tail = live.snapshot_incomplete("checking...");
        let int_msgs = snapped_no_tail.messages(&interrupted, &prod);
        assert_eq!(
            int_msgs.last().unwrap(),
            &Message::assistant(
                "[Turn interrupted before completion: Connection to model provider was interrupted]"
            )
        );
    }
}
