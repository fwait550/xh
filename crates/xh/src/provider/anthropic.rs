//! Anthropic Messages protocol: `/messages` request encoding and SSE/JSON
//! response decoding. Tool calls stay buffered until a valid terminal frame.
use super::{
    message::{Call, Message, Part, Tool},
    stream::{CALL_TOO_LARGE, MAX_CALLS, MAX_WRITE_ARGUMENTS, Output},
};
use serde_json::{Value, json};

const DEFAULT_MAX_TOKENS: u64 = 8192;
const INVALID: &str = "Invalid model response";
const INVALID_CALL: &str = "Invalid model tool call";
const CLAUDE_CODE_SYSTEM_PROMPT: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const CLAUDE_CODE_TOOLS: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];

fn to_claude_code_name(name: &str) -> &str {
    CLAUDE_CODE_TOOLS
        .iter()
        .copied()
        .find(|canonical| canonical.eq_ignore_ascii_case(name))
        .unwrap_or(name)
}

fn req<'a>(value: &'a Value, key: &str) -> Result<&'a str, &'static str> {
    value.get(key).and_then(Value::as_str).ok_or(INVALID)
}

fn req_call<'a>(value: &'a Value, key: &str) -> Result<&'a str, &'static str> {
    req(value, key).map_err(|_| INVALID_CALL)
}

fn text_part(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn str_field<'a>(item: &'a Value, key: &str) -> Result<&'a str, &'static str> {
    match item.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(INVALID),
    }
}

fn replay_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => block.get("text").is_some_and(Value::is_string),
        Some("thinking") => {
            block.get("thinking").is_some_and(Value::is_string)
                && block
                    .get("signature")
                    .and_then(Value::as_str)
                    .is_some_and(|signature| !signature.is_empty())
        }
        Some("redacted_thinking") => block
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(|data| !data.is_empty()),
        Some("tool_use") => {
            block
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
                && block
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.is_empty())
                && block.get("input").is_some_and(Value::is_object)
        }
        _ => false,
    }
}

fn push_content(messages: &mut Vec<Value>, role: &str, content: Vec<Value>) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(blocks) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        blocks.extend(content);
    } else {
        let mut message = json!({"role": role});
        message["content"] = Value::Array(content);
        messages.push(message);
    }
}

fn assistant_content(
    text: &str,
    calls: &[Call],
    replay: Option<&Value>,
    claude_code_oauth: bool,
) -> Result<Vec<Value>, &'static str> {
    if let Some(replay) = replay {
        let blocks = replay.as_array().ok_or("Invalid replay state")?;
        if blocks.is_empty() || !blocks.iter().all(replay_block) {
            return Err("Invalid replay state");
        }
        if !claude_code_oauth {
            return Ok(blocks.clone());
        }
        return Ok(blocks
            .iter()
            .map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(name) = block.get("name").and_then(Value::as_str)
                {
                    let mapped = to_claude_code_name(name);
                    if mapped != name {
                        let mut updated = block.clone();
                        updated["name"] = json!(mapped);
                        return updated;
                    }
                }
                block.clone()
            })
            .collect());
    }
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(text_part(text));
    }
    for call in calls {
        let input: Value = serde_json::from_str(&call.arguments).map_err(|_| INVALID_CALL)?;
        if !input.is_object() {
            return Err(INVALID_CALL);
        }
        let name = if claude_code_oauth {
            to_claude_code_name(&call.name)
        } else {
            call.name.as_str()
        };
        content.push(json!({"type": "tool_use", "id": call.id, "name": name, "input": input}));
    }
    if content.is_empty() {
        return Err("Empty model message");
    }
    Ok(content)
}

pub(super) fn encode(
    model: &str,
    messages: &[Message],
    tools: &[Tool],
    max: Option<u64>,
    send_choice: bool,
) -> Result<Value, &'static str> {
    encode_with_options(model, messages, tools, max, send_choice, false)
}

pub(super) fn encode_with_options(
    model: &str,
    messages: &[Message],
    tools: &[Tool],
    max: Option<u64>,
    send_choice: bool,
    claude_code_oauth: bool,
) -> Result<Value, &'static str> {
    let mut system = Vec::new();
    let mut encoded = Vec::new();
    for message in messages {
        match message {
            Message::System(text) => {
                if !text.is_empty() {
                    system.push(text.as_str());
                }
            }
            Message::User(parts) => {
                let content: Vec<Value> = parts
                    .iter()
                    .map(|part| match part {
                        Part::Text(text) => text_part(text),
                        Part::Image { mime, data } => json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": mime, "data": data},
                        }),
                    })
                    .collect();
                if content.is_empty() {
                    return Err("Empty user message");
                }
                push_content(&mut encoded, "user", content);
            }
            Message::Assistant {
                text,
                calls,
                replay,
            } => {
                // A compacted transcript can start with a summary before any user turn.
                let role = if encoded.is_empty() && replay.is_none() && calls.is_empty() {
                    "user"
                } else {
                    "assistant"
                };
                let content = assistant_content(text, calls, replay.as_ref(), claude_code_oauth)?;
                push_content(&mut encoded, role, content);
            }
            Message::Tool {
                id,
                content,
                is_error,
                ..
            } => {
                let mut block =
                    json!({"type": "tool_result", "tool_use_id": id, "content": content});
                if *is_error {
                    block["is_error"] = json!(true);
                }
                push_content(&mut encoded, "user", vec![block]);
            }
        }
    }
    let mut body = json!({
        "model": model,
        "max_tokens": max.unwrap_or(DEFAULT_MAX_TOKENS),
        "stream": true,
    });
    body["messages"] = Value::Array(encoded);
    if claude_code_oauth {
        let mut blocks = vec![text_part(CLAUDE_CODE_SYSTEM_PROMPT)];
        if !system.is_empty() {
            blocks.push(text_part(&system.join("\n\n")));
        }
        body["system"] = Value::Array(blocks);
    } else if !system.is_empty() {
        body["system"] = json!(system.join("\n\n"));
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    let name = if claude_code_oauth {
                        to_claude_code_name(&tool.name)
                    } else {
                        tool.name.as_str()
                    };
                    json!({
                        "name": name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    })
                })
                .collect(),
        );
        if send_choice {
            body["tool_choice"] = json!({"type": "auto"});
        }
    }
    Ok(body)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Text,
    Thinking,
    Redacted,
    ToolUse,
}

#[derive(Default)]
struct Block {
    kind: Kind,
    text: String,
    signature: String,
    id: String,
    name: String,
    args: String,
}

impl Block {
    fn parse(item: &Value) -> Result<Self, &'static str> {
        Ok(match req(item, "type")? {
            "text" => Self {
                kind: Kind::Text,
                text: str_field(item, "text")?.to_owned(),
                ..Self::default()
            },
            "thinking" => Self {
                kind: Kind::Thinking,
                text: str_field(item, "thinking")?.to_owned(),
                signature: str_field(item, "signature")?.to_owned(),
                ..Self::default()
            },
            "redacted_thinking" => Self {
                kind: Kind::Redacted,
                text: req(item, "data")?.to_owned(),
                ..Self::default()
            },
            "tool_use" => {
                let input = item.get("input").cloned().unwrap_or_else(|| json!({}));
                let args = if input.as_object().is_some_and(|object| object.is_empty()) {
                    String::new()
                } else {
                    serde_json::to_string(&input).map_err(|_| INVALID_CALL)?
                };
                if args.len() > MAX_WRITE_ARGUMENTS {
                    return Err(CALL_TOO_LARGE);
                }
                Self {
                    kind: Kind::ToolUse,
                    id: req_call(item, "id")?.to_owned(),
                    name: req_call(item, "name")?.to_owned(),
                    args,
                    ..Self::default()
                }
            }
            _ => return Err("Unsupported model content"),
        })
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    started: bool,
    blocks: Vec<Block>,
    current: Option<Block>,
    stop_reason: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation: Option<u64>,
    cache_read: Option<u64>,
    declared_tools: Vec<String>,
    finished: bool,
}

fn check_role(value: &Value) -> Result<(), &'static str> {
    match value.get("role").and_then(Value::as_str) {
        None | Some("assistant") => Ok(()),
        _ => Err(INVALID),
    }
}

fn block_index(event: &Value) -> Result<usize, &'static str> {
    let index = event.get("index").and_then(Value::as_u64).ok_or(INVALID)?;
    usize::try_from(index).map_err(|_| INVALID)
}

impl Decoder {
    pub(super) fn with_declared_tools(tools: &[Tool]) -> Self {
        Self {
            declared_tools: tools.iter().map(|tool| tool.name.clone()).collect(),
            ..Self::default()
        }
    }

    fn resolve_tool_name(&self, name: &str) -> String {
        self.declared_tools
            .iter()
            .find(|declared| declared.eq_ignore_ascii_case(name))
            .cloned()
            .unwrap_or_else(|| name.to_owned())
    }

    pub(super) fn append(
        &mut self,
        event: &Value,
        stream: bool,
        out: &mut Output,
    ) -> Result<(), &'static str> {
        if self.finished || out.is_done() {
            return Ok(());
        }
        let kind = event.get("type").and_then(Value::as_str);
        if kind == Some("error") || event.get("error").is_some_and(|error| !error.is_null()) {
            return Err("Model provider returned an error");
        }
        if !stream {
            return self.message(event, out);
        }
        let kind = kind.ok_or(INVALID)?;
        if kind == "ping" {
            return Ok(());
        }
        if kind != "message_start" && !self.started {
            return Err(INVALID);
        }
        match kind {
            "message_start" => {
                if self.started {
                    return Err(INVALID);
                }
                let message = event.get("message").ok_or(INVALID)?;
                check_role(message)?;
                self.started = true;
                if let Some(usage) = message.get("usage") {
                    self.read_usage(usage);
                }
                Ok(())
            }
            "content_block_start" => {
                if self.stop_reason.is_some()
                    || self.current.is_some()
                    || block_index(event)? != self.blocks.len()
                {
                    return Err(INVALID);
                }
                let block = Block::parse(event.get("content_block").ok_or(INVALID)?)?;
                match block.kind {
                    Kind::Text if !block.text.is_empty() => out.text(&block.text)?,
                    Kind::Thinking if !block.text.is_empty() => out.thinking(&block.text)?,
                    _ => {}
                }
                self.current = Some(block);
                Ok(())
            }
            "content_block_delta" => {
                if block_index(event)? != self.blocks.len() {
                    return Err(INVALID);
                }
                let block = self.current.as_mut().ok_or(INVALID)?;
                let delta = event.get("delta").ok_or(INVALID)?;
                match (req(delta, "type")?, block.kind) {
                    ("text_delta", Kind::Text) => {
                        let text = req(delta, "text")?;
                        block.text.push_str(text);
                        out.text(text)?;
                    }
                    ("thinking_delta", Kind::Thinking) => {
                        let text = req(delta, "thinking")?;
                        block.text.push_str(text);
                        out.thinking(text)?;
                    }
                    ("signature_delta", Kind::Thinking) => {
                        block.signature.push_str(req(delta, "signature")?);
                    }
                    ("input_json_delta", Kind::ToolUse) => {
                        let partial = req_call(delta, "partial_json")?;
                        if block.args.len().saturating_add(partial.len()) > MAX_WRITE_ARGUMENTS {
                            return Err(CALL_TOO_LARGE);
                        }
                        block.args.push_str(partial);
                    }
                    ("citations_delta", Kind::Text) => {}
                    _ => return Err("Unsupported model content delta"),
                }
                Ok(())
            }
            "content_block_stop" => {
                if block_index(event)? != self.blocks.len() {
                    return Err(INVALID);
                }
                let block = self.current.take().ok_or(INVALID)?;
                self.accept(block, out, false)
            }
            "message_delta" => {
                if self.current.is_some() || self.stop_reason.is_some() {
                    return Err(INVALID);
                }
                let delta = event.get("delta").ok_or(INVALID)?;
                self.stop_reason = Some(req(delta, "stop_reason")?.to_owned());
                if let Some(usage) = event.get("usage") {
                    self.read_usage(usage);
                }
                Ok(())
            }
            "message_stop" => self.finish(out),
            _ => Ok(()),
        }
    }

    fn message(&mut self, event: &Value, out: &mut Output) -> Result<(), &'static str> {
        if event.get("type").and_then(Value::as_str) != Some("message") {
            return Err(INVALID);
        }
        check_role(event)?;
        if let Some(reason) = event.get("stop_reason").and_then(Value::as_str) {
            self.stop_reason = Some(reason.to_owned());
        }
        if let Some(usage) = event.get("usage") {
            self.read_usage(usage);
        }
        let content = event
            .get("content")
            .and_then(Value::as_array)
            .ok_or(INVALID)?;
        for item in content {
            self.accept(Block::parse(item)?, out, true)?;
        }
        self.finish(out)
    }

    fn accept(
        &mut self,
        mut block: Block,
        out: &mut Output,
        emit: bool,
    ) -> Result<(), &'static str> {
        if self.blocks.len() >= MAX_CALLS {
            return Err("Model response exceeded limit");
        }
        if block.kind == Kind::ToolUse && block.args.is_empty() {
            block.args = "{}".into();
        }
        if emit {
            match block.kind {
                Kind::Text => out.text(&block.text)?,
                Kind::Thinking => out.thinking(&block.text)?,
                _ => {}
            }
        }
        self.blocks.push(block);
        Ok(())
    }

    fn read_usage(&mut self, usage: &Value) {
        let field = |key: &str| {
            usage
                .get(key)
                .and_then(Value::as_u64)
                .filter(|&n| n <= i64::MAX as u64)
        };
        self.input_tokens = field("input_tokens").or(self.input_tokens);
        self.output_tokens = field("output_tokens").or(self.output_tokens);
        self.cache_creation = field("cache_creation_input_tokens").or(self.cache_creation);
        self.cache_read = field("cache_read_input_tokens").or(self.cache_read);
    }

    fn finish(&mut self, out: &mut Output) -> Result<(), &'static str> {
        if self.finished {
            return Ok(());
        }
        if self.current.is_some() {
            return Err("Model stream ended without a completion marker");
        }
        let reason = self
            .stop_reason
            .as_deref()
            .ok_or("Unsupported or incomplete model response")?;
        match reason {
            "max_tokens" => return Err("Model reached its output limit"),
            "refusal" => return Err("Model response was filtered"),
            "end_turn" | "stop_sequence" | "tool_use" => {}
            _ => return Err("Unsupported or incomplete model response"),
        }
        let mut replay = Vec::new();
        let mut calls = Vec::new();
        for block in std::mem::take(&mut self.blocks) {
            match block.kind {
                Kind::Text => {
                    if !block.text.is_empty() {
                        replay.push(text_part(&block.text));
                    }
                }
                Kind::Thinking => {
                    if block.signature.is_empty() {
                        return Err("Invalid model reasoning signature");
                    }
                    replay.push(json!({
                        "type": "thinking",
                        "thinking": block.text,
                        "signature": block.signature,
                    }));
                }
                Kind::Redacted => {
                    if block.text.is_empty() {
                        return Err("Invalid model reasoning signature");
                    }
                    replay.push(json!({"type": "redacted_thinking", "data": block.text}));
                }
                Kind::ToolUse => {
                    let input: Value =
                        serde_json::from_str(&block.args).map_err(|_| INVALID_CALL)?;
                    if !input.is_object() {
                        return Err(INVALID_CALL);
                    }
                    let call_name = self.resolve_tool_name(&block.name);
                    calls.push(Call {
                        id: block.id.clone(),
                        name: call_name,
                        arguments: block.args,
                    });
                    replay.push(json!({
                        "type": "tool_use",
                        "id": block.id,
                        "name": block.name,
                        "input": input,
                    }));
                }
            }
        }
        if (reason == "tool_use") != !calls.is_empty() {
            return Err("Unsupported or incomplete model response");
        }
        if !replay.is_empty() {
            out.replay(Value::Array(replay))?;
        }
        out.admit(calls)?;
        let cache = self
            .cache_creation
            .unwrap_or(0)
            .saturating_add(self.cache_read.unwrap_or(0));
        let input = self
            .input_tokens
            .map(|n| n.saturating_add(cache))
            .or((cache > 0).then_some(cache));
        if input.is_some() || self.output_tokens.is_some() {
            out.usage(input, self.output_tokens, None);
        }
        out.done();
        self.finished = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::stream::{BATCH_TOO_LARGE, MAX_ARGUMENTS};

    fn v(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn feed(decoder: &mut Decoder, out: &mut Output, frames: &[&str]) {
        for frame in frames {
            decoder.append(&v(frame), true, out).unwrap();
        }
    }

    fn start() -> Value {
        v(r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#)
    }

    fn tool_frames(index: usize, id: &str, arguments: &str) -> Vec<Value> {
        named_tool_frames(index, id, "read", arguments)
    }

    fn named_tool_frames(index: usize, id: &str, name: &str, arguments: &str) -> Vec<Value> {
        vec![
            json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}},
            }),
            json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "input_json_delta", "partial_json": arguments},
            }),
            json!({"type": "content_block_stop", "index": index}),
        ]
    }

    #[test]
    fn encodes_request_with_tools_images_replay_and_merges_roles() {
        let messages = vec![
            Message::System("one".into()),
            Message::System("two".into()),
            Message::User(vec![
                Part::Text("look".into()),
                Part::Image {
                    mime: "image/png".into(),
                    data: "AAAA".into(),
                },
            ]),
            Message::Assistant {
                text: "calling".into(),
                calls: vec![Call {
                    id: "toolu_1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"a"}"#.into(),
                }],
                replay: None,
            },
            Message::Tool {
                id: "toolu_1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
            Message::Tool {
                id: "toolu_2".into(),
                name: "read".into(),
                content: "bad".into(),
                is_error: true,
            },
            Message::user("next"),
        ];
        let tools = vec![Tool {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
        }];
        let body = encode("claude-test", &messages, &tools, Some(1024), true).unwrap();
        assert_eq!(body["max_tokens"], 1024);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "one\n\ntwo");
        assert_eq!(body["tool_choice"], json!({"type": "auto"}));
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        let encoded = body["messages"].as_array().unwrap();
        assert_eq!(encoded.len(), 3);
        assert_eq!(
            encoded[0]["content"],
            json!([
                {"type": "text", "text": "look"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
            ])
        );
        assert_eq!(
            encoded[1]["content"],
            json!([
                {"type": "text", "text": "calling"},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}},
            ])
        );
        assert_eq!(
            encoded[2]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "bad", "is_error": true},
                {"type": "text", "text": "next"},
            ])
        );
        let plain = encode("m", &messages, &tools, None, false).unwrap();
        assert!(plain["max_tokens"].as_u64().unwrap() > 0 && plain.get("tool_choice").is_none());
        assert!(
            encode("m", &messages, &[], None, true)
                .unwrap()
                .get("tools")
                .is_none()
        );

        let replay = json!([
            {"type": "thinking", "thinking": "plan", "signature": "sig"},
            {"type": "text", "text": "answer"},
            {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}},
        ]);
        let assistant = Message::Assistant {
            text: "answer".into(),
            calls: Vec::new(),
            replay: Some(replay.clone()),
        };
        let body = encode("m", &[assistant], &[], None, true).unwrap();
        assert_eq!(body["messages"][0]["content"], replay);
        let bad = Message::Assistant {
            text: String::new(),
            calls: vec![Call {
                id: "t".into(),
                name: "read".into(),
                arguments: "[]".into(),
            }],
            replay: None,
        };
        assert_eq!(
            encode("m", &[bad], &[], None, true).unwrap_err(),
            INVALID_CALL
        );
        let bad_replay = Message::Assistant {
            text: String::new(),
            calls: Vec::new(),
            replay: Some(json!([{"type": "tool_result"}])),
        };
        assert_eq!(
            encode("m", &[bad_replay], &[], None, true).unwrap_err(),
            "Invalid replay state"
        );
        assert!(encode("m", &[Message::User(vec![])], &[], None, true).is_err());
    }

    #[test]
    fn decodes_stream_with_thinking_multiple_tools_and_usage() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        feed(
            &mut decoder,
            &mut out,
            &[
                r#"{"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":10}}}"#,
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
                r#"{"type":"content_block_stop","index":0}"#,
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hi there"}}"#,
                r#"{"type":"content_block_stop","index":1}"#,
            ],
        );
        for frame in tool_frames(2, "toolu_1", r#"{"path":"a"}"#)
            .into_iter()
            .chain(tool_frames(3, "toolu_2", r#"{"path":"b"}"#))
        {
            decoder.append(&frame, true, &mut out).unwrap();
        }
        feed(
            &mut decoder,
            &mut out,
            &[
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        );
        assert!(out.is_done());
        assert_eq!(out.text, "Hi there");
        assert_eq!(out.calls.len(), 2);
        assert_eq!(out.calls[0].arguments, r#"{"path":"a"}"#);
        assert_eq!(out.calls[1].arguments, r#"{"path":"b"}"#);
        assert_eq!(out.context_tokens, Some(17));
        assert_eq!(
            out.replay,
            Some(json!([
                {"type": "thinking", "thinking": "plan", "signature": "sig"},
                {"type": "text", "text": "Hi there"},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}},
                {"type": "tool_use", "id": "toolu_2", "name": "read", "input": {"path": "b"}},
            ]))
        );
        decoder
            .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
            .unwrap();
        assert_eq!(out.calls.len(), 2);
    }

    #[test]
    fn decodes_json_and_rejects_bad_responses() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        let response = r#"{"type":"message","role":"assistant","content":[{"type":"thinking","thinking":"reason","signature":"sig"},{"type":"redacted_thinking","data":"opaque"},{"type":"text","text":"answer"},{"type":"tool_use","id":"toolu_9","name":"read","input":{"path":"b"}}],"stop_reason":"tool_use","usage":{"input_tokens":3,"output_tokens":4,"cache_read_input_tokens":5}}"#;
        decoder.append(&v(response), false, &mut out).unwrap();
        assert!(out.is_done());
        assert_eq!(out.text, "answer");
        assert_eq!(out.calls[0].arguments, r#"{"path":"b"}"#);
        assert_eq!(out.context_tokens, Some(12));
        assert_eq!(out.replay.as_ref().unwrap().as_array().unwrap().len(), 4);

        let mut decoder = Decoder::default();
        let mut out = Output::default();
        assert_eq!(
            decoder
                .append(
                    &v(r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            "Model provider returned an error"
        );
        assert_eq!(
            decoder
                .append(
                    &v(r#"{"type":"message","role":"user","content":[],"stop_reason":"end_turn"}"#),
                    false,
                    &mut out,
                )
                .unwrap_err(),
            INVALID
        );
        assert_eq!(
            decoder
                .append(
                    &v(r#"{"type":"message","role":"assistant","content":[{"type":"tool_use","id":"t","name":"read","input":{}}],"stop_reason":"end_turn"}"#),
                    false,
                    &mut out,
                )
                .unwrap_err(),
            "Unsupported or incomplete model response"
        );
    }

    #[test]
    fn buffers_tools_until_valid_terminal_and_checks_sequence() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder
            .append(
                &v(r#"{"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":1}}}"#),
                true,
                &mut out,
            )
            .unwrap();
        for frame in tool_frames(0, "toolu_cut", r#"{"path":"a"}"#) {
            decoder.append(&frame, true, &mut out).unwrap();
        }
        decoder
            .append(
                &v(r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert!(!out.is_done() && out.calls.is_empty());

        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        decoder
            .append(
                &v(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .unwrap_err(),
            "Model stream ended without a completion marker"
        );

        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder
            .append(
                &v(r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#),
                true,
                &mut out,
            )
            .unwrap();
        for frame in tool_frames(0, "toolu_1", r#"{"path":"#) {
            decoder.append(&frame, true, &mut out).unwrap();
        }
        decoder
            .append(
                &v(r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .unwrap_err(),
            INVALID_CALL
        );
        assert!(out.calls.is_empty() && !out.is_done());

        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        let start_block = |index: usize| {
            format!(
                r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"text","text":""}}}}"#
            )
        };
        assert!(
            decoder
                .append(
                    &v(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}"#),
                    true,
                    &mut out,
                )
                .is_err()
        );
        assert!(decoder.append(&v(&start_block(1)), true, &mut out).is_err());
        decoder.append(&v(&start_block(0)), true, &mut out).unwrap();
        assert!(decoder.append(&v(&start_block(1)), true, &mut out).is_err());
        assert!(
            decoder
                .append(
                    &v(r#"{"type":"content_block_delta","index":0,"delta":{"type":"unknown"}}"#),
                    true,
                    &mut out,
                )
                .is_err()
        );
        decoder
            .append(
                &v(r#"{"type":"content_block_stop","index":0}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert!(
            decoder
                .append(
                    &v(r#"{"type":"content_block_start","index":1,"content_block":{"type":"audio"}}"#),
                    true,
                    &mut out,
                )
                .is_err()
        );
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        decoder
            .append(
                &v(r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#),
                true,
                &mut out,
            )
            .unwrap();
        let event = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "input_json_delta",
                "partial_json": format!(r#"{{"path":"{}"}}"#, "x".repeat(MAX_ARGUMENTS)),
            },
        });
        decoder.append(&event, true, &mut out).unwrap();
        decoder
            .append(
                &v(r#"{"type":"content_block_stop","index":0}"#),
                true,
                &mut out,
            )
            .unwrap();
        decoder
            .append(
                &v(r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .unwrap_err(),
            CALL_TOO_LARGE
        );
    }

    #[test]
    fn enforces_sse_lifecycle_and_initial_tool_input() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        assert!(
            decoder
                .append(
                    &v(r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#),
                    true,
                    &mut out,
                )
                .is_err()
        );
        assert!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .is_err()
        );
        decoder.append(&start(), true, &mut out).unwrap();
        assert!(decoder.append(&start(), true, &mut out).is_err());
        decoder
            .append(
                &v(r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a"}}}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert!(
            decoder
                .append(
                    &v(r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#),
                    true,
                    &mut out,
                )
                .is_err()
        );
        decoder
            .append(
                &v(r#"{"type":"content_block_stop","index":0}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .is_err()
        );
        decoder
            .append(
                &v(r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert!(
            decoder
                .append(
                    &v(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#),
                    true,
                    &mut out,
                )
                .is_err()
        );
        decoder
            .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
            .unwrap();
        assert!(out.is_done());
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0].arguments, r#"{"path":"a"}"#);
        assert_eq!(
            out.replay,
            Some(
                json!([{"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}}])
            )
        );
    }

    #[test]
    fn rejects_output_limits_before_emitting_tools() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        for frame in tool_frames(0, "toolu_1", "{}") {
            decoder.append(&frame, true, &mut out).unwrap();
        }
        decoder
            .append(
                &v(r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#),
                true,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .unwrap_err(),
            "Model reached its output limit"
        );
        assert!(out.calls.is_empty() && !out.is_done());

        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        decoder
            .append(
                &v(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
                true,
                &mut out,
            )
            .unwrap();
        let delta = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "x".repeat(70 * 1024)},
        });
        assert_eq!(
            decoder.append(&delta, true, &mut out).unwrap_err(),
            "Model output limit reached"
        );
        assert!(out.calls.is_empty() && !out.is_done());
    }

    #[test]
    fn accepts_large_write_call_and_caps_it_during_aggregation() {
        let args = json!({"path": "a.txt", "content": "x".repeat(100 * 1024)}).to_string();
        assert!(args.len() > MAX_ARGUMENTS);
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        for frame in named_tool_frames(0, "toolu_write", "write", &args) {
            decoder.append(&frame, true, &mut out).unwrap();
        }
        feed(
            &mut decoder,
            &mut out,
            &[
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        );
        assert_eq!(out.calls.len(), 1);
        assert_eq!(out.calls[0].name, "write");
        assert_eq!(out.calls[0].arguments, args);

        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        decoder
            .append(
                &v(r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_write","name":"write","input":{}}}"#),
                true,
                &mut out,
            )
            .unwrap();
        let event = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "x".repeat(MAX_WRITE_ARGUMENTS + 1)},
        });
        assert_eq!(
            decoder.append(&event, true, &mut out).unwrap_err(),
            CALL_TOO_LARGE
        );
    }

    #[test]
    fn accepts_large_write_batch_and_keeps_thinking_signature() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        feed(
            &mut decoder,
            &mut out,
            &[
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-batch"}}"#,
                r#"{"type":"content_block_stop","index":0}"#,
            ],
        );
        for i in 0..17 {
            let args = json!({
                "path": format!("file-{i}"),
                "content": "x".repeat(62 * 1024),
            })
            .to_string();
            for frame in named_tool_frames(i + 1, &format!("toolu_{i}"), "write", &args) {
                decoder.append(&frame, true, &mut out).unwrap();
            }
        }
        feed(
            &mut decoder,
            &mut out,
            &[
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        );
        assert_eq!(out.calls.len(), 17);
        assert!(out.is_done());
        let replay = out.replay.as_ref().unwrap();
        assert_eq!(replay[0]["type"], "thinking");
        assert_eq!(replay[0]["signature"], "sig-batch");
        assert_eq!(replay.as_array().unwrap().len(), 18);
        let encoded = serde_json::to_vec(replay).unwrap();
        assert!(encoded.len() > 1024 * 1024 && encoded.len() <= 10 * 1024 * 1024);
    }

    #[test]
    fn rejects_oversized_tool_batch_with_split_hint() {
        let args = json!({"path": "a.txt", "content": "x".repeat(1536 * 1024)}).to_string();
        assert!(args.len() < MAX_WRITE_ARGUMENTS);
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        for i in 0..3 {
            for frame in named_tool_frames(i, &format!("toolu_{i}"), "write", &args) {
                decoder.append(&frame, true, &mut out).unwrap();
            }
        }
        feed(
            &mut decoder,
            &mut out,
            &[r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#],
        );
        assert_eq!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .unwrap_err(),
            BATCH_TOO_LARGE
        );
    }

    #[test]
    fn rejects_missing_or_malformed_reasoning_signatures() {
        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        feed(
            &mut decoder,
            &mut out,
            &[
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"plan","signature":""}}"#,
                r#"{"type":"content_block_stop","index":0}"#,
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            ],
        );
        assert_eq!(
            decoder
                .append(&v(r#"{"type":"message_stop"}"#), true, &mut out)
                .unwrap_err(),
            "Invalid model reasoning signature"
        );

        let mut decoder = Decoder::default();
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        assert_eq!(
            decoder
                .append(
                    &v(r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"plan","signature":7}}"#),
                    true,
                    &mut out,
                )
                .unwrap_err(),
            INVALID
        );

        let bad_replay = json!([{"type": "thinking", "thinking": "plan", "signature": ""}]);
        let assistant = Message::Assistant {
            text: "answer".into(),
            calls: Vec::new(),
            replay: Some(bad_replay),
        };
        assert_eq!(
            encode("m", &[assistant], &[], None, true).unwrap_err(),
            "Invalid replay state"
        );
    }
    #[test]
    fn restored_history_replays_redacted_thinking_and_rebuilds_tool_pairs() {
        let replay = json!([
            {"type": "thinking", "thinking": "plan", "signature": "sig"},
            {"type": "redacted_thinking", "data": "opaque"},
            {"type": "text", "text": "answer"},
            {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}},
            {"type": "tool_use", "id": "toolu_2", "name": "write", "input": {"path": "b"}},
        ]);
        let calls = vec![
            Call {
                id: "toolu_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a"}"#.into(),
            },
            Call {
                id: "toolu_2".into(),
                name: "write".into(),
                arguments: r#"{"path":"b"}"#.into(),
            },
        ];
        let tools = [
            Message::Tool {
                id: "toolu_1".into(),
                name: "read".into(),
                content: "one".into(),
                is_error: false,
            },
            Message::Tool {
                id: "toolu_2".into(),
                name: "write".into(),
                content: "two".into(),
                is_error: false,
            },
        ];
        let mut same = vec![Message::Assistant {
            text: "answer".into(),
            calls: calls.clone(),
            replay: Some(replay.clone()),
        }];
        same.extend(tools.clone());
        let body = encode("m", &same, &[], None, false).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["content"], replay);
        assert_eq!(
            messages[1]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "one"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "two"},
            ])
        );

        let mut cross = vec![Message::Assistant {
            text: "answer".into(),
            calls,
            replay: None,
        }];
        cross.extend(tools);
        let body = encode("m", &cross, &[], None, false).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[0]["content"],
            json!([
                {"type": "text", "text": "answer"},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a"}},
                {"type": "tool_use", "id": "toolu_2", "name": "write", "input": {"path": "b"}},
            ])
        );
        assert_eq!(
            messages[1]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "one"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "two"},
            ])
        );
        let encoded = body.to_string();
        assert!(!encoded.contains("opaque") && !encoded.contains("thinking"));

        let bad = json!([{"type": "redacted_thinking"}]);
        let assistant = Message::Assistant {
            text: String::new(),
            calls: Vec::new(),
            replay: Some(bad),
        };
        assert_eq!(
            encode("m", &[assistant], &[], None, false).unwrap_err(),
            "Invalid replay state"
        );
    }

    #[test]
    fn claude_code_oauth_encodes_system_blocks_and_round_trips_tool_names() {
        let tools = vec![
            Tool {
                name: "read".into(),
                description: "Read file".into(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "write".into(),
                description: "Write file".into(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "edit".into(),
                description: "Edit file".into(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "grep".into(),
                description: "Search".into(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "glob".into(),
                description: "Glob".into(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "skill".into(),
                description: "Skill".into(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "shell".into(),
                description: "Shell".into(),
                parameters: json!({"type": "object"}),
            },
            Tool {
                name: "mcp__custom__tool".into(),
                description: "MCP".into(),
                parameters: json!({"type": "object"}),
            },
        ];

        // With no user system messages, Claude Code identity block is still sent.
        let body = encode_with_options(
            "claude-sonnet",
            &[Message::user("hi")],
            &tools,
            None,
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": CLAUDE_CODE_SYSTEM_PROMPT}])
        );
        let wire_names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            wire_names,
            vec![
                "Read",
                "Write",
                "Edit",
                "Grep",
                "Glob",
                "Skill",
                "shell",
                "mcp__custom__tool",
            ]
        );

        // With system messages, identity block comes first, followed by joined system text.
        let body = encode_with_options(
            "claude-sonnet",
            &[
                Message::System("sys1".into()),
                Message::System("sys2".into()),
                Message::user("hi"),
                Message::Assistant {
                    text: String::new(),
                    calls: vec![
                        Call {
                            id: "toolu_1".into(),
                            name: "read".into(),
                            arguments: r#"{"path":"a"}"#.into(),
                        },
                        Call {
                            id: "toolu_2".into(),
                            name: "shell".into(),
                            arguments: r#"{"cmd":"ls"}"#.into(),
                        },
                    ],
                    replay: None,
                },
            ],
            &tools,
            Some(2048),
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            body["system"],
            json!([
                {"type": "text", "text": CLAUDE_CODE_SYSTEM_PROMPT},
                {"type": "text", "text": "sys1\n\nsys2"},
            ])
        );
        assert_eq!(body["messages"][1]["content"][0]["name"], "Read");
        assert_eq!(body["messages"][1]["content"][1]["name"], "shell");

        // Inbound canonical tool names map back to xh's declared lowercase names, including large write!
        let large_write = json!({"path": "out.txt", "content": "x".repeat(100 * 1024)}).to_string();
        let mut decoder = Decoder::with_declared_tools(&tools);
        let mut out = Output::default();
        decoder.append(&start(), true, &mut out).unwrap();
        for frame in named_tool_frames(0, "toolu_r", "Read", r#"{"path":"a"}"#)
            .into_iter()
            .chain(named_tool_frames(1, "toolu_w", "Write", &large_write))
            .chain(named_tool_frames(2, "toolu_s", "shell", r#"{"cmd":"pwd"}"#))
        {
            decoder.append(&frame, true, &mut out).unwrap();
        }
        feed(
            &mut decoder,
            &mut out,
            &[
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        );
        assert!(out.is_done());
        assert_eq!(out.calls.len(), 3);
        assert_eq!(out.calls[0].name, "read");
        assert_eq!(out.calls[1].name, "write");
        assert_eq!(out.calls[2].name, "shell");

        // Replay preserves canonical wire names and encodes cleanly on the next turn.
        let replay = out.replay.clone().unwrap();
        assert_eq!(replay[0]["name"], "Read");
        assert_eq!(replay[1]["name"], "Write");
        assert_eq!(replay[2]["name"], "shell");
        let next = encode_with_options(
            "claude-sonnet",
            &[
                Message::user("go"),
                Message::Assistant {
                    text: String::new(),
                    calls: out.calls.clone(),
                    replay: Some(replay.clone()),
                },
                Message::Tool {
                    id: "toolu_r".into(),
                    name: "read".into(),
                    content: "ok".into(),
                    is_error: false,
                },
            ],
            &tools,
            None,
            true,
            true,
        )
        .unwrap();
        assert_eq!(next["messages"][1]["content"], replay);

        // Even if a non-OAuth replay had lowercase "read", encoding in OAuth mode normalizes it to "Read".
        let legacy_replay = json!([
            {"type": "tool_use", "id": "toolu_old", "name": "read", "input": {"path": "a"}},
        ]);
        let migrated = encode_with_options(
            "claude-sonnet",
            &[Message::Assistant {
                text: String::new(),
                calls: Vec::new(),
                replay: Some(legacy_replay),
            }],
            &tools,
            None,
            false,
            true,
        )
        .unwrap();
        assert_eq!(migrated["messages"][0]["content"][0]["name"], "Read");
    }
}
